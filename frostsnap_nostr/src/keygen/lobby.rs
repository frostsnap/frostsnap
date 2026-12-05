use crate::channel::{ChannelKeys, ChannelSecret, LobbyInvite};
use crate::channel_runner::{
    decode_bincode, decode_bincode_with_rest, decode_extension, extract_e_tag,
    extract_strict_e_tags, ChannelInfraEvent, ChannelMessageDraft, ChannelRunner,
    ChannelRunnerEvent, ChannelRunnerHandle, GroupMember, SendOutcome, BINCODE_CONFIG,
};
use crate::send_clock::SendClock;
use crate::{EventId, PublicKey};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_coordinator::Sink;
use frostsnap_core::{coordinator::BeginKeygen, device::KeyPurpose, DeviceId, KeygenId};
use nostr_sdk::{nips::nip44, Client, Event, EventBuilder, Keys, Kind, Timestamp};
use rand_core::OsRng;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const KIND_FROSTSNAP_KEYGEN_LOBBY: Kind = Kind::Custom(9002);

/// NIP-40 expiration we set on every outer event published for the
/// keygen lobby. A keygen round shouldn't live beyond a day — stale
/// events beyond that are strictly noise. Cooperating relays will
/// drop them; non-cooperating ones keep them per their own policy.
pub const KEYGEN_MESSAGE_TTL: Duration = Duration::from_secs(24 * 3600);

/// Maximum number of `e`-tags accepted on a `StartKeygen` event. Bounds
/// per-event validation and on-demand relay lookups for untrusted inputs.
const MAX_START_KEYGEN_E_TAGS: usize = 64;

/// Starts the lobby keeps per author. Two show that the host started twice.
const MAX_STARTS_KEPT: usize = 2;

/// How long a held start waits before it looks for missing Registers again after a lookup
/// came back incomplete. Each later wait doubles.
const REGISTER_LOOKUP_RETRY: Duration = Duration::from_secs(5);

/// How many timed lookups the lobby makes for missing Registers. A new Register still starts
/// another lookup after these run out.
const REGISTER_LOOKUP_RETRIES: u32 = 4;

// =============================================================================
// Wire types
// =============================================================================

#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
#[allow(clippy::large_enum_variant)]
pub enum KeygenLobbyMessage {
    /// "I am in the lobby." Sent on join before any device set-up.
    /// Receivers treat the sender as `Joining` unless a prior
    /// `Register` from the same pubkey has already landed.
    Presence,

    /// "I have committed these devices." Supersedes any prior
    /// `Register` from the same pubkey. Moves sender to `Ready`.
    Register { devices: Vec<DeviceRegistration> },

    /// Initiator broadcasts the final participant set, threshold, and
    /// per-recipient encrypted subchannel keys. Key name + purpose
    /// are NOT on the wire here — they live on the `ChannelCreation`
    /// event's metadata (see `LobbyChannelMetadata`) and are
    /// retrieved from local `LobbyState` when this event lands.
    /// Accepting (i.e. continuing into keygen) is signalled implicitly
    /// by publishing the first round-1 DKG output on the subchannel —
    /// there is no separate accept message on the lobby channel.
    StartKeygen {
        invites: Vec<SubchannelInvite>,
        threshold: u16,
    },

    /// Explicit, idempotent departure. Removes the sender from
    /// `LobbyState.participants`.
    Leave,

    /// Initiator-only. Signals the round is aborted before
    /// `StartKeygen` — consumers receive `LobbyEvent::Cancelled` and
    /// tear down.
    CancelLobby,

    /// "I confirm — proceed with the keygen referenced by my e-tag."
    /// Empty payload; the carrier is a single NIP-10 `e`-tag pointing
    /// at the `StartKeygen` event id. Receivers ignore acks whose
    /// e-tag doesn't match the current `lobby.keygen.keygen_event_id`,
    /// or whose author isn't in the selected set. The host is treated
    /// as implicitly acked the moment they publish `StartKeygen`, so
    /// they don't need to also publish this.
    AckKeygen,
}

/// Host-authored channel metadata carried inline in the NIP-28
/// `ChannelCreation` event's `content` field. Joiners can paint the
/// wallet name as soon as the creation event lands — no separate
/// `SetKeyName` round-trip. Immutable for the life of the channel.
#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct LobbyChannelMetadata {
    pub key_name: String,
    pub purpose: KeyPurpose,
}

impl LobbyChannelMetadata {
    pub fn encode_content(&self) -> Result<String> {
        let bytes = bincode::encode_to_vec(self, BINCODE_CONFIG)?;
        Ok(BASE64.encode(bytes))
    }

    pub fn decode_content(content: &str) -> Result<Self> {
        let bytes = BASE64.decode(content)?;
        let (val, _) = bincode::decode_from_slice(&bytes, BINCODE_CONFIG)?;
        Ok(val)
    }
}

#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct SubchannelInvite {
    pub recipient: DeviceId,
    pub ciphertext: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct DeviceRegistration {
    pub device_id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    /// Who made the device, when it's a signer from another manufacturer. It travels in the
    /// message's extension, which members that predate the field never read, so this type's own
    /// encoding leaves it out.
    pub third_party: Option<ThirdPartySigner>,
}

// The encoding members have always sent. `third_party` goes in the extension after the message.
impl bincode::Encode for DeviceRegistration {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        bincode::Encode::encode(&self.device_id, encoder)?;
        bincode::Encode::encode(&self.name, encoder)?;
        bincode::Encode::encode(&self.kind, encoder)
    }
}

impl<Context> bincode::Decode<Context> for DeviceRegistration {
    fn decode<D: bincode::de::Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        Ok(Self {
            device_id: bincode::Decode::decode(decoder)?,
            name: bincode::Decode::decode(decoder)?,
            kind: bincode::Decode::decode(decoder)?,
            third_party: None,
        })
    }
}

bincode::impl_borrow_decode!(DeviceRegistration);

#[derive(Clone, Debug, bincode::Encode, bincode::Decode, PartialEq, Eq)]
pub enum DeviceKind {
    Frostsnap,
    AppKey,
}

/// A signer from another manufacturer, named the way it announced itself over USB. It's only
/// shown to people. Nothing decides what a device may do from it.
#[derive(Clone, Debug, PartialEq, Eq, bincode::Encode, bincode::Decode)]
pub struct ThirdPartySigner {
    pub manufacturer: String,
    pub model: String,
}

impl ThirdPartySigner {
    /// The most bytes each field may hold, the same bound as a signer's USB announcement.
    pub const FIELD_MAX: usize = 32;

    /// Each field is printable ASCII, not empty, at most [`Self::FIELD_MAX`] bytes, and has no
    /// space at either end. Receivers drop a signer that breaks these rules.
    pub fn is_valid(&self) -> bool {
        [&self.manufacturer, &self.model].into_iter().all(|field| {
            !field.is_empty()
                && field.len() <= Self::FIELD_MAX
                && field.bytes().all(|byte| (0x20..0x7f).contains(&byte))
                && field.trim() == field.as_str()
        })
    }
}

/// What a `Register` carries after the message itself: each device's [`ThirdPartySigner`], in the
/// order of the message's devices. Members write it only when a device has one. Members that
/// predate it ignore the bytes after the message, and an extension that doesn't decode, or
/// doesn't have one entry per device, counts as absent.
type RegisterExtension = Vec<Option<ThirdPartySigner>>;

/// A keygen lobby message as it goes out, with a `Register`'s extension when it has one.
struct LobbyWire<'a>(&'a KeygenLobbyMessage);

impl bincode::Encode for LobbyWire<'_> {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        bincode::Encode::encode(self.0, encoder)?;
        let KeygenLobbyMessage::Register { devices } = self.0 else {
            return Ok(());
        };
        if devices.iter().all(|device| device.third_party.is_none()) {
            return Ok(());
        }
        let extension: RegisterExtension = devices
            .iter()
            .map(|device| device.third_party.clone())
            .collect();
        bincode::Encode::encode(&extension, encoder)
    }
}

/// Decodes a keygen lobby message, putting each signer from a `Register`'s extension on its
/// device.
pub(crate) fn decode_lobby_message(inner_event: &Event) -> Result<KeygenLobbyMessage> {
    let (mut msg, rest) = decode_bincode_with_rest::<KeygenLobbyMessage>(inner_event)?;
    // Only a Register has an extension, so other messages never parse what follows them.
    if let KeygenLobbyMessage::Register { devices } = &mut msg {
        if let Some(extension) = decode_extension::<RegisterExtension>(&rest) {
            if extension.len() == devices.len() {
                for (device, signer) in devices.iter_mut().zip(extension) {
                    device.third_party = signer.filter(ThirdPartySigner::is_valid);
                }
            }
        }
    }
    Ok(msg)
}

/// Input to `LobbyHandle::start_keygen`: the initiator's chosen participant set.
#[derive(Clone, Debug)]
pub struct SelectedCoordinator {
    pub register_event_id: EventId,
    pub pubkey: PublicKey,
}

// =============================================================================
// Lobby state
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticipantStatus {
    /// Joined the lobby, hasn't committed devices yet.
    Joining,
    /// Published a `Register` with their device set.
    Ready,
}

#[derive(Clone, Debug)]
pub struct ParticipantInfo {
    pub pubkey: PublicKey,
    pub status: ParticipantStatus,
    /// Empty until the participant publishes `Register`. Once set,
    /// stays sticky to the most recent `Register` payload.
    pub devices: Vec<DeviceRegistration>,
    /// `None` until the participant publishes `Register`.
    /// Consumed by `StartKeygen`'s e-tags for ordering + impersonation
    /// checks, so it stays sticky to the most recent `Register`.
    pub register_event_id: Option<EventId>,
}

/// The consumer-facing snapshot: the lobby's app fold plus the
/// channel's member block (runner-owned; see
/// `ChannelInfraEvent::Members`). One stream, one payload — names
/// and avatars come from `members`, protocol facts from `state`.
#[derive(Clone, Debug, Default)]
pub struct LobbySnapshot {
    pub state: LobbyState,
    pub members: Vec<GroupMember>,
}

#[derive(Clone, Debug, Default)]
pub struct LobbyState {
    pub initiator: Option<PublicKey>,
    pub key_name: Option<String>,
    pub purpose: Option<KeyPurpose>,
    pub participants: HashMap<PublicKey, ParticipantInfo>,
    /// Set when StartKeygen is received and resolved locally, whether or not we were selected.
    pub keygen: Option<ResolvedKeygen>,
    /// `true` once a `Cancelled` event has been received locally
    /// (initiator's `CancelLobby`, or a selected joiner's `Leave`
    /// post-StartKeygen). Latched — receivers tear down on this flip.
    pub cancelled: bool,
}

/// One selected participant in a `ResolvedKeygen` — the coordinator's
/// nostr pubkey + their committed devices, in the order the StartKeygen
/// e-tag sequence specified.
#[derive(Clone, Debug)]
pub struct SelectedParticipant {
    pub pubkey: PublicKey,
    pub devices: Vec<DeviceRegistration>,
}

/// Resolved keygen parameters from a StartKeygen event. Contains everything
/// needed to call `begin_remote_keygen` on the core coordinator.
#[derive(Clone, Debug)]
pub struct ResolvedKeygen {
    /// The `EventId` of the `StartKeygen` nostr event. Converts to a
    /// `KeygenId` via `to_keygen_id()` / inside `to_begin_keygen()`.
    pub keygen_event_id: EventId,
    /// Ordered list of selected participants. The order comes from the
    /// `StartKeygen` event's e-tag sequence and flows through
    /// `devices_in_order()` into the FROST device list — every
    /// coordinator must agree on this ordering or the DKG will not
    /// converge, so a `Vec` is used rather than a keyed map.
    pub participants: Vec<SelectedParticipant>,
    pub threshold: u16,
    pub key_name: String,
    pub purpose: KeyPurpose,
    /// Pubkeys that have acknowledged this keygen — published
    /// `AckKeygen` referencing `keygen_event_id`, or are the initiator
    /// (seeded at `StartKeygen`-process time). Subset of
    /// `participants[..].pubkey`.
    pub acked: Vec<PublicKey>,
}

impl ResolvedKeygen {
    pub fn to_keygen_id(&self) -> KeygenId {
        self.keygen_event_id.into()
    }

    pub fn coordinator_ids(&self) -> Vec<DeviceId> {
        self.participants
            .iter()
            .map(|p| nostr_pubkey_to_device_id(&p.pubkey))
            .collect()
    }

    pub fn devices_in_order(&self) -> Vec<DeviceId> {
        self.participants
            .iter()
            .flat_map(|p| p.devices.iter().map(|d| d.device_id))
            .collect()
    }

    pub fn to_begin_keygen(&self) -> BeginKeygen {
        BeginKeygen::new_with_id(
            self.devices_in_order(),
            self.threshold,
            self.key_name.clone(),
            self.purpose,
            self.to_keygen_id(),
        )
    }

    /// For each coordinator's nostr pubkey, the set of `DeviceId`s that
    /// coordinator is allowed to send protocol messages as: the coordinator
    /// itself (`nostr_pubkey_to_device_id(pk)`) plus each registered device.
    /// Consumed by `ProtocolClient::run` to reject impersonation.
    pub fn allowed_senders(&self) -> BTreeMap<PublicKey, Vec<DeviceId>> {
        self.participants
            .iter()
            .map(|p| {
                let mut allowed = Vec::with_capacity(p.devices.len() + 1);
                allowed.push(nostr_pubkey_to_device_id(&p.pubkey));
                allowed.extend(p.devices.iter().map(|d| d.device_id));
                (p.pubkey, allowed)
            })
            .collect()
    }

    /// True if `pubkey` is one of the selected participants for this keygen.
    pub fn includes(&self, pubkey: &PublicKey) -> bool {
        self.participants.iter().any(|p| p.pubkey == *pubkey)
    }

    /// True once every selected participant is in `acked`.
    pub fn all_acked(&self) -> bool {
        self.participants
            .iter()
            .all(|p| self.acked.contains(&p.pubkey))
    }
}

impl LobbyState {
    fn process_register(
        &mut self,
        author: PublicKey,
        event_id: EventId,
        devices: Vec<DeviceRegistration>,
    ) {
        let entry = self
            .participants
            .entry(author)
            .or_insert_with(|| ParticipantInfo {
                pubkey: author,
                status: ParticipantStatus::Joining,
                devices: Vec::new(),
                register_event_id: None,
            });
        entry.devices = devices;
        entry.register_event_id = Some(event_id);
        entry.status = ParticipantStatus::Ready;
    }

    pub fn total_device_count(&self) -> usize {
        self.participants.values().map(|p| p.devices.len()).sum()
    }

    /// True when every participant has published `Register` at least
    /// once (status is `Ready`). Empty lobby is `false`.
    pub fn all_ready(&self) -> bool {
        !self.participants.is_empty()
            && self
                .participants
                .values()
                .all(|p| p.status == ParticipantStatus::Ready)
    }
}

// =============================================================================
// Events emitted through the sink
// =============================================================================

#[derive(Clone, Debug)]
pub enum LobbyEvent {
    /// Lobby state changed.
    LobbyChanged(LobbySnapshot),
    /// A `StartKeygen` event has been received, its references resolved, and —
    /// because this coordinator is in the selected set — the private subchannel
    /// secret has been decrypted. The caller should now spin up a
    /// `ProtocolClient` with `channel_keys` + `resolved.keygen_event_id`.
    ///
    /// Not emitted for coordinators excluded from the selected set.
    KeygenResolved {
        resolved: ResolvedKeygen,
        channel_keys: ChannelKeys,
    },
    /// The lobby ended before the keygen did. Receivers should drop their handles.
    Cancelled { reason: CancelReason },
    /// Every selected participant has published `AckKeygen` (or is the
    /// initiator, whose `StartKeygen` publication counts as the implicit
    /// ack). Consumers can now begin the DKG protocol on the subchannel.
    AllAcked,
}

// =============================================================================
// Helpers
// =============================================================================

/// Why a keygen lobby ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    /// The host sent `CancelLobby`.
    HostCancelled,
    /// A member the host selected left after `StartKeygen`.
    SelectedMemberLeft,
    /// The host signed two different `StartKeygen` events, and members may have taken either.
    HostEquivocated,
}

pub fn nostr_pubkey_to_device_id(pubkey: &PublicKey) -> DeviceId {
    let mut bytes = [0u8; 33];
    bytes[0] = 0x02;
    bytes[1..].copy_from_slice(&pubkey.to_bytes());
    DeviceId(bytes)
}

pub fn build_subchannel_invites(
    sender_keys: &Keys,
    selected_coordinators: &[SelectedCoordinator],
) -> Result<Vec<SubchannelInvite>> {
    let protocol_secret = ChannelSecret::random(&mut OsRng);
    selected_coordinators
        .iter()
        .map(|selected| {
            let recipient_sdk: nostr_sdk::PublicKey = selected.pubkey.into();
            let conversation_key =
                nip44::v2::ConversationKey::derive(sender_keys.secret_key(), &recipient_sdk)?;
            let ciphertext = nip44::v2::encrypt_to_bytes(&conversation_key, &protocol_secret.0)?;
            Ok(SubchannelInvite {
                recipient: nostr_pubkey_to_device_id(&selected.pubkey),
                ciphertext,
            })
        })
        .collect()
}

fn decrypt_subchannel_secret(
    recipient_keys: &Keys,
    sender_pubkey: PublicKey,
    invites: &[SubchannelInvite],
) -> Result<Option<ChannelKeys>> {
    let local_pubkey: PublicKey = recipient_keys.public_key().into();
    let local_device_id = nostr_pubkey_to_device_id(&local_pubkey);
    let Some(envelope) = invites
        .iter()
        .find(|envelope| envelope.recipient == local_device_id)
    else {
        return Ok(None);
    };

    let sender_sdk: nostr_sdk::PublicKey = sender_pubkey.into();
    let conversation_key =
        nip44::v2::ConversationKey::derive(recipient_keys.secret_key(), &sender_sdk)?;
    let decrypted = nip44::v2::decrypt_to_bytes(&conversation_key, &envelope.ciphertext)?;
    anyhow::ensure!(
        decrypted.len() == 16,
        "invalid decrypted subchannel secret length: {}",
        decrypted.len()
    );
    let mut secret = [0u8; 16];
    secret.copy_from_slice(&decrypted);
    Ok(Some(ChannelKeys::from_channel_secret(&ChannelSecret(
        secret,
    ))))
}

/// Fetch any missing referenced inner events from the relay in a single
/// round-trip (used when a `StartKeygen` e-tags `Register` events we haven't
/// seen locally yet).
/// The Registers a `StartKeygen` lookup found on relays.
struct RegisterLookup {
    found: Vec<Event>,
    /// The lookup found every id or reached the oldest event the relays hold. A lookup that
    /// failed or ran out of time can run again.
    complete: bool,
}

async fn fetch_inner_events(
    client: &Client,
    channel_keys: &ChannelKeys,
    missing_ids: &HashSet<EventId>,
) -> RegisterLookup {
    use crate::channel_runner::find_channel_events;
    use nostr_sdk::nips::nip44::v2::ConversationKey;

    if missing_ids.is_empty() {
        return RegisterLookup {
            found: Vec::new(),
            complete: true,
        };
    }

    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let lookup = find_channel_events(
        client,
        &channel_keys.channel_id_hex(),
        &conversation_key,
        Duration::from_secs(5),
        |inner| {
            inner.kind == KIND_FROSTSNAP_KEYGEN_LOBBY
                && missing_ids.contains(&EventId::from(inner.id))
        },
        // The lookup keeps each inner event once.
        |found| found.len() >= missing_ids.len(),
    )
    .await;

    let mut seen = HashSet::new();
    let found: Vec<Event> = lookup
        .found
        .into_iter()
        .map(|(_, inner)| inner)
        .filter(|inner| seen.insert(inner.id))
        .collect();
    if found.len() < missing_ids.len() {
        tracing::warn!(
            missing_count = missing_ids.len() - found.len(),
            complete = lookup.complete,
            "could not find all referenced inner events on relay"
        );
    }
    RegisterLookup {
        found,
        complete: lookup.complete,
    }
}

// =============================================================================
// Client
// =============================================================================

pub struct LobbyClient {
    channel_keys: ChannelKeys,
    invite: LobbyInvite,
}

impl LobbyClient {
    /// The host builds the invite from a random secret and its own pubkey. A joiner parses it
    /// from the host's link.
    pub fn new(invite: LobbyInvite) -> Self {
        Self {
            channel_keys: invite.channel_keys(),
            invite,
        }
    }

    pub fn invite_link(&self) -> String {
        self.invite.keygen_link()
    }

    pub async fn build_creation_event(
        &self,
        keys: &Keys,
        metadata: &LobbyChannelMetadata,
    ) -> Result<Event> {
        let content = metadata.encode_content()?;
        let inner_event = EventBuilder::new(Kind::ChannelCreation, content)
            .build(keys.public_key())
            .sign(keys)
            .await?;
        Ok(inner_event)
    }

    pub async fn run(
        self,
        client: Client,
        identity: crate::NostrIdentity,
        init_event: Option<Event>,
        sink: impl Sink<LobbyEvent> + Clone + Sync,
    ) -> Result<LobbyHandle> {
        // Hosts identify themselves via the NIP-28 ChannelCreation event;
        // joiners need to publish an explicit Presence so others see them.
        let is_host = init_event.is_some();
        let local_nostr_keys = identity.keys()?;
        // Only the host in the invite may create the lobby. The check reads the author alone,
        // so the host's own malformed metadata still reaches the lobby.
        let host = self.invite.host;
        let mut runner = ChannelRunner::new(self.channel_keys.clone())
            .with_message_expiration(KEYGEN_MESSAGE_TTL)
            .with_creation_check(move |event| PublicKey::from(event.pubkey) == host)
            .with_external_profile_fetch(false)
            .with_identity(identity)?;
        if let Some(init) = init_event {
            runner = runner.with_init_event(init);
        }
        let (runner_handle, mut events) = runner.run(client.clone()).await?;

        // Share only the folded state with the wrapper task — NOT a full
        // `ChannelRunnerHandle` clone. A full clone would keep
        // `shutdown_tx` alive across the task lifetime and defeat the
        // drop-of-last-handle-clone teardown chain (LobbyHandle drops →
        // runner should exit).
        let state_for_task = runner_handle.state_arc();
        let channel_keys = self.channel_keys.clone();
        let event_loop_keys = local_nostr_keys.clone();
        let clock = Arc::new(SendClock::default());
        let event_loop_clock = clock.clone();
        let own_start: Arc<Mutex<Option<PreparedStart>>> = Arc::default();
        let event_loop_own_start = own_start.clone();
        tokio::spawn(async move {
            let mut lobby = LobbyState::default();
            // Latest member block from the runner (block pattern).
            let mut members: Vec<GroupMember> = Vec::new();
            let mut runtime = LobbyRuntime::default();
            loop {
                let retry_at = runtime.lookup_retry_at;
                let event = tokio::select! {
                    event = events.recv() => match event {
                        Some(event) => event,
                        None => break,
                    },
                    // A held start whose lookup came back incomplete looks again, whether or
                    // not another Register arrives.
                    _ = tokio::time::sleep_until(retry_at.unwrap_or_else(tokio::time::Instant::now)), if retry_at.is_some() => {
                        runtime.lookup_retry_at = None;
                        process_held_starts(
                            &mut lobby,
                            &members,
                            &mut runtime,
                            &sink,
                            &client,
                            &channel_keys,
                            &event_loop_keys,
                        )
                        .await;
                        continue;
                    }
                };
                match event {
                    ChannelRunnerEvent::CreationEventReceived => {
                        if lobby.initiator.is_some() {
                            continue;
                        }
                        let creation = state_for_task.lock().unwrap().creation_event.clone();
                        if let Some(creation) = creation {
                            // The NIP-28 ChannelCreation event is the
                            // host's implicit "I'm in the lobby" signal
                            // AND carries the wallet name + purpose
                            // inline. Insert the initiator as `Joining`
                            // here so the invariant "initiator is set ⇒
                            // initiator is in participants" holds.
                            let creation_author: PublicKey = creation.pubkey.into();
                            if creation.pubkey == event_loop_keys.public_key() {
                                event_loop_clock.observe(creation.created_at);
                            }
                            lobby.initiator = Some(creation_author);
                            runtime.note_presence(creation_author, creation.created_at);
                            refresh_member(&mut lobby, &runtime, creation_author);
                            match LobbyChannelMetadata::decode_content(&creation.content) {
                                Ok(meta) => {
                                    lobby.key_name = Some(meta.key_name);
                                    lobby.purpose = Some(meta.purpose);
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        event_id = %creation.id,
                                        error = %e,
                                        "failed to decode lobby channel metadata",
                                    );
                                }
                            }
                            sink.send(snapshot(&lobby, &members));

                            runtime.created_at = Some(creation.created_at);
                            // Starts from before this lobby no longer take up room.
                            for starts in runtime.starts_by_author.values_mut() {
                                starts.retain(|(_, at)| *at > creation.created_at);
                            }
                            {
                                let mut own = event_loop_own_start.lock().unwrap();
                                if own.as_ref().is_some_and(|start| {
                                    start.event.created_at <= creation.created_at
                                }) {
                                    *own = None;
                                }
                            }
                            let reason = if has_initiator_cancel(&runtime, creation_author) {
                                Some(CancelReason::HostCancelled)
                            } else if runtime.started_twice(creation_author) {
                                Some(CancelReason::HostEquivocated)
                            } else {
                                None
                            };
                            if let Some(reason) = reason {
                                lobby.cancelled = true;
                                sink.send(LobbyEvent::Cancelled { reason });
                            } else if lobby.key_name.is_some() && lobby.purpose.is_some() {
                                process_held_starts(
                                    &mut lobby,
                                    &members,
                                    &mut runtime,
                                    &sink,
                                    &client,
                                    &channel_keys,
                                    &event_loop_keys,
                                )
                                .await;
                            }
                        }
                    }
                    ChannelRunnerEvent::AppEvent { inner_event, ack } => {
                        if inner_event.kind == KIND_FROSTSNAP_KEYGEN_LOBBY {
                            // Before the event changes any state, so the next message this
                            // member sends sorts after it even from a new handle.
                            if inner_event.pubkey == event_loop_keys.public_key() {
                                event_loop_clock.observe(inner_event.created_at);
                                if runtime.is_this_lobbys(inner_event.created_at) {
                                    remember_own_start(&event_loop_own_start, &inner_event);
                                }
                            }
                            process_event(
                                &inner_event,
                                &mut lobby,
                                &members,
                                &mut runtime,
                                &sink,
                                &client,
                                &channel_keys,
                                &event_loop_keys,
                            )
                            .await;
                        }
                        // Signal the dispatch ack AFTER `process_event`
                        // so a local `dispatch` caller only resolves
                        // once the sink has fired with the state
                        // transition. `ack` is `None` for events
                        // arriving via the relay subscription.
                        if let Some(ack) = ack {
                            let _ = ack.send(());
                        }
                    }
                    ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
                        members: new_members,
                        ..
                    }) => {
                        members = new_members;
                        if !lobby.cancelled {
                            sink.send(snapshot(&lobby, &members));
                        }
                    }
                    ChannelRunnerEvent::ChatMessage { .. } => {}
                    ChannelRunnerEvent::ReplayComplete => event_loop_clock.caught_up(),
                }
            }
            event_loop_clock.caught_up();
        });

        let handle = LobbyHandle {
            runner_handle,
            clock,
            own_start,
            start_lock: Arc::default(),
            auto_presence: Arc::default(),
        };

        // Joiners publish Presence so others see them in `Joining` state
        // before they've picked devices. Hosts skip — they're already
        // surfaced via the ChannelCreation handler upserting them. The
        // Presence waits for the replay, so `run` returns without it. The
        // task holds no handle, so dropping the last handle stops it and
        // the runner.
        if !is_host {
            let (runner_handle, clock) = (handle.runner_handle.clone(), handle.clock.clone());
            let task = tokio::spawn(async move {
                let presence = async {
                    let event = ChannelMessageDraft::app(
                        KIND_FROSTSNAP_KEYGEN_LOBBY,
                        &KeygenLobbyMessage::Presence,
                        vec![],
                    )?
                    .created_at(clock.next().await)
                    .prepare(&local_nostr_keys)
                    .await?;
                    runner_handle.dispatch_prepared(event).await
                };
                if let Err(e) = presence.await {
                    tracing::warn!(error = %e, "failed to announce initial presence");
                }
            });
            *handle.auto_presence.0.lock().unwrap() = Some(task);
        }

        Ok(handle)
    }
}

// =============================================================================
// Handle
// =============================================================================

#[derive(Clone)]
pub struct LobbyHandle {
    runner_handle: ChannelRunnerHandle,
    clock: Arc<SendClock>,
    /// This member's `StartKeygen`, built by this handle or replayed from an earlier one.
    own_start: Arc<Mutex<Option<PreparedStart>>>,
    /// Lets one `start_keygen` call build a start at a time.
    start_lock: Arc<tokio::sync::Mutex<()>>,
    auto_presence: Arc<AutoPresence>,
}

/// The Presence a joiner sends by itself once the replay is in. Dropping the last handle
/// stops it before it goes out.
#[derive(Default)]
struct AutoPresence(Mutex<Option<tokio::task::JoinHandle<()>>>);

impl AutoPresence {
    /// Stops the automatic Presence, or waits for it when it already has a stamp, so a message
    /// sent after this sorts after the Presence.
    async fn settle(&self) {
        let task = self.0.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for AutoPresence {
    fn drop(&mut self) {
        if let Some(task) = self.0.get_mut().unwrap().take() {
            task.abort();
        }
    }
}

/// A signed `StartKeygen` and the selection it was built for.
#[derive(Clone)]
struct PreparedStart {
    author: nostr_sdk::PublicKey,
    /// The selected Registers, in the start's order.
    selection: Vec<EventId>,
    threshold: u16,
    event: Event,
}

/// Keeps `event` as this member's start when it's a `StartKeygen` and none is kept yet, so a
/// new handle sends the start an earlier handle sent.
fn remember_own_start(own_start: &Mutex<Option<PreparedStart>>, event: &Event) {
    let mut own_start = own_start.lock().unwrap();
    if own_start.is_some() {
        return;
    }
    let Ok(KeygenLobbyMessage::StartKeygen { threshold, .. }) = decode_bincode(event) else {
        return;
    };
    let Ok(selection) = extract_strict_e_tags(event, MAX_START_KEYGEN_E_TAGS) else {
        return;
    };
    *own_start = Some(PreparedStart {
        author: event.pubkey,
        selection,
        threshold,
        event: event.clone(),
    });
}

impl LobbyHandle {
    /// Expose the underlying runner handle so callers can drive
    /// channel-level operations that aren't lobby-specific (e.g.
    /// `publish_profile` for the Mode B name fold). Profile
    /// publishing logic lives at the runner layer; the lobby
    /// wrapper just hands the handle through.
    pub fn runner_handle(&self) -> &ChannelRunnerHandle {
        &self.runner_handle
    }
}

impl LobbyHandle {
    /// Announce "I am in the lobby" so others see us in `Joining`
    /// state before we've committed devices. Called by `LobbyClient`
    /// automatically on `run()` start; exposed for manual re-emission.
    pub async fn announce_presence(&self, keys: &Keys) -> Result<SendOutcome> {
        self.send(keys, &KeygenLobbyMessage::Presence, &[]).await
    }

    /// Commit a device set ("Continue with N devices" in the mockup).
    /// Re-callable — each call supersedes the prior commitment.
    pub async fn register_devices(
        &self,
        keys: &Keys,
        devices: Vec<DeviceRegistration>,
    ) -> Result<SendOutcome> {
        let msg = KeygenLobbyMessage::Register { devices };
        self.send(keys, &msg, &[]).await
    }

    /// Publish `StartKeygen` selecting the given coordinators. Dispatch applies
    /// the event locally too, so the initiator learns the derived subchannel
    /// `ChannelKeys` the same way everyone else does: via a
    /// `LobbyEvent::KeygenResolved` on the sink.
    ///
    /// A retry with the same selection publishes the same signed event again, from this
    /// handle or a new one, since the replay brings back the host's earlier start. Each new
    /// start carries a new subchannel secret, and members cancel a lobby whose host sent two
    /// different starts, so a start with another selection fails here.
    pub async fn start_keygen(
        &self,
        keys: &Keys,
        selected_coordinators: &[SelectedCoordinator],
        threshold: u16,
    ) -> Result<SendOutcome> {
        let selection: Vec<EventId> = selected_coordinators
            .iter()
            .map(|selected| selected.register_event_id)
            .collect();
        // The replay brings back a start from an earlier handle.
        self.clock.wait_caught_up().await;
        let event = {
            let _building = self.start_lock.lock().await;
            let kept = self.own_start.lock().unwrap().clone();
            match kept {
                Some(start) if start.author == keys.public_key() => {
                    if start.selection != selection || start.threshold != threshold {
                        return Err(anyhow::anyhow!(
                            "This lobby already started a keygen with other devices or another threshold. Cancel the lobby and open a new one to change them."
                        ));
                    }
                    start.event
                }
                _ => {
                    let invites = build_subchannel_invites(keys, selected_coordinators)?;
                    let msg = KeygenLobbyMessage::StartKeygen { invites, threshold };
                    let event = self.prepare(keys, &msg, &selection).await?;
                    *self.own_start.lock().unwrap() = Some(PreparedStart {
                        author: keys.public_key(),
                        selection,
                        threshold,
                        event: event.clone(),
                    });
                    event
                }
            }
        };
        self.runner_handle.dispatch_prepared(event).await
    }

    /// Publish `Leave` so other participants remove us from their lobby
    /// view. Idempotent.
    pub async fn leave(&self, keys: &Keys) -> Result<SendOutcome> {
        // A Presence stamped after this Leave would bring the member back.
        self.auto_presence.settle().await;
        self.send(keys, &KeygenLobbyMessage::Leave, &[]).await
    }

    /// Publish `CancelLobby` (initiator only — non-initiators will be
    /// ignored receiver-side). Signals all participants that the round
    /// is aborted before `StartKeygen`.
    pub async fn cancel_lobby(&self, keys: &Keys) -> Result<SendOutcome> {
        self.send(keys, &KeygenLobbyMessage::CancelLobby, &[]).await
    }

    /// Publish `AckKeygen` referencing the given `StartKeygen` event id
    /// via a NIP-10 `e`-tag. Caller (Dart, in the live app) is
    /// authoritative on which event id this references — the handle
    /// holds no `LobbyState`. See `FfiPendingKeygen.start_keygen_event_id`.
    pub async fn ack_keygen(
        &self,
        keys: &Keys,
        start_keygen_event_id: EventId,
    ) -> Result<SendOutcome> {
        self.send(
            keys,
            &KeygenLobbyMessage::AckKeygen,
            &[start_keygen_event_id],
        )
        .await
    }

    async fn send(
        &self,
        keys: &Keys,
        msg: &KeygenLobbyMessage,
        e_tags: &[EventId],
    ) -> Result<SendOutcome> {
        let event = self.prepare(keys, msg, e_tags).await?;
        self.runner_handle.dispatch_prepared(event).await
    }

    async fn prepare(
        &self,
        keys: &Keys,
        msg: &KeygenLobbyMessage,
        e_tags: &[EventId],
    ) -> Result<Event> {
        ChannelMessageDraft::app(
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &LobbyWire(msg),
            e_tags.to_vec(),
        )?
        .created_at(self.clock.next().await)
        .prepare(keys)
        .await
    }
}

// =============================================================================
// Event processing
// =============================================================================

fn snapshot(state: &LobbyState, members: &[GroupMember]) -> LobbyEvent {
    LobbyEvent::LobbyChanged(LobbySnapshot {
        state: state.clone(),
        members: members.to_vec(),
    })
}

/// Event-loop-only tracking state kept outside [`LobbyState`] so public FFI
/// mirrors of `LobbyState` and `ParticipantInfo` stay stable.
#[derive(Default)]
struct LobbyRuntime {
    events_by_id: HashMap<EventId, Event>,
    /// `StartKeygen` event IDs whose relay lookup for missing Registers completed.
    fetched_starts: HashSet<EventId>,
    /// When held starts look on the relays again, after a lookup came back incomplete.
    lookup_retry_at: Option<tokio::time::Instant>,
    /// Timed lookups made so far.
    lookup_retries: u32,
    /// When the host created this lobby. A host message no newer than this comes from another
    /// lobby, since the host's clock stamps its own messages after its creation event.
    created_at: Option<Timestamp>,
    /// Every `StartKeygen` each author signed, valid or not, with its time. Two per author are
    /// enough to tell, so the lobby keeps no more.
    starts_by_author: HashMap<PublicKey, Vec<(EventId, Timestamp)>>,
    /// True once `StartKeygen` both selected this coordinator and decrypted a
    /// valid subchannel invite (emitting [`LobbyEvent::KeygenResolved`]).
    keygen_resolved_locally: bool,
    /// Latest `(created_at, event_id)` applied to `LobbyState::participants`
    /// per author so older out-of-order `Register` events cannot overwrite newer ones.
    /// See [`replaces_register`] for the order.
    register_order: HashMap<PublicKey, (nostr_sdk::Timestamp, nostr_sdk::EventId)>,
    /// Event id and devices of each author's `Register` in `register_order`.
    register_devices: HashMap<PublicKey, (EventId, Vec<DeviceRegistration>)>,
    /// Each author's latest `Presence` by `created_at`.
    presence_at: HashMap<PublicKey, Timestamp>,
    /// Each author's latest `Leave` by `created_at`.
    leave_at: HashMap<PublicKey, Timestamp>,
    /// Ordering key `(created_at, event_id)` of each selected participant's
    /// referenced `Register` once `StartKeygen` resolves, so a stale pre-rejoin
    /// `Leave` arriving after `StartKeygen` does not cancel the round.
    selected_reg_order: HashMap<PublicKey, (nostr_sdk::Timestamp, nostr_sdk::EventId)>,
}

impl LobbyRuntime {
    /// Whether `host` signed two different starts. Members may have taken them in either
    /// order and resolved to either one, so cancelling is the one answer every member reaches.
    fn started_twice(&self, host: PublicKey) -> bool {
        self.starts_by_author.get(&host).is_some_and(|starts| {
            starts
                .iter()
                .filter(|(_, at)| self.is_this_lobbys(*at))
                .count()
                > 1
        })
    }

    /// Whether a host message stamped `at` belongs to this lobby. Someone invited to two of
    /// the host's lobbies can copy the host's signed messages from one into the other, and
    /// only the time tells them apart.
    fn is_this_lobbys(&self, at: Timestamp) -> bool {
        self.created_at.is_none_or(|created_at| at > created_at)
    }

    fn note_presence(&mut self, author: PublicKey, at: Timestamp) {
        let latest = self.presence_at.entry(author).or_insert(at);
        *latest = (*latest).max(at);
    }

    fn note_leave(&mut self, author: PublicKey, at: Timestamp) {
        let latest = self.leave_at.entry(author).or_insert(at);
        *latest = (*latest).max(at);
    }

    /// Keeps the Register if it's the author's latest, and returns whether it was.
    fn note_register(
        &mut self,
        author: PublicKey,
        order: (Timestamp, nostr_sdk::EventId),
        devices: &[DeviceRegistration],
    ) -> bool {
        let is_newer = self
            .register_order
            .get(&author)
            .is_none_or(|existing| replaces_register(order, *existing));
        if is_newer {
            self.register_order.insert(author, order);
            self.register_devices
                .insert(author, (order.1.into(), devices.to_vec()));
        }
        is_newer
    }
}

/// Sets `author`'s lobby entry from their latest Presence, Register and Leave, so membership
/// comes out the same in any delivery order. A Register or a Presence counts only when it's
/// newer than the author's latest Leave. A Leave in the same second wins, the same rule a
/// `StartKeygen` applies to its selected members. A Presence never downgrades a Register that
/// counts. Returns whether the entry changed.
fn refresh_member(lobby: &mut LobbyState, runtime: &LobbyRuntime, author: PublicKey) -> bool {
    let left_at = runtime.leave_at.get(&author).copied();
    let after_leave = |at: Timestamp| left_at.is_none_or(|left| at > left);
    let entry_key = |lobby: &LobbyState| {
        lobby
            .participants
            .get(&author)
            .map(|p| (p.status, p.register_event_id))
    };
    let before = entry_key(lobby);
    let register = runtime
        .register_order
        .get(&author)
        .filter(|(at, _)| after_leave(*at))
        .and_then(|_| runtime.register_devices.get(&author));
    if let Some((register_id, devices)) = register {
        lobby.process_register(author, *register_id, devices.clone());
    } else if runtime
        .presence_at
        .get(&author)
        .is_some_and(|at| after_leave(*at))
    {
        lobby.participants.insert(
            author,
            ParticipantInfo {
                pubkey: author,
                status: ParticipantStatus::Joining,
                devices: Vec::new(),
                register_event_id: None,
            },
        );
    } else {
        lobby.participants.remove(&author);
    }
    before != entry_key(lobby)
}

/// Whether a `Register` ordered at `candidate` replaces the author's `Register` at `current`.
/// The later `created_at` wins. On a tie the lower event id wins, the rule NIP-01 sets for
/// replaceable events, so every member keeps the same `Register` in any delivery order.
/// Honest members never tie because [`SendClock`] keeps their own messages a second apart.
fn replaces_register(
    candidate: (Timestamp, nostr_sdk::EventId),
    current: (Timestamp, nostr_sdk::EventId),
) -> bool {
    candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 <= current.1)
}

fn find_held_starts(
    runtime: &LobbyRuntime,
    initiator: PublicKey,
    required_register_id: Option<EventId>,
) -> Vec<Event> {
    // Every Register runs this scan, so the cheap checks on author and tags come first and
    // only a start that names the new Register gets decoded.
    let mut candidates: Vec<&Event> = runtime
        .events_by_id
        .values()
        .filter(|event| {
            if event.kind != KIND_FROSTSNAP_KEYGEN_LOBBY
                || PublicKey::from(event.pubkey) != initiator
            {
                return false;
            }
            let Ok(e_tags) = extract_strict_e_tags(event, MAX_START_KEYGEN_E_TAGS) else {
                return false;
            };
            if required_register_id.is_some_and(|reg_id| !e_tags.contains(&reg_id)) {
                return false;
            }
            // Once a held StartKeygen has completed its relay lookup, wait until every
            // referenced Register is locally present before retrying it.
            let start_id = EventId::from(event.id);
            if runtime.fetched_starts.contains(&start_id)
                && !e_tags
                    .iter()
                    .all(|id| runtime.events_by_id.contains_key(id))
            {
                return false;
            }
            matches!(
                decode_bincode(event),
                Ok(KeygenLobbyMessage::StartKeygen { .. })
            )
        })
        .collect();
    candidates.sort_by_key(|event| (event.created_at, event.id));
    candidates.into_iter().cloned().collect()
}

/// Tries the host's held starts, oldest first, until one resolves.
async fn process_held_starts(
    lobby: &mut LobbyState,
    members: &[GroupMember],
    runtime: &mut LobbyRuntime,
    sink: &impl Sink<LobbyEvent>,
    client: &Client,
    channel_keys: &ChannelKeys,
    local_nostr_keys: &Keys,
) {
    let Some(initiator) = lobby.initiator else {
        return;
    };
    for start in find_held_starts(runtime, initiator, None) {
        if lobby.cancelled || lobby.keygen.is_some() {
            break;
        }
        process_event(
            &start,
            lobby,
            members,
            runtime,
            sink,
            client,
            channel_keys,
            local_nostr_keys,
        )
        .await;
    }
}

fn has_initiator_cancel(runtime: &LobbyRuntime, initiator: PublicKey) -> bool {
    runtime.events_by_id.values().any(|event| {
        event.kind == KIND_FROSTSNAP_KEYGEN_LOBBY
            && PublicKey::from(event.pubkey) == initiator
            && runtime.is_this_lobbys(event.created_at)
            && matches!(decode_bincode(event), Ok(KeygenLobbyMessage::CancelLobby))
    })
}

fn validate_register_devices(
    author: &PublicKey,
    devices: &[DeviceRegistration],
) -> Result<(), &'static str> {
    let author_coord_id = nostr_pubkey_to_device_id(author);
    let mut seen = HashSet::with_capacity(devices.len());
    for device in devices {
        if device.device_id.try_pubkey().is_none() {
            return Err("device id is not a valid compressed secp256k1 pubkey");
        }
        if device.device_id == author_coord_id {
            return Err("device id collides with author coordinator id");
        }
        if !seen.insert(device.device_id) {
            return Err("duplicate device id in register");
        }
    }
    Ok(())
}

fn validate_start_registers(
    registers: &[(PublicKey, EventId, Vec<DeviceRegistration>)],
) -> Result<(), &'static str> {
    let mut seen_ids = HashSet::new();
    for (pubkey, _, _) in registers {
        let coord_id = nostr_pubkey_to_device_id(pubkey);
        if coord_id.try_pubkey().is_none() {
            return Err("coordinator pubkey is not a valid compressed secp256k1 point");
        }
        if !seen_ids.insert(coord_id) {
            return Err("duplicate coordinator in StartKeygen");
        }
    }
    for (_, _, devices) in registers {
        for device in devices {
            if device.device_id.try_pubkey().is_none() {
                return Err("device id is not a valid compressed secp256k1 pubkey");
            }
            if !seen_ids.insert(device.device_id) {
                return Err("duplicate or colliding device id in StartKeygen");
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_event(
    inner_event: &Event,
    lobby: &mut LobbyState,
    members: &[GroupMember],
    runtime: &mut LobbyRuntime,
    sink: &impl Sink<LobbyEvent>,
    client: &Client,
    channel_keys: &ChannelKeys,
    local_nostr_keys: &Keys,
) {
    if lobby.cancelled {
        return;
    }

    let event_id: EventId = inner_event.id.into();
    let author: PublicKey = inner_event.pubkey.into();

    runtime.events_by_id.insert(event_id, inner_event.clone());

    let msg = match decode_lobby_message(inner_event) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(event_id = %event_id, error = %e, "failed to decode keygen lobby message");
            return;
        }
    };

    if let KeygenLobbyMessage::StartKeygen { .. } = msg {
        let starts = runtime.starts_by_author.entry(author).or_default();
        if starts.len() < MAX_STARTS_KEPT
            && !starts.iter().any(|(id, _)| *id == event_id)
            && runtime
                .created_at
                .is_none_or(|created_at| inner_event.created_at > created_at)
        {
            starts.push((event_id, inner_event.created_at));
        }
    }
    if lobby
        .initiator
        .is_some_and(|initiator| runtime.started_twice(initiator))
    {
        tracing::warn!(event_id = %event_id, "the host signed two different starts, so the lobby is cancelled");
        lobby.cancelled = true;
        sink.send(LobbyEvent::Cancelled {
            reason: CancelReason::HostEquivocated,
        });
        return;
    }

    let is_initiator = lobby.initiator.as_ref() == Some(&author);

    match msg {
        KeygenLobbyMessage::Presence => {
            runtime.note_presence(author, inner_event.created_at);
            refresh_member(lobby, runtime, author);
            sink.send(snapshot(lobby, members));
        }
        KeygenLobbyMessage::Register { devices } => {
            if let Err(reason) = validate_register_devices(&author, &devices) {
                tracing::warn!(event_id = %event_id, %author, reason, "invalid Register, ignoring");
                return;
            }
            let order = (inner_event.created_at, inner_event.id);
            if runtime.note_register(author, order, &devices)
                && refresh_member(lobby, runtime, author)
            {
                sink.send(snapshot(lobby, members));
            }
            // A start that arrived before this Register was held back; retry matching
            // candidates oldest-first. Filter by `lobby.initiator` so a back-dated forged
            // start from a non-initiator cannot shadow the host's start.
            if !lobby.cancelled && lobby.keygen.is_none() {
                if let Some(initiator) = lobby.initiator {
                    for start in find_held_starts(runtime, initiator, Some(event_id)) {
                        if lobby.cancelled || lobby.keygen.is_some() {
                            break;
                        }
                        Box::pin(process_event(
                            &start,
                            lobby,
                            members,
                            runtime,
                            sink,
                            client,
                            channel_keys,
                            local_nostr_keys,
                        ))
                        .await;
                    }
                }
            }
        }
        KeygenLobbyMessage::StartKeygen { invites, threshold } => {
            if !is_initiator {
                tracing::warn!(event_id = %event_id, author = %author, "StartKeygen from non-initiator, ignoring");
                return;
            }
            if !runtime.is_this_lobbys(inner_event.created_at) {
                tracing::warn!(event_id = %event_id, "StartKeygen from before this lobby, ignoring");
                return;
            }
            // A held start can come round again once it resolved.
            if lobby.keygen.is_some() {
                return;
            }
            // `key_name` and `purpose` ride on the `ChannelCreation`
            // event's metadata (see `LobbyChannelMetadata`). Pull them
            // from our already-populated `LobbyState`. If they're
            // missing, something's wrong with the creation-event
            // decode and we shouldn't proceed.
            let Some(key_name) = lobby.key_name.clone() else {
                tracing::warn!(event_id = %event_id, "StartKeygen before channel metadata arrived; ignoring");
                return;
            };
            let Some(purpose) = lobby.purpose else {
                tracing::warn!(event_id = %event_id, "StartKeygen before channel metadata arrived; ignoring");
                return;
            };

            let e_tags = match extract_strict_e_tags(inner_event, MAX_START_KEYGEN_E_TAGS) {
                Ok(tags) => tags,
                Err(reason) => {
                    tracing::warn!(event_id = %event_id, reason, "StartKeygen has invalid e-tags; ignoring");
                    runtime.events_by_id.remove(&event_id);
                    return;
                }
            };

            let register_event_ids = &e_tags[..];

            // Resolve referenced events, looking up any unseen ones on relays until one
            // lookup per StartKeygen completes.
            let missing_ids: HashSet<EventId> = register_event_ids
                .iter()
                .copied()
                .filter(|ref_id| !runtime.events_by_id.contains_key(ref_id))
                .collect();
            if !missing_ids.is_empty() && !runtime.fetched_starts.contains(&event_id) {
                let lookup = fetch_inner_events(client, channel_keys, &missing_ids).await;
                // A lookup that failed or ran out of time runs again on the next Register or
                // after a short wait, whichever comes first.
                if lookup.complete {
                    runtime.fetched_starts.insert(event_id);
                } else if runtime.lookup_retry_at.is_none()
                    && runtime.lookup_retries < REGISTER_LOOKUP_RETRIES
                {
                    let wait = REGISTER_LOOKUP_RETRY * 2u32.pow(runtime.lookup_retries);
                    runtime.lookup_retries += 1;
                    runtime.lookup_retry_at = Some(tokio::time::Instant::now() + wait);
                }
                for inner in lookup.found {
                    runtime.events_by_id.insert(inner.id.into(), inner);
                }
            }

            let mut registers = Vec::new();
            let mut selected_reg_order = HashMap::with_capacity(register_event_ids.len());
            for &reg_id in register_event_ids {
                match runtime.events_by_id.get(&reg_id) {
                    Some(reg_event) => {
                        if reg_event.kind != KIND_FROSTSNAP_KEYGEN_LOBBY {
                            tracing::warn!(%reg_id, kind = %reg_event.kind, "e-tag references non-lobby event; ignoring StartKeygen");
                            runtime.events_by_id.remove(&event_id);
                            return;
                        }
                        match decode_lobby_message(reg_event) {
                            Ok(KeygenLobbyMessage::Register { devices }) => {
                                let reg_author = PublicKey::from(reg_event.pubkey);
                                selected_reg_order
                                    .insert(reg_author, (reg_event.created_at, reg_event.id));
                                registers.push((reg_author, reg_id, devices));
                            }
                            Ok(other) => {
                                tracing::warn!(%reg_id, msg_type = ?std::mem::discriminant(&other), "e-tag references non-Register event; ignoring StartKeygen");
                                runtime.events_by_id.remove(&event_id);
                                return;
                            }
                            Err(e) => {
                                tracing::warn!(%reg_id, error = %e, "failed to decode referenced register event; ignoring StartKeygen");
                                runtime.events_by_id.remove(&event_id);
                                return;
                            }
                        }
                    }
                    None => {
                        // Dropping the member would leave us with a different keygen from
                        // everyone else, so wait: the Register arm retries this start once
                        // all referenced Registers are locally present.
                        tracing::info!(%reg_id, "StartKeygen waiting for a Register it references");
                        return;
                    }
                }
            }

            if let Err(reason) = validate_start_registers(&registers) {
                tracing::warn!(event_id = %event_id, reason, "StartKeygen contains invalid or colliding ids, ignoring");
                runtime.events_by_id.remove(&event_id);
                return;
            }

            // Core panics on a threshold the selected devices can't meet, and an honest host
            // can send one, so drop it here before any coordinator acts on it.
            let n_devices: usize = registers.iter().map(|(_, _, devices)| devices.len()).sum();
            if threshold == 0 || usize::from(threshold) > n_devices {
                tracing::warn!(event_id = %event_id, threshold, n_devices, "StartKeygen threshold can't be met, ignoring");
                runtime.events_by_id.remove(&event_id);
                return;
            }

            // If a selected participant published `Leave` at or after the timestamp of
            // the `Register` referenced by this `StartKeygen`, and that `Leave` arrived
            // before `StartKeygen`, cancel immediately rather than resurrecting the
            // departed member and spinning up DKG. A Leave older than the Register is a
            // pre-rejoin Leave and doesn't count. Honest members never send a Register and
            // a Leave in the same second (see `SendClock`), and a tie from anyone else
            // counts as a Leave.
            let selected_left = selected_reg_order.iter().any(|(member, (reg_ts, _))| {
                runtime
                    .leave_at
                    .get(member)
                    .is_some_and(|left_at| left_at >= reg_ts)
            });
            if selected_left {
                tracing::info!(
                    event_id = %event_id,
                    "selected participant left after referenced Register; cancelling lobby"
                );
                lobby.cancelled = true;
                sink.send(LobbyEvent::Cancelled {
                    reason: CancelReason::SelectedMemberLeft,
                });
                return;
            }

            // Make sure the lobby's `participants` map covers everyone in
            // the selected set, even when their `Register` was fetched
            // on-demand via the relay (e.g. we joined late and never saw it
            // land live). Without this, the FFI's `pending.participants`
            // filter_map would silently drop them. The fetched Register goes through
            // the same order as a live one, so an older Register arriving later can't
            // overwrite a newer one, and a selected Register older than the member's
            // latest Register doesn't replace that one in `participants`.
            let participants = registers
                .into_iter()
                .map(|(pubkey, _, devices)| {
                    if let Some(&reg_order) = selected_reg_order.get(&pubkey) {
                        runtime.note_register(pubkey, reg_order, &devices);
                    }
                    refresh_member(lobby, runtime, pubkey);
                    SelectedParticipant { pubkey, devices }
                })
                .collect();
            runtime.selected_reg_order = selected_reg_order;

            // Resolve the keygen for *every* receiver, selected or
            // not. The participants list, threshold, and event id are
            // public on the StartKeygen event itself — only the
            // subchannel secret is gated by the per-recipient invite
            // ciphertext. Excluded receivers still want this state so
            // they can see the round is happening and render an
            // appropriate "started without me" banner; FFI consumers
            // detect their own inclusion via
            // `FfiPendingKeygen::includes(my_pubkey)`.
            let mut resolved = ResolvedKeygen {
                keygen_event_id: event_id,
                participants,
                threshold,
                key_name,
                purpose,
                // Seed with the initiator — `StartKeygen` publication
                // counts as the host's implicit ack.
                acked: vec![author],
            };
            // A member catching up can get an ack before the start it refers to (relays
            // needn't return events oldest first), so count the acks already seen.
            for ack in runtime.events_by_id.values() {
                let ack_author = PublicKey::from(ack.pubkey);
                if ack.kind == KIND_FROSTSNAP_KEYGEN_LOBBY
                    && extract_e_tag(ack) == Some(event_id)
                    && resolved.includes(&ack_author)
                    && !resolved.acked.contains(&ack_author)
                    && matches!(decode_bincode(ack), Ok(KeygenLobbyMessage::AckKeygen))
                {
                    resolved.acked.push(ack_author);
                }
            }
            lobby.keygen = Some(resolved.clone());
            sink.send(snapshot(lobby, members));

            // Selected receivers also get `KeygenResolved` (carrying
            // the decrypted subchannel keys) so they can spin up the
            // DKG protocol client. Excluded / decrypt-error receivers
            // see only the public state above.
            let local_pubkey = PublicKey::from(local_nostr_keys.public_key());
            if !resolved.includes(&local_pubkey) {
                tracing::info!(
                    event_id = %event_id,
                    %local_pubkey,
                    "local coordinator not included in selected keygen participants"
                );
                return;
            }

            match decrypt_subchannel_secret(local_nostr_keys, author, &invites) {
                Ok(Some(channel_keys)) => {
                    runtime.keygen_resolved_locally = true;
                    sink.send(LobbyEvent::KeygenResolved {
                        resolved,
                        channel_keys,
                    });
                    if lobby.keygen.as_ref().is_some_and(|r| r.all_acked()) {
                        sink.send(LobbyEvent::AllAcked);
                    }
                }
                Ok(None) => {
                    tracing::warn!(
                        event_id = %event_id,
                        %local_pubkey,
                        "selected in StartKeygen but missing subchannel invite"
                    );
                }
                Err(e) => {
                    tracing::warn!(event_id = %event_id, error = %e, "failed to decrypt keygen subchannel secret");
                }
            }
        }
        KeygenLobbyMessage::AckKeygen => {
            let Some(resolved) = lobby.keygen.as_mut() else {
                tracing::warn!(event_id = %event_id, "AckKeygen before StartKeygen, ignoring");
                return;
            };
            if extract_e_tag(inner_event) != Some(resolved.keygen_event_id) {
                tracing::warn!(event_id = %event_id, "AckKeygen e-tag does not match current StartKeygen, ignoring");
                return;
            }
            if !resolved.includes(&author) {
                tracing::warn!(event_id = %event_id, %author, "AckKeygen from non-selected participant, ignoring");
                return;
            }
            if resolved.acked.contains(&author) {
                return;
            }
            resolved.acked.push(author);
            let now_all_acked = resolved.all_acked();
            sink.send(snapshot(lobby, members));
            if now_all_acked && runtime.keygen_resolved_locally {
                sink.send(LobbyEvent::AllAcked);
            }
        }
        KeygenLobbyMessage::Leave => {
            // If a *selected* participant leaves after `StartKeygen`,
            // the round is dead — fire `Cancelled` and skip the
            // intermediate `LobbyChanged`. The post-removal snapshot
            // would be torn-down (leaver gone from `participants` but
            // still in `keygen.participants`), and consumers are
            // supposed to drop the handle on `Cancelled` anyway.
            // One terminal event, no race.
            runtime.note_leave(author, inner_event.created_at);
            let was_selected = lobby.keygen.as_ref().is_some_and(|r| r.includes(&author));
            if was_selected {
                // Ignore a stale pre-rejoin Leave strictly older than the
                // participant's selected Register (same-second Leave still cancels).
                if runtime
                    .selected_reg_order
                    .get(&author)
                    .is_some_and(|(reg_ts, _)| inner_event.created_at < *reg_ts)
                {
                    tracing::info!(
                        event_id = %event_id,
                        %author,
                        "ignoring stale Leave older than selected Register"
                    );
                    return;
                }
                lobby.participants.remove(&author);
                lobby.cancelled = true;
                sink.send(LobbyEvent::Cancelled {
                    reason: CancelReason::SelectedMemberLeft,
                });
            } else if refresh_member(lobby, runtime, author) {
                // Before StartKeygen, or for an unselected member, a Leave older than the
                // member's latest Register or Presence changes nothing.
                sink.send(snapshot(lobby, members));
            }
        }
        KeygenLobbyMessage::CancelLobby => {
            if !is_initiator {
                tracing::warn!(event_id = %event_id, author = %author, "CancelLobby from non-initiator, ignoring");
                return;
            }
            if !runtime.is_this_lobbys(inner_event.created_at) {
                tracing::warn!(event_id = %event_id, "CancelLobby from before this lobby, ignoring");
                return;
            }
            lobby.cancelled = true;
            sink.send(LobbyEvent::Cancelled {
                reason: CancelReason::HostCancelled,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subchannel_invite_roundtrips() {
        let sender = Keys::generate();
        let recipient = Keys::generate();
        let selected = vec![SelectedCoordinator {
            register_event_id: EventId::ZERO,
            pubkey: recipient.public_key().into(),
        }];

        let invites = build_subchannel_invites(&sender, &selected).unwrap();
        let decrypted = decrypt_subchannel_secret(&recipient, sender.public_key().into(), &invites)
            .unwrap()
            .unwrap();

        assert_ne!(decrypted.channel_id.0, [0u8; 32]);
        assert_ne!(decrypted.shared_secret, [0u8; 32]);
    }

    async fn lobby_event(keys: &Keys, msg: KeygenLobbyMessage, e_tags: Vec<EventId>) -> Event {
        ChannelMessageDraft::app(KIND_FROSTSNAP_KEYGEN_LOBBY, &LobbyWire(&msg), e_tags)
            .unwrap()
            .prepare(keys)
            .await
            .unwrap()
    }

    /// A host and one joiner, each registered with one device.
    struct TwoMembers {
        host: Keys,
        joiner: Keys,
        host_register: Event,
        joiner_register: Event,
    }

    impl TwoMembers {
        async fn new() -> Self {
            let host = Keys::generate();
            let joiner = Keys::generate();
            let register = |i: u32| KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(i + 1),
                    name: format!("device-{i}"),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            };
            let host_register = lobby_event(&host, register(0), vec![]).await;
            let joiner_register = lobby_event(&joiner, register(1), vec![]).await;
            Self {
                host,
                joiner,
                host_register,
                joiner_register,
            }
        }

        async fn start(&self, threshold: u16) -> Event {
            let selected: Vec<_> = [
                (&self.host_register, &self.host),
                (&self.joiner_register, &self.joiner),
            ]
            .into_iter()
            .map(|(event, keys)| SelectedCoordinator {
                register_event_id: event.id.into(),
                pubkey: keys.public_key().into(),
            })
            .collect();
            lobby_event(
                &self.host,
                KeygenLobbyMessage::StartKeygen {
                    invites: build_subchannel_invites(&self.host, &selected).unwrap(),
                    threshold,
                },
                selected.iter().map(|s| s.register_event_id).collect(),
            )
            .await
        }

        async fn ack(&self, start: &Event) -> Event {
            lobby_event(
                &self.joiner,
                KeygenLobbyMessage::AckKeygen,
                vec![start.id.into()],
            )
            .await
        }

        /// Feeds `events` in order to the joiner's lobby; returns its state and what it emitted.
        async fn joiner_processes(&self, events: &[&Event]) -> (LobbyState, Vec<LobbyEvent>) {
            let mut lobby = LobbyState {
                initiator: Some(self.host.public_key().into()),
                key_name: Some("wallet".into()),
                purpose: Some(KeyPurpose::Test),
                ..Default::default()
            };
            let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = {
                let emitted = emitted.clone();
                ().inspect(move |event: &LobbyEvent| emitted.lock().unwrap().push(event.clone()))
            };
            let channel_keys =
                ChannelKeys::from_access_structure_id(&frostsnap_core::AccessStructureId([0; 32]));
            let mut runtime = LobbyRuntime::default();
            for event in events {
                process_event(
                    event,
                    &mut lobby,
                    &[],
                    &mut runtime,
                    &sink,
                    &Client::default(),
                    &channel_keys,
                    &self.joiner,
                )
                .await;
            }
            let emitted = emitted.lock().unwrap().clone();
            (lobby, emitted)
        }
    }

    #[tokio::test]
    async fn ack_seen_before_its_start_still_counts() {
        let members = TwoMembers::new().await;
        let start = members.start(2).await;
        let ack = members.ack(&start).await;

        let (lobby, emitted) = members
            .joiner_processes(&[
                &members.host_register,
                &members.joiner_register,
                &ack,
                &start,
            ])
            .await;

        assert!(lobby.keygen.unwrap().all_acked());
        assert!(emitted
            .iter()
            .any(|event| matches!(event, LobbyEvent::AllAcked)));
    }

    #[tokio::test]
    async fn start_waits_for_a_register_it_references() {
        let members = TwoMembers::new().await;
        // Threshold 1 so a start missing the joiner would still be valid on its own.
        let start = members.start(1).await;

        let (lobby, _) = members
            .joiner_processes(&[&members.host_register, &start, &members.joiner_register])
            .await;

        let keygen = lobby
            .keygen
            .expect("start resolves once the Register arrives");
        assert_eq!(keygen.keygen_event_id, EventId::from(start.id));
        assert_eq!(keygen.participants.len(), 2);
    }

    #[tokio::test]
    async fn two_host_starts_cancel_the_lobby_in_every_order() {
        let members = TwoMembers::new().await;
        let starts = [members.start(1).await, members.start(2).await];
        let events = [
            &members.host_register,
            &starts[0],
            &starts[1],
            &members.joiner_register,
        ];
        for order in permutations(&events) {
            let (lobby, emitted) = members.joiner_processes(&order).await;
            assert!(lobby.cancelled);
            assert!(emitted.iter().any(|e| matches!(
                e,
                LobbyEvent::Cancelled {
                    reason: CancelReason::HostEquivocated
                }
            )));
        }
    }

    #[tokio::test]
    async fn a_host_start_after_a_resolved_one_cancels_the_lobby() {
        let members = TwoMembers::new().await;
        let first = members.start(2).await;
        let ack = members.ack(&first).await;
        let retry = members.start(1).await;

        let (lobby, emitted) = members
            .joiner_processes(&[
                &members.host_register,
                &members.joiner_register,
                &first,
                &ack,
                &retry,
            ])
            .await;

        assert!(lobby.cancelled);
        assert!(emitted.iter().any(|e| matches!(
            e,
            LobbyEvent::Cancelled {
                reason: CancelReason::HostEquivocated
            }
        )));
    }

    #[test]
    fn subchannel_invite_missing_recipient_returns_none() {
        let sender = Keys::generate();
        let recipient = Keys::generate();
        let other = Keys::generate();
        let selected = vec![SelectedCoordinator {
            register_event_id: EventId::ZERO,
            pubkey: recipient.public_key().into(),
        }];

        let invites = build_subchannel_invites(&sender, &selected).unwrap();

        assert!(
            decrypt_subchannel_secret(&other, sender.public_key().into(), &invites)
                .unwrap()
                .is_none()
        );
    }

    fn valid_device_id(seed: u32) -> DeviceId {
        use core::num::NonZeroU32;
        use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};
        let scalar = Scalar::<Secret, NonZero>::from(NonZeroU32::new(seed).unwrap());
        DeviceId::new(g!(scalar * G).normalize())
    }

    async fn lobby_event_at(
        keys: &Keys,
        msg: KeygenLobbyMessage,
        e_tags: Vec<EventId>,
        created_at: u64,
    ) -> Event {
        use nostr_sdk::{EventBuilder, Tag, Timestamp};
        let encoded = bincode::encode_to_vec(&msg, BINCODE_CONFIG).unwrap();
        let mut builder = EventBuilder::new(KIND_FROSTSNAP_KEYGEN_LOBBY, BASE64.encode(&encoded))
            .custom_created_at(Timestamp::from_secs(created_at));
        for eid in e_tags {
            builder = builder.tag(Tag::event(nostr_sdk::EventId::from(eid)));
        }
        builder.build(keys.public_key()).sign(keys).await.unwrap()
    }

    #[tokio::test]
    async fn creation_from_a_non_host_is_ignored() {
        use crate::channel_runner::send_outer_at;
        use nostr_relay_builder::MockRelay;

        let relay = MockRelay::run().await.unwrap();
        let connect = || async {
            let client = Client::builder().build();
            client.add_relay(relay.url().await).await.unwrap();
            client.connect().await;
            client
        };
        let host = Keys::generate();
        let attacker = Keys::generate();
        let invite = LobbyInvite {
            secret: ChannelSecret([0x4a; 16]),
            host: host.public_key().into(),
        };
        let channel_keys = invite.channel_keys();
        let metadata = LobbyChannelMetadata {
            key_name: "wallet".into(),
            purpose: KeyPurpose::Test,
        };
        let client = LobbyClient::new(invite.clone());
        let attacker_creation = client
            .build_creation_event(&attacker, &metadata)
            .await
            .unwrap();
        let host_creation = client.build_creation_event(&host, &metadata).await.unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let joiner = Keys::generate();
        let joiner_client = connect().await;
        let mut notifications = joiner_client.notifications();
        let _handle = client
            .run(
                joiner_client,
                crate::NostrIdentity::Generated {
                    nsec: crate::Nsec(nostr_sdk::ToBech32::to_bech32(joiner.secret_key()).unwrap()),
                    name: "joiner".into(),
                    created_at: 1_700_000_000,
                },
                None,
                UnboundedSink(tx),
            )
            .await
            .unwrap();

        // The joiner handles the attacker's backdated creation event before the host's.
        let poster = connect().await;
        let backdated = Timestamp::from_secs(Timestamp::now().as_secs() - 60);
        let forged = send_outer_at(&poster, &channel_keys, &attacker_creation, backdated).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(nostr_sdk::RelayPoolNotification::Event { event, .. }) =
                    notifications.recv().await
                {
                    if event.id == forged {
                        break;
                    }
                }
            }
        })
        .await
        .expect("the forged creation event reached the joiner");
        send_outer_at(&poster, &channel_keys, &host_creation, Timestamp::now()).await;

        let initiator = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(LobbyEvent::LobbyChanged(snapshot)) = rx.recv().await {
                    if let Some(initiator) = snapshot.state.initiator {
                        break initiator;
                    }
                }
            }
        })
        .await
        .expect("the joiner saw a creation event");
        assert_eq!(initiator, PublicKey::from(host.public_key()));
    }

    #[derive(Clone)]
    struct UnboundedSink(tokio::sync::mpsc::UnboundedSender<LobbyEvent>);

    impl Sink<LobbyEvent> for UnboundedSink {
        fn send(&self, event: LobbyEvent) {
            let _ = self.0.send(event);
        }
    }

    #[test]
    fn invite_link_uses_keygen_scheme() {
        let invite = LobbyInvite {
            secret: ChannelSecret([0x42; 16]),
            host: Keys::generate().public_key().into(),
        };
        let link = LobbyClient::new(invite.clone()).invite_link();
        assert!(
            link.starts_with("frostsnap://keygen/"),
            "unexpected link scheme: {link}"
        );
        assert_eq!(crate::channel::parse_keygen_link(&link).unwrap(), invite);
    }

    #[tokio::test]
    async fn cancel_lobby_rejects_later_start_and_ack() {
        let members = TwoMembers::new().await;
        let cancel = lobby_event(&members.host, KeygenLobbyMessage::CancelLobby, vec![]).await;
        let start = members.start(2).await;
        let ack = members.ack(&start).await;

        // Cancel before StartKeygen must prevent resolution.
        let (lobby, emitted) = members
            .joiner_processes(&[
                &members.host_register,
                &members.joiner_register,
                &cancel,
                &start,
            ])
            .await;
        assert!(lobby.cancelled);
        assert!(
            lobby.keygen.is_none(),
            "StartKeygen after CancelLobby must be ignored"
        );
        assert!(!emitted
            .iter()
            .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })));

        // Cancel after StartKeygen must prevent AckKeygen from firing AllAcked.
        let (lobby, emitted) = members
            .joiner_processes(&[
                &members.host_register,
                &members.joiner_register,
                &start,
                &cancel,
                &ack,
            ])
            .await;
        assert!(lobby.cancelled);
        assert!(
            !lobby.keygen.unwrap().all_acked(),
            "AckKeygen after CancelLobby must be ignored"
        );
        assert!(!emitted.iter().any(|e| matches!(e, LobbyEvent::AllAcked)));
    }

    #[tokio::test]
    async fn forged_backdated_held_start_does_not_block_host_start() {
        let members = TwoMembers::new().await;
        let selected = vec![
            SelectedCoordinator {
                register_event_id: members.host_register.id.into(),
                pubkey: members.host.public_key().into(),
            },
            SelectedCoordinator {
                register_event_id: members.joiner_register.id.into(),
                pubkey: members.joiner.public_key().into(),
            },
        ];
        let e_tags: Vec<EventId> = selected.iter().map(|s| s.register_event_id).collect();
        let forged_start = lobby_event_at(
            &members.joiner,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&members.joiner, &selected).unwrap(),
                threshold: 2,
            },
            e_tags.clone(),
            1_600_000_000,
        )
        .await;
        let host_start = lobby_event_at(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&members.host, &selected).unwrap(),
                threshold: 2,
            },
            e_tags,
            1_700_000_000,
        )
        .await;

        let (lobby, _) = members
            .joiner_processes(&[
                &members.host_register,
                &forged_start,
                &host_start,
                &members.joiner_register,
            ])
            .await;

        let keygen = lobby
            .keygen
            .expect("host StartKeygen must resolve despite earlier forged start");
        assert_eq!(keygen.keygen_event_id, EventId::from(host_start.id));
    }

    #[tokio::test]
    async fn rejects_invalid_duplicate_and_colliding_device_ids() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        let dev_a = valid_device_id(10);
        let dev_b = valid_device_id(11);
        let reg = |id: DeviceId| DeviceRegistration {
            device_id: id,
            name: "dev".into(),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        };

        let run_case = |events: Vec<Event>| {
            let host_pk: PublicKey = host.public_key().into();
            let joiner_keys = joiner.clone();
            async move {
                let mut lobby = LobbyState {
                    initiator: Some(host_pk),
                    key_name: Some("wallet".into()),
                    purpose: Some(KeyPurpose::Test),
                    ..Default::default()
                };
                let sink = ();
                let channel_keys = ChannelKeys::from_access_structure_id(
                    &frostsnap_core::AccessStructureId([0; 32]),
                );
                let mut runtime = LobbyRuntime::default();
                for event in &events {
                    process_event(
                        event,
                        &mut lobby,
                        &[],
                        &mut runtime,
                        &sink,
                        &Client::default(),
                        &channel_keys,
                        &joiner_keys,
                    )
                    .await;
                }
                lobby
            }
        };

        let make_start = |host_reg: &Event, joiner_reg: &Event, threshold: u16| {
            let host_keys = host.clone();
            let joiner_pk: PublicKey = joiner.public_key().into();
            let host_reg_id: EventId = host_reg.id.into();
            let joiner_reg_id: EventId = joiner_reg.id.into();
            async move {
                let selected = vec![
                    SelectedCoordinator {
                        register_event_id: host_reg_id,
                        pubkey: host_keys.public_key().into(),
                    },
                    SelectedCoordinator {
                        register_event_id: joiner_reg_id,
                        pubkey: joiner_pk,
                    },
                ];
                lobby_event(
                    &host_keys,
                    KeygenLobbyMessage::StartKeygen {
                        invites: build_subchannel_invites(&host_keys, &selected).unwrap(),
                        threshold,
                    },
                    vec![host_reg_id, joiner_reg_id],
                )
                .await
            }
        };

        // 1. Invalid compressed secp256k1 DeviceId rejected on Register & StartKeygen.
        let host_ok = lobby_event(
            &host,
            KeygenLobbyMessage::Register {
                devices: vec![reg(dev_a)],
            },
            vec![],
        )
        .await;
        let joiner_bad = lobby_event(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![reg(DeviceId([0u8; 33]))],
            },
            vec![],
        )
        .await;
        let start = make_start(&host_ok, &joiner_bad, 2).await;
        let lobby = run_case(vec![host_ok.clone(), joiner_bad, start]).await;
        assert!(!lobby.participants.contains_key(&joiner.public_key().into()));
        assert!(lobby.keygen.is_none());

        // A good prefix whose x isn't on the curve, since 5³ + 7 has no square root mod p.
        let mut off_curve = [0u8; 33];
        off_curve[0] = 0x02;
        off_curve[32] = 5;
        assert!(DeviceId(off_curve).try_pubkey().is_none());
        let joiner_off_curve = lobby_event(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![reg(DeviceId(off_curve))],
            },
            vec![],
        )
        .await;
        let start = make_start(&host_ok, &joiner_off_curve, 2).await;
        let lobby = run_case(vec![host_ok.clone(), joiner_off_curve, start]).await;
        assert!(!lobby.participants.contains_key(&joiner.public_key().into()));
        assert!(lobby.keygen.is_none());

        // 2. Cross-participant duplicate DeviceId rejected on StartKeygen.
        let joiner_dup = lobby_event(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![reg(dev_a)],
            },
            vec![],
        )
        .await;
        let start = make_start(&host_ok, &joiner_dup, 2).await;
        let lobby = run_case(vec![host_ok.clone(), joiner_dup, start]).await;
        assert!(
            lobby.keygen.is_none(),
            "cross-participant duplicate DeviceId must be rejected"
        );

        // 3. DeviceId colliding with another coordinator's 0x02||pk rejected on StartKeygen.
        let host_coord_id = nostr_pubkey_to_device_id(&host.public_key().into());
        let joiner_collide = lobby_event(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![reg(host_coord_id)],
            },
            vec![],
        )
        .await;
        let start = make_start(&host_ok, &joiner_collide, 2).await;
        let lobby = run_case(vec![host_ok.clone(), joiner_collide, start]).await;
        assert!(
            lobby.keygen.is_none(),
            "DeviceId colliding with coordinator ID must be rejected"
        );

        // 4. StartKeygen tagging a non-Register event (Presence) rejected.
        let joiner_presence = lobby_event(&joiner, KeygenLobbyMessage::Presence, vec![]).await;
        let start = make_start(&host_ok, &joiner_presence, 1).await;
        let lobby = run_case(vec![host_ok.clone(), joiner_presence, start]).await;
        assert!(
            lobby.keygen.is_none(),
            "StartKeygen referencing a non-Register event must be rejected"
        );

        // 5. Intra-register duplicate DeviceId rejected on Register.
        let joiner_intra_dup = lobby_event(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![reg(dev_b), reg(dev_b)],
            },
            vec![],
        )
        .await;
        let lobby = run_case(vec![host_ok, joiner_intra_dup]).await;
        assert!(
            !lobby.participants.contains_key(&joiner.public_key().into()),
            "Register with duplicate DeviceIds must be ignored"
        );
    }

    #[tokio::test]
    async fn stray_invite_for_unselected_participant_does_not_emit_keygen_resolved() {
        let members = TwoMembers::new().await;
        // Host invites BOTH host and joiner in `invites`, but only includes `host_register` in e-tags.
        let both_selected = vec![
            SelectedCoordinator {
                register_event_id: members.host_register.id.into(),
                pubkey: members.host.public_key().into(),
            },
            SelectedCoordinator {
                register_event_id: members.joiner_register.id.into(),
                pubkey: members.joiner.public_key().into(),
            },
        ];
        let start = lobby_event(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&members.host, &both_selected).unwrap(),
                threshold: 1,
            },
            vec![members.host_register.id.into()],
        )
        .await;

        let (lobby, emitted) = members
            .joiner_processes(&[&members.host_register, &members.joiner_register, &start])
            .await;

        let resolved = lobby.keygen.expect("public keygen state still resolves");
        assert!(!resolved.includes(&members.joiner.public_key().into()));
        assert!(
            !emitted
                .iter()
                .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })),
            "unselected participant must not receive KeygenResolved even with a stray invite"
        );
        assert!(
            !emitted.iter().any(|e| matches!(e, LobbyEvent::AllAcked)),
            "unselected participant must not receive AllAcked"
        );
    }

    #[tokio::test]
    async fn start_keygen_rejects_excessive_e_tags() {
        let host = Keys::generate();
        let host_pk: PublicKey = host.public_key().into();
        let mut reg_events = Vec::with_capacity(65);
        let mut selected = Vec::with_capacity(65);
        for i in 0..65u32 {
            let k = if i == 0 {
                host.clone()
            } else {
                Keys::generate()
            };
            let reg = lobby_event(
                &k,
                KeygenLobbyMessage::Register {
                    devices: vec![DeviceRegistration {
                        device_id: valid_device_id(100 + i),
                        name: format!("d-{i}"),
                        kind: DeviceKind::Frostsnap,
                        third_party: None,
                    }],
                },
                vec![],
            )
            .await;
            selected.push(SelectedCoordinator {
                register_event_id: reg.id.into(),
                pubkey: k.public_key().into(),
            });
            reg_events.push(reg);
        }

        let start = lobby_event(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 2,
            },
            selected.iter().map(|s| s.register_event_id).collect(),
        )
        .await;

        let mut lobby = LobbyState {
            initiator: Some(host_pk),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let channel_keys =
            ChannelKeys::from_access_structure_id(&frostsnap_core::AccessStructureId([0; 32]));
        let mut runtime = LobbyRuntime::default();
        for ev in &reg_events {
            process_event(
                ev,
                &mut lobby,
                &[],
                &mut runtime,
                &(),
                &Client::default(),
                &channel_keys,
                &host,
            )
            .await;
        }
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &Client::default(),
            &channel_keys,
            &host,
        )
        .await;
        assert!(
            lobby.keygen.is_none(),
            "StartKeygen with > 64 e-tags must be rejected"
        );
        assert!(
            !runtime.events_by_id.contains_key(&EventId::from(start.id)),
            "permanently invalid StartKeygen must be removed from events_by_id"
        );
    }

    #[derive(Debug)]
    struct CountingQueryPolicy {
        queries: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl nostr_relay_builder::prelude::QueryPolicy for CountingQueryPolicy {
        fn admit_query<'a>(
            &'a self,
            _query: &'a nostr_sdk::Filter,
            _addr: &'a std::net::SocketAddr,
        ) -> nostr_relay_builder::prelude::BoxedFuture<'a, nostr_relay_builder::prelude::PolicyResult>
        {
            self.queries
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { nostr_relay_builder::prelude::PolicyResult::Accept })
        }
    }

    #[tokio::test]
    async fn start_keygen_fetches_multiple_missing_registers_in_one_pass() {
        use crate::channel_runner::send_prepared_message;
        use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let queries = std::sync::Arc::new(AtomicUsize::new(0));
        let relay = LocalRelay::new(RelayBuilder::default().query_policy(CountingQueryPolicy {
            queries: queries.clone(),
        }));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;

        let members = TwoMembers::new().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x44; 16]));

        // Publish both Register events directly to the relay, leaving `runtime.events_by_id` empty.
        send_prepared_message(&client, &channel_keys, members.host_register.clone(), None)
            .await
            .unwrap();
        send_prepared_message(
            &client,
            &channel_keys,
            members.joiner_register.clone(),
            None,
        )
        .await
        .unwrap();

        let start = members.start(2).await;
        let mut lobby = LobbyState {
            initiator: Some(members.host.public_key().into()),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let emitted = emitted.clone();
            ().inspect(move |event: &LobbyEvent| emitted.lock().unwrap().push(event.clone()))
        };

        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &sink,
            &client,
            &channel_keys,
            &members.joiner,
        )
        .await;

        let resolved = lobby
            .keygen
            .expect("StartKeygen should resolve both missing registers via batched fetch");
        assert_eq!(resolved.participants.len(), 2);
        assert_eq!(
            queries.load(Ordering::SeqCst),
            1,
            "fetching multiple missing registers must perform exactly one relay REQ"
        );
        assert!(runtime
            .events_by_id
            .contains_key(&EventId::from(members.host_register.id)));
        assert!(runtime
            .events_by_id
            .contains_key(&EventId::from(members.joiner_register.id)));
        assert!(emitted
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })));
    }

    #[tokio::test]
    async fn held_start_with_missing_register_fetches_at_most_once() {
        use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let queries = std::sync::Arc::new(AtomicUsize::new(0));
        let relay = LocalRelay::new(RelayBuilder::default().query_policy(CountingQueryPolicy {
            queries: queries.clone(),
        }));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;

        let host = Keys::generate();
        let peer1 = Keys::generate();
        let peer2 = Keys::generate();
        let make_reg = |k: &Keys, dev_i: u32| {
            let k = k.clone();
            async move {
                lobby_event(
                    &k,
                    KeygenLobbyMessage::Register {
                        devices: vec![DeviceRegistration {
                            device_id: valid_device_id(dev_i),
                            name: format!("d-{dev_i}"),
                            kind: DeviceKind::Frostsnap,
                            third_party: None,
                        }],
                    },
                    vec![],
                )
                .await
            }
        };
        let peer3 = Keys::generate();
        let host_reg = make_reg(&host, 10).await;
        let peer1_reg = make_reg(&peer1, 11).await;
        let peer2_reg = make_reg(&peer2, 12).await;
        // No relay holds this Register, so it arrives only after the fetch.
        let late_reg = make_reg(&peer3, 13).await;

        let start = lobby_event(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 2,
            },
            vec![
                late_reg.id.into(),
                host_reg.id.into(),
                peer1_reg.id.into(),
                peer2_reg.id.into(),
            ],
        )
        .await;

        let mut lobby = LobbyState {
            initiator: Some(host.public_key().into()),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x45; 16]));
        let mut runtime = LobbyRuntime::default();

        // StartKeygen arrives first with 4 missing IDs -> triggers exactly 1 relay REQ.
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &client,
            &channel_keys,
            &host,
        )
        .await;
        assert_eq!(queries.load(Ordering::SeqCst), 1);

        // Subsequent Register arrivals while `late_reg` is still absent must NOT re-fetch.
        for reg in [&host_reg, &peer1_reg, &peer2_reg] {
            process_event(
                reg,
                &mut lobby,
                &[],
                &mut runtime,
                &(),
                &client,
                &channel_keys,
                &host,
            )
            .await;
        }
        assert_eq!(
            queries.load(Ordering::SeqCst),
            1,
            "subsequent Register arrivals must not re-fetch for an already-fetched StartKeygen"
        );
        assert!(lobby.keygen.is_none());

        // The last Register still resolves the held start, without another fetch.
        process_event(
            &late_reg,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &client,
            &channel_keys,
            &host,
        )
        .await;
        assert_eq!(queries.load(Ordering::SeqCst), 1);
        let resolved = lobby
            .keygen
            .expect("held start resolves once every Register is here");
        assert_eq!(resolved.keygen_event_id, EventId::from(start.id));
        assert_eq!(resolved.participants.len(), 4);
    }

    #[tokio::test]
    async fn failed_register_lookup_runs_again_later() {
        let members = TwoMembers::new().await;
        let start = lobby_event(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 1,
            },
            vec![
                members.host_register.id.into(),
                members.joiner_register.id.into(),
            ],
        )
        .await;
        let mut lobby = LobbyState {
            initiator: Some(members.host.public_key().into()),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x47; 16]));
        // A client without relays can't finish the lookup.
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &Client::default(),
            &channel_keys,
            &members.host,
        )
        .await;
        assert!(lobby.keygen.is_none());
        assert!(!runtime.fetched_starts.contains(&EventId::from(start.id)));
        assert!(
            runtime.lookup_retry_at.is_some(),
            "the lobby schedules another lookup without waiting for a Register"
        );

        // When the retry fires, the relays answer and the start resolves, with no new
        // Register in between.
        let relay = nostr_relay_builder::MockRelay::run().await.unwrap();
        let client = Client::builder().build();
        client.add_relay(relay.url().await).await.unwrap();
        client.connect().await;
        for register in [&members.host_register, &members.joiner_register] {
            crate::channel_runner::send_prepared_message(
                &client,
                &channel_keys,
                register.clone(),
                None,
            )
            .await
            .unwrap();
        }
        process_held_starts(
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &client,
            &channel_keys,
            &members.host,
        )
        .await;
        assert_eq!(
            lobby.keygen.map(|keygen| keygen.keygen_event_id),
            Some(EventId::from(start.id))
        );
    }

    #[tokio::test]
    async fn start_keygen_rejects_malformed_e_tag() {
        let members = TwoMembers::new().await;
        let encoded = bincode::encode_to_vec(
            &KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 1,
            },
            BINCODE_CONFIG,
        )
        .unwrap();
        let bad_start = EventBuilder::new(KIND_FROSTSNAP_KEYGEN_LOBBY, BASE64.encode(encoded))
            .tag(nostr_sdk::Tag::event(members.host_register.id))
            .tag(nostr_sdk::Tag::custom(
                nostr_sdk::TagKind::e(),
                vec!["not-valid-hex".to_string()],
            ))
            .build(members.host.public_key())
            .sign_with_keys(&members.host)
            .unwrap();

        let (lobby, emitted) = members
            .joiner_processes(&[&members.host_register, &bad_start])
            .await;
        assert!(
            lobby.keygen.is_none(),
            "StartKeygen with any malformed e-tag must be rejected"
        );
        assert!(emitted
            .iter()
            .all(|e| !matches!(e, LobbyEvent::KeygenResolved { .. })));
    }

    #[tokio::test]
    async fn start_keygen_rejects_wrong_kind_register() {
        use crate::channel_runner::send_prepared_message;
        use nostr_relay_builder::MockRelay;

        let host = Keys::generate();
        let encoded_reg = bincode::encode_to_vec(
            &KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(21),
                    name: "spoof".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            BINCODE_CONFIG,
        )
        .unwrap();
        // Kind 42 (ChannelMessage) smuggling bincode-encoded Register bytes.
        let wrong_kind_ev = EventBuilder::new(Kind::ChannelMessage, BASE64.encode(encoded_reg))
            .build(host.public_key())
            .sign_with_keys(&host)
            .unwrap();

        let valid_reg = lobby_event(
            &host,
            KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(22),
                    name: "real".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            vec![],
        )
        .await;
        let start = lobby_event(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 1,
            },
            vec![wrong_kind_ev.id.into(), valid_reg.id.into()],
        )
        .await;

        // Path 1: wrong-kind event fetched from relay must be filtered out by fetch_inner_events.
        // The valid Register on the same relay proves the fetch ran and returned events.
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x46; 16]));
        for event in [&wrong_kind_ev, &valid_reg] {
            let out = send_prepared_message(&client, &channel_keys, event.clone(), None)
                .await
                .unwrap();
            assert!(!out.success.is_empty(), "{:?}", out.failed);
        }

        let mut lobby = LobbyState {
            initiator: Some(host.public_key().into()),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &client,
            &channel_keys,
            &host,
        )
        .await;
        assert!(
            lobby.keygen.is_none(),
            "fetch_inner_events must ignore non-lobby inner kinds"
        );
        assert!(
            !runtime
                .events_by_id
                .contains_key(&EventId::from(wrong_kind_ev.id)),
            "wrong-kind event must not enter events_by_id"
        );
        assert!(
            runtime
                .events_by_id
                .contains_key(&EventId::from(valid_reg.id)),
            "the fetch must have returned the valid Register"
        );

        // Path 2: even if already present in events_by_id, StartKeygen must permanently reject it.
        let mut runtime2 = LobbyRuntime::default();
        runtime2
            .events_by_id
            .insert(wrong_kind_ev.id.into(), wrong_kind_ev);
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime2,
            &(),
            &Client::default(),
            &channel_keys,
            &host,
        )
        .await;
        assert!(lobby.keygen.is_none());
        assert!(!runtime2.events_by_id.contains_key(&EventId::from(start.id)));
    }

    #[tokio::test]
    async fn out_of_order_leave_cancels_start_keygen_unless_rejoined() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        async fn make_reg(k: &Keys, dev_i: u32, ts: u64) -> Event {
            lobby_event_at(
                k,
                KeygenLobbyMessage::Register {
                    devices: vec![DeviceRegistration {
                        device_id: valid_device_id(dev_i),
                        name: format!("d-{dev_i}"),
                        kind: DeviceKind::Frostsnap,
                        third_party: None,
                    }],
                },
                vec![],
                ts,
            )
            .await
        }

        let host_reg = make_reg(&host, 30, 100).await;
        let joiner_reg1 = make_reg(&joiner, 31, 100).await;
        let joiner_leave = lobby_event_at(&joiner, KeygenLobbyMessage::Leave, vec![], 105).await;

        let make_start = |j_reg: &Event, ts: u64| {
            let selected = vec![
                SelectedCoordinator {
                    register_event_id: host_reg.id.into(),
                    pubkey: host.public_key().into(),
                },
                SelectedCoordinator {
                    register_event_id: j_reg.id.into(),
                    pubkey: joiner.public_key().into(),
                },
            ];
            let invites = build_subchannel_invites(&host, &selected).unwrap();
            let e_tags = selected.iter().map(|s| s.register_event_id).collect();
            lobby_event_at(
                &host,
                KeygenLobbyMessage::StartKeygen {
                    invites,
                    threshold: 2,
                },
                e_tags,
                ts,
            )
        };

        async fn run_seq(
            host_pk: PublicKey,
            joiner_keys: &Keys,
            events: &[&Event],
        ) -> (LobbyState, Vec<LobbyEvent>) {
            let mut lobby = LobbyState {
                initiator: Some(host_pk),
                key_name: Some("wallet".into()),
                purpose: Some(KeyPurpose::Test),
                ..Default::default()
            };
            let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = {
                let emitted = emitted.clone();
                ().inspect(move |e: &LobbyEvent| emitted.lock().unwrap().push(e.clone()))
            };
            let channel_keys =
                ChannelKeys::from_access_structure_id(&frostsnap_core::AccessStructureId([0; 32]));
            let mut runtime = LobbyRuntime::default();
            for ev in events {
                process_event(
                    ev,
                    &mut lobby,
                    &[],
                    &mut runtime,
                    &sink,
                    &Client::default(),
                    &channel_keys,
                    joiner_keys,
                )
                .await;
            }
            let emitted = emitted.lock().unwrap().clone();
            (lobby, emitted)
        }

        let host_pk: PublicKey = host.public_key().into();

        // Case 1: Leave(t=105) after joiner_reg1(t=100) arrives BEFORE StartKeygen(t=102).
        let start1 = make_start(&joiner_reg1, 102).await;
        let (lobby1, emitted1) = run_seq(
            host_pk,
            &joiner,
            &[&host_reg, &joiner_reg1, &joiner_leave, &start1],
        )
        .await;
        assert!(
            lobby1.cancelled,
            "Leave after referenced Register arriving before StartKeygen must cancel"
        );
        assert!(lobby1.keygen.is_none());
        assert!(emitted1
            .iter()
            .any(|e| matches!(e, LobbyEvent::Cancelled { .. })));
        assert!(!emitted1
            .iter()
            .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })));

        // Case 2: Joiner rejoined with joiner_reg2(t=110) AFTER joiner_leave(t=105).
        let joiner_reg2 = make_reg(&joiner, 32, 110).await;
        let start2 = make_start(&joiner_reg2, 112).await;
        let (lobby2, emitted2) = run_seq(
            host_pk,
            &joiner,
            &[
                &host_reg,
                &joiner_reg1,
                &joiner_leave,
                &joiner_reg2,
                &start2,
            ],
        )
        .await;
        assert!(
            !lobby2.cancelled,
            "prior Leave before a rejoined Register must not cancel StartKeygen"
        );
        assert!(lobby2.keygen.is_some());
        assert!(emitted2
            .iter()
            .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })));
    }

    #[tokio::test]
    async fn all_acked_is_suppressed_when_invite_is_missing() {
        let members = TwoMembers::new().await;
        // Joiner IS selected in e-tags, but host omitted joiner's subchannel invite.
        let host_only = vec![SelectedCoordinator {
            register_event_id: members.host_register.id.into(),
            pubkey: members.host.public_key().into(),
        }];
        let start_missing_invite = lobby_event(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&members.host, &host_only).unwrap(),
                threshold: 2,
            },
            vec![
                members.host_register.id.into(),
                members.joiner_register.id.into(),
            ],
        )
        .await;
        let ack = members.ack(&start_missing_invite).await;

        let (lobby, emitted) = members
            .joiner_processes(&[
                &members.host_register,
                &members.joiner_register,
                &start_missing_invite,
                &ack,
            ])
            .await;

        assert!(lobby.keygen.as_ref().is_some_and(|r| r.all_acked()));
        assert!(
            !emitted
                .iter()
                .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })),
            "missing invite must not emit KeygenResolved"
        );
        assert!(
            !emitted.iter().any(|e| matches!(e, LobbyEvent::AllAcked)),
            "AllAcked must not fire when KeygenResolved was never emitted locally"
        );
    }

    #[tokio::test]
    async fn an_invalid_host_start_still_counts_as_a_start() {
        let members = TwoMembers::new().await;
        let selected = vec![
            SelectedCoordinator {
                register_event_id: members.host_register.id.into(),
                pubkey: members.host.public_key().into(),
            },
            SelectedCoordinator {
                register_event_id: members.joiner_register.id.into(),
                pubkey: members.joiner.public_key().into(),
            },
        ];
        let e_tags: Vec<EventId> = selected.iter().map(|s| s.register_event_id).collect();
        // A start no member can resolve (threshold 99) and a valid one. Whether a member
        // drops the bad one first or resolves the good one first, both count.
        let bad = lobby_event_at(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&members.host, &selected).unwrap(),
                threshold: 99,
            },
            e_tags.clone(),
            100,
        )
        .await;
        let good = lobby_event_at(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&members.host, &selected).unwrap(),
                threshold: 2,
            },
            e_tags,
            101,
        )
        .await;

        for order in [
            [
                &members.host_register,
                &members.joiner_register,
                &bad,
                &good,
            ],
            [
                &members.host_register,
                &members.joiner_register,
                &good,
                &bad,
            ],
        ] {
            let (lobby, _) = members.joiner_processes(&order).await;
            assert!(lobby.cancelled);
        }
    }

    #[tokio::test]
    async fn same_second_registers_keep_the_lower_event_id_in_any_order() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        let register = |i: u32| KeygenLobbyMessage::Register {
            devices: vec![DeviceRegistration {
                device_id: valid_device_id(50 + i),
                name: format!("device-{i}"),
                kind: DeviceKind::Frostsnap,
                third_party: None,
            }],
        };
        let a = lobby_event_at(&joiner, register(0), vec![], 100).await;
        let b = lobby_event_at(&joiner, register(1), vec![], 100).await;
        let lower = if a.id < b.id { &a } else { &b };
        let channel_keys =
            ChannelKeys::from_access_structure_id(&frostsnap_core::AccessStructureId([0; 32]));

        for order in [[&a, &b], [&b, &a]] {
            let mut lobby = LobbyState {
                initiator: Some(host.public_key().into()),
                ..Default::default()
            };
            let mut runtime = LobbyRuntime::default();
            for event in order {
                process_event(
                    event,
                    &mut lobby,
                    &[],
                    &mut runtime,
                    &(),
                    &Client::default(),
                    &channel_keys,
                    &host,
                )
                .await;
            }
            let info = &lobby.participants[&PublicKey::from(joiner.public_key())];
            assert_eq!(info.register_event_id, Some(lower.id.into()));
        }
    }

    #[tokio::test]
    async fn older_register_does_not_overwrite_newer_register() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        let old_reg = lobby_event_at(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(40),
                    name: "old-device".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            vec![],
            100,
        )
        .await;
        let new_reg = lobby_event_at(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(41),
                    name: "new-device".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            vec![],
            200,
        )
        .await;

        let mut lobby = LobbyState {
            initiator: Some(host.public_key().into()),
            ..Default::default()
        };
        let channel_keys =
            ChannelKeys::from_access_structure_id(&frostsnap_core::AccessStructureId([0; 32]));
        let mut runtime = LobbyRuntime::default();

        // Newer arrives live first, older arrives later via backfill.
        process_event(
            &new_reg,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &Client::default(),
            &channel_keys,
            &host,
        )
        .await;
        process_event(
            &old_reg,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &Client::default(),
            &channel_keys,
            &host,
        )
        .await;

        let info = &lobby.participants[&PublicKey::from(joiner.public_key())];
        assert_eq!(
            info.register_event_id,
            Some(new_reg.id.into()),
            "older out-of-order Register must not overwrite newer ParticipantInfo"
        );
        assert_eq!(info.devices[0].device_id, valid_device_id(41));
    }

    /// Every order of `items`, by Heap's algorithm.
    fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        fn heap<T: Clone>(k: usize, items: &mut Vec<T>, out: &mut Vec<Vec<T>>) {
            if k <= 1 {
                out.push(items.clone());
                return;
            }
            for i in 0..k {
                heap(k - 1, items, out);
                let swap = if k.is_multiple_of(2) { i } else { 0 };
                items.swap(swap, k - 1);
            }
        }
        let mut out = Vec::new();
        heap(items.len(), &mut items.to_vec(), &mut out);
        out
    }

    #[tokio::test]
    async fn membership_is_the_same_in_every_delivery_order() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        let joiner_pk = PublicKey::from(joiner.public_key());
        let register = |ts: u64| {
            lobby_event_at(
                &joiner,
                KeygenLobbyMessage::Register {
                    devices: vec![DeviceRegistration {
                        device_id: valid_device_id(60 + ts as u32),
                        name: format!("d-{ts}"),
                        kind: DeviceKind::Frostsnap,
                        third_party: None,
                    }],
                },
                vec![],
                ts,
            )
        };
        let presence = |ts| lobby_event_at(&joiner, KeygenLobbyMessage::Presence, vec![], ts);
        let leave = |ts| lobby_event_at(&joiner, KeygenLobbyMessage::Leave, vec![], ts);
        let r11 = register(11).await;
        let r13 = register(13).await;
        type Membership = Option<(ParticipantStatus, Option<EventId>)>;
        let cases: Vec<(Vec<Event>, Membership)> = vec![
            // A Leave after the Register removes the member.
            (vec![presence(10).await, r11.clone(), leave(12).await], None),
            // A Presence after the Leave brings the member back, without the old Register.
            (
                vec![
                    presence(10).await,
                    r11.clone(),
                    leave(12).await,
                    presence(13).await,
                ],
                Some((ParticipantStatus::Joining, None)),
            ),
            // A Register after the Leave brings the member back with that Register, and a
            // Presence never downgrades the member.
            (
                vec![
                    r11.clone(),
                    leave(12).await,
                    r13.clone(),
                    presence(13).await,
                ],
                Some((ParticipantStatus::Ready, Some(r13.id.into()))),
            ),
            // A Leave in the same second as the Register wins.
            (vec![register(12).await, leave(12).await], None),
        ];
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x48; 16]));
        for (events, expected) in cases {
            for order in permutations(&events) {
                let mut lobby = LobbyState {
                    initiator: Some(host.public_key().into()),
                    ..Default::default()
                };
                let mut runtime = LobbyRuntime::default();
                for event in &order {
                    process_event(
                        event,
                        &mut lobby,
                        &[],
                        &mut runtime,
                        &(),
                        &Client::default(),
                        &channel_keys,
                        &host,
                    )
                    .await;
                }
                let membership = lobby
                    .participants
                    .get(&joiner_pk)
                    .map(|p| (p.status, p.register_event_id));
                assert_eq!(membership, expected, "delivery order {order:?}");
            }
        }
    }

    #[tokio::test]
    async fn stale_pre_rejoin_leave_after_start_or_rejoin_is_ignored() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        let host_pk: PublicKey = host.public_key().into();
        let joiner_pk: PublicKey = joiner.public_key().into();

        let make_reg = |k: &Keys, dev_i: u32, ts: u64| {
            let k = k.clone();
            async move {
                lobby_event_at(
                    &k,
                    KeygenLobbyMessage::Register {
                        devices: vec![DeviceRegistration {
                            device_id: valid_device_id(dev_i),
                            name: format!("d-{dev_i}"),
                            kind: DeviceKind::Frostsnap,
                            third_party: None,
                        }],
                    },
                    vec![],
                    ts,
                )
                .await
            }
        };

        let host_reg = make_reg(&host, 50, 100).await;
        let joiner_reg1 = make_reg(&joiner, 51, 100).await;
        let stale_leave = lobby_event_at(&joiner, KeygenLobbyMessage::Leave, vec![], 105).await;
        let joiner_reg2 = make_reg(&joiner, 52, 110).await;

        let selected = vec![
            SelectedCoordinator {
                register_event_id: host_reg.id.into(),
                pubkey: host_pk,
            },
            SelectedCoordinator {
                register_event_id: joiner_reg2.id.into(),
                pubkey: joiner_pk,
            },
        ];
        let start = lobby_event_at(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&host, &selected).unwrap(),
                threshold: 2,
            },
            selected.iter().map(|s| s.register_event_id).collect(),
            112,
        )
        .await;

        let channel_keys =
            ChannelKeys::from_access_structure_id(&frostsnap_core::AccessStructureId([0; 32]));

        // Case 1: Stale Leave(105) arrives AFTER StartKeygen(112, R2(110)) -> must NOT cancel.
        let mut lobby = LobbyState {
            initiator: Some(host_pk),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        for ev in [&host_reg, &joiner_reg1, &joiner_reg2, &start, &stale_leave] {
            process_event(
                ev,
                &mut lobby,
                &[],
                &mut runtime,
                &(),
                &Client::default(),
                &channel_keys,
                &joiner,
            )
            .await;
        }
        assert!(
            !lobby.cancelled,
            "stale pre-rejoin Leave(105) delivered after StartKeygen(R2@110) must not cancel"
        );
        assert!(lobby.participants.contains_key(&joiner_pk));

        // Case 2: Before StartKeygen, stale Leave(105) arriving AFTER Register2(110) must not remove joiner.
        let mut lobby_pre = LobbyState {
            initiator: Some(host_pk),
            ..Default::default()
        };
        let mut runtime_pre = LobbyRuntime::default();
        for ev in [&joiner_reg2, &stale_leave] {
            process_event(
                ev,
                &mut lobby_pre,
                &[],
                &mut runtime_pre,
                &(),
                &Client::default(),
                &channel_keys,
                &host,
            )
            .await;
        }
        assert!(
            lobby_pre.participants.contains_key(&joiner_pk),
            "stale Leave(105) must not evict newer Register2(110) from participants"
        );
    }

    #[tokio::test]
    async fn start_keygen_fetched_register_prevents_older_register_overwrite() {
        use crate::channel_runner::send_prepared_message;
        use nostr_relay_builder::MockRelay;

        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;

        let host = Keys::generate();
        let joiner = Keys::generate();
        let host_pk: PublicKey = host.public_key().into();
        let joiner_pk: PublicKey = joiner.public_key().into();
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x47; 16]));

        let host_reg = lobby_event_at(
            &host,
            KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(60),
                    name: "host-dev".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            vec![],
            200,
        )
        .await;
        let joiner_new_reg = lobby_event_at(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(61),
                    name: "new-dev".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            vec![],
            200,
        )
        .await;
        let joiner_old_reg = lobby_event_at(
            &joiner,
            KeygenLobbyMessage::Register {
                devices: vec![DeviceRegistration {
                    device_id: valid_device_id(62),
                    name: "old-dev".into(),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            },
            vec![],
            100,
        )
        .await;

        // Publish only the newer registers to the relay; StartKeygen fetches them on demand.
        send_prepared_message(&client, &channel_keys, host_reg.clone(), None)
            .await
            .unwrap();
        send_prepared_message(&client, &channel_keys, joiner_new_reg.clone(), None)
            .await
            .unwrap();

        let selected = vec![
            SelectedCoordinator {
                register_event_id: host_reg.id.into(),
                pubkey: host_pk,
            },
            SelectedCoordinator {
                register_event_id: joiner_new_reg.id.into(),
                pubkey: joiner_pk,
            },
        ];
        let start = lobby_event_at(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&host, &selected).unwrap(),
                threshold: 2,
            },
            selected.iter().map(|s| s.register_event_id).collect(),
            205,
        )
        .await;

        let mut lobby = LobbyState {
            initiator: Some(host_pk),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &client,
            &channel_keys,
            &joiner,
        )
        .await;
        assert!(lobby.keygen.is_some());

        // Now an older Register(t=100) arrives late; it must NOT overwrite fetched Register(t=200).
        process_event(
            &joiner_old_reg,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &client,
            &channel_keys,
            &joiner,
        )
        .await;
        let info = &lobby.participants[&joiner_pk];
        assert_eq!(
            info.register_event_id,
            Some(joiner_new_reg.id.into()),
            "older Register arriving after StartKeygen fetched a newer one must not overwrite ParticipantInfo"
        );
        assert_eq!(info.devices[0].device_id, valid_device_id(61));
    }

    #[tokio::test]
    async fn start_keygen_selecting_an_older_register_keeps_the_newer_one_in_participants() {
        let host = Keys::generate();
        let joiner = Keys::generate();
        let host_pk: PublicKey = host.public_key().into();
        let joiner_pk: PublicKey = joiner.public_key().into();
        let register = |seed: u32| KeygenLobbyMessage::Register {
            devices: vec![DeviceRegistration {
                device_id: valid_device_id(seed),
                name: format!("d-{seed}"),
                kind: DeviceKind::Frostsnap,
                third_party: None,
            }],
        };
        let host_reg = lobby_event_at(&host, register(70), vec![], 100).await;
        let joiner_old = lobby_event_at(&joiner, register(71), vec![], 100).await;
        let joiner_new = lobby_event_at(&joiner, register(72), vec![], 110).await;
        let selected = vec![
            SelectedCoordinator {
                register_event_id: host_reg.id.into(),
                pubkey: host_pk,
            },
            SelectedCoordinator {
                register_event_id: joiner_old.id.into(),
                pubkey: joiner_pk,
            },
        ];
        let start = lobby_event_at(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: build_subchannel_invites(&host, &selected).unwrap(),
                threshold: 2,
            },
            selected.iter().map(|s| s.register_event_id).collect(),
            120,
        )
        .await;

        let mut lobby = LobbyState {
            initiator: Some(host_pk),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x49; 16]));
        for event in [&host_reg, &joiner_old, &joiner_new, &start] {
            process_event(
                event,
                &mut lobby,
                &[],
                &mut runtime,
                &(),
                &Client::default(),
                &channel_keys,
                &joiner,
            )
            .await;
        }
        let resolved = lobby.keygen.as_ref().expect("the start resolves");
        assert_eq!(
            resolved.participants[1].devices[0].device_id,
            valid_device_id(71)
        );
        let info = &lobby.participants[&joiner_pk];
        assert_eq!(info.register_event_id, Some(joiner_new.id.into()));
        assert_eq!(info.devices[0].device_id, valid_device_id(72));
    }

    #[tokio::test]
    async fn host_messages_from_before_this_lobby_are_ignored() {
        let members = TwoMembers::new().await;
        let selected = vec![
            SelectedCoordinator {
                register_event_id: members.host_register.id.into(),
                pubkey: members.host.public_key().into(),
            },
            SelectedCoordinator {
                register_event_id: members.joiner_register.id.into(),
                pubkey: members.joiner.public_key().into(),
            },
        ];
        let e_tags: Vec<EventId> = selected.iter().map(|s| s.register_event_id).collect();
        let start_at = |at: u64| {
            let (host, selected, e_tags) = (members.host.clone(), selected.clone(), e_tags.clone());
            async move {
                lobby_event_at(
                    &host,
                    KeygenLobbyMessage::StartKeygen {
                        invites: build_subchannel_invites(&host, &selected).unwrap(),
                        threshold: 2,
                    },
                    e_tags,
                    at,
                )
                .await
            }
        };
        // Someone invited to an earlier lobby of the same host copies its start and its cancel
        // into this lobby, which the host created at 200.
        let old_start = start_at(100).await;
        let old_cancel =
            lobby_event_at(&members.host, KeygenLobbyMessage::CancelLobby, vec![], 101).await;
        let start = start_at(300).await;

        let mut lobby = LobbyState {
            initiator: Some(members.host.public_key().into()),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime {
            created_at: Some(Timestamp::from_secs(200)),
            ..Default::default()
        };
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x4e; 16]));
        for event in [
            &members.host_register,
            &members.joiner_register,
            &old_start,
            &old_cancel,
            &start,
        ] {
            process_event(
                event,
                &mut lobby,
                &[],
                &mut runtime,
                &(),
                &Client::default(),
                &channel_keys,
                &members.joiner,
            )
            .await;
        }
        assert!(!lobby.cancelled);
        assert_eq!(
            lobby.keygen.map(|keygen| keygen.keygen_event_id),
            Some(EventId::from(start.id))
        );
    }

    #[tokio::test]
    async fn timed_register_lookups_stop_after_a_bound() {
        let members = TwoMembers::new().await;
        let start = lobby_event(
            &members.host,
            KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 1,
            },
            vec![members.host_register.id.into()],
        )
        .await;
        let mut lobby = LobbyState {
            initiator: Some(members.host.public_key().into()),
            key_name: Some("wallet".into()),
            purpose: Some(KeyPurpose::Test),
            ..Default::default()
        };
        let mut runtime = LobbyRuntime::default();
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x48; 16]));
        // A client without relays never finishes a lookup.
        process_event(
            &start,
            &mut lobby,
            &[],
            &mut runtime,
            &(),
            &Client::default(),
            &channel_keys,
            &members.host,
        )
        .await;
        let mut waits = Vec::new();
        while let Some(at) = runtime.lookup_retry_at.take() {
            waits.push(at.saturating_duration_since(tokio::time::Instant::now()));
            process_held_starts(
                &mut lobby,
                &[],
                &mut runtime,
                &(),
                &Client::default(),
                &channel_keys,
                &members.host,
            )
            .await;
            assert!(waits.len() <= REGISTER_LOOKUP_RETRIES as usize);
        }
        assert_eq!(waits.len(), REGISTER_LOOKUP_RETRIES as usize);
        assert!(waits.windows(2).all(|pair| pair[1] > pair[0]), "{waits:?}");
    }

    #[tokio::test]
    async fn a_host_start_from_another_lobby_doesnt_block_a_start_here() {
        use crate::channel_runner::send_outer_at;
        use nostr_relay_builder::MockRelay;

        let relay = MockRelay::run().await.unwrap();
        let connect = || async {
            let client = Client::builder().build();
            client.add_relay(relay.url().await).await.unwrap();
            client.connect().await;
            client
        };
        let host = Keys::generate();
        let identity = || crate::NostrIdentity::Generated {
            nsec: crate::Nsec(nostr_sdk::ToBech32::to_bech32(host.secret_key()).unwrap()),
            name: "host".into(),
            created_at: 1_700_000_000,
        };
        let invite = LobbyInvite {
            secret: ChannelSecret([0x4f; 16]),
            host: host.public_key().into(),
        };
        let meta = LobbyChannelMetadata {
            key_name: "wallet".into(),
            purpose: KeyPurpose::Test,
        };
        let creation = LobbyClient::new(invite.clone())
            .build_creation_event(&host, &meta)
            .await
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let first = LobbyClient::new(invite.clone())
            .run(
                connect().await,
                identity(),
                Some(creation),
                UnboundedSink(tx),
            )
            .await
            .unwrap();
        first
            .register_devices(&host, vec![])
            .await
            .unwrap_or_else(|_| panic!("the host registers"));
        drop(first);

        // A start the host signed for an earlier lobby, copied in with an old date, so a new
        // handle replays it before this lobby's creation event.
        let now = Timestamp::now().as_secs();
        let old_start = lobby_event_at(
            &host,
            KeygenLobbyMessage::StartKeygen {
                invites: vec![],
                threshold: 1,
            },
            vec![EventId([0x99; 32])],
            now - 100,
        )
        .await;
        send_outer_at(
            &connect().await,
            &invite.channel_keys(),
            &old_start,
            Timestamp::from_secs(now - 100),
        )
        .await;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = LobbyClient::new(invite)
            .run(connect().await, identity(), None, UnboundedSink(tx))
            .await
            .unwrap();
        let devices = vec![DeviceRegistration {
            device_id: valid_device_id(7),
            name: "d-7".into(),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }];
        let register = handle
            .register_devices(&host, devices)
            .await
            .unwrap()
            .inner_event_id;
        let selected = [SelectedCoordinator {
            register_event_id: register,
            pubkey: host.public_key().into(),
        }];
        assert!(handle.start_keygen(&host, &selected, 1).await.is_ok());
    }

    fn pi() -> ThirdPartySigner {
        ThirdPartySigner {
            manufacturer: "OpenFROST".into(),
            model: "Pi Zero".into(),
        }
    }

    /// A Frostsnap device and a third-party signer, registered by a member of this version.
    fn devices_with_a_pi() -> Vec<DeviceRegistration> {
        vec![
            DeviceRegistration {
                device_id: valid_device_id(11),
                name: "blue".into(),
                kind: DeviceKind::Frostsnap,
                third_party: None,
            },
            DeviceRegistration {
                device_id: valid_device_id(12),
                name: "pi".into(),
                kind: DeviceKind::Frostsnap,
                third_party: Some(pi()),
            },
        ]
    }

    /// The lobby message types as members before the third-party extension derived them.
    mod before_the_extension {
        use super::*;

        #[derive(Debug, bincode::Encode, bincode::Decode)]
        pub struct DeviceRegistration {
            pub device_id: DeviceId,
            pub name: String,
            pub kind: DeviceKind,
        }

        #[derive(Debug, bincode::Encode, bincode::Decode)]
        pub enum KeygenLobbyMessage {
            Presence,
            Register { devices: Vec<DeviceRegistration> },
        }
    }

    fn register_bytes(event: &Event) -> Vec<u8> {
        BASE64.decode(&event.content).unwrap()
    }

    #[tokio::test]
    async fn a_register_names_its_third_party_signers_and_older_members_still_read_it() {
        let keys = Keys::generate();
        let msg = KeygenLobbyMessage::Register {
            devices: devices_with_a_pi(),
        };
        let event = lobby_event(&keys, msg, vec![]).await;

        let Ok(KeygenLobbyMessage::Register { devices }) = decode_lobby_message(&event) else {
            panic!("a Register comes back as a Register");
        };
        assert_eq!(devices[0].third_party, None);
        assert_eq!(devices[1].third_party, Some(pi()));

        let (old, _) = bincode::decode_from_slice::<before_the_extension::KeygenLobbyMessage, _>(
            &register_bytes(&event),
            BINCODE_CONFIG,
        )
        .unwrap();
        let before_the_extension::KeygenLobbyMessage::Register { devices } = old else {
            panic!("an older member reads a Register");
        };
        let ids: Vec<_> = devices.iter().map(|device| device.device_id).collect();
        assert_eq!(ids, [valid_device_id(11), valid_device_id(12)]);
        assert_eq!(devices[1].name, "pi");
    }

    #[tokio::test]
    async fn a_register_without_third_party_signers_keeps_its_old_bytes() {
        let keys = Keys::generate();
        let mut devices = devices_with_a_pi();
        devices[1].third_party = None;
        let event = lobby_event(
            &keys,
            KeygenLobbyMessage::Register {
                devices: devices.clone(),
            },
            vec![],
        )
        .await;

        let old = before_the_extension::KeygenLobbyMessage::Register {
            devices: devices
                .into_iter()
                .map(|device| before_the_extension::DeviceRegistration {
                    device_id: device.device_id,
                    name: device.name,
                    kind: device.kind,
                })
                .collect(),
        };
        assert_eq!(
            register_bytes(&event),
            bincode::encode_to_vec(&old, BINCODE_CONFIG).unwrap()
        );
    }

    #[tokio::test]
    async fn a_register_extension_that_doesnt_fit_is_ignored() {
        let keys = Keys::generate();
        let msg = KeygenLobbyMessage::Register {
            devices: devices_with_a_pi(),
        };
        let too_long = ThirdPartySigner {
            manufacturer: "x".repeat(ThirdPartySigner::FIELD_MAX + 1),
            model: "Pi".into(),
        };
        let not_printable = ThirdPartySigner {
            manufacturer: "Open\nFROST".into(),
            model: "Pi".into(),
        };
        let extensions: [RegisterExtension; 3] = [
            vec![Some(pi())],
            vec![None, Some(too_long)],
            vec![Some(not_printable), None],
        ];
        for extension in extensions {
            let mut bytes = bincode::encode_to_vec(&msg, BINCODE_CONFIG).unwrap();
            bytes.extend(bincode::encode_to_vec(&extension, BINCODE_CONFIG).unwrap());
            let event =
                nostr_sdk::EventBuilder::new(KIND_FROSTSNAP_KEYGEN_LOBBY, BASE64.encode(bytes))
                    .build(keys.public_key())
                    .sign(&keys)
                    .await
                    .unwrap();
            let Ok(KeygenLobbyMessage::Register { devices }) = decode_lobby_message(&event) else {
                panic!("the message still decodes");
            };
            assert!(devices.iter().all(|device| device.third_party.is_none()));
        }
    }

    #[tokio::test]
    async fn the_lobby_and_its_start_keep_a_members_third_party_signers() {
        let mut members = TwoMembers::new().await;
        members.host_register = lobby_event(
            &members.host,
            KeygenLobbyMessage::Register {
                devices: devices_with_a_pi(),
            },
            vec![],
        )
        .await;
        let start = members.start(2).await;

        let (lobby, _) = members
            .joiner_processes(&[&members.host_register, &members.joiner_register, &start])
            .await;

        let host: PublicKey = members.host.public_key().into();
        assert_eq!(lobby.participants[&host].devices[1].third_party, Some(pi()));
        let selected = &lobby.keygen.unwrap().participants;
        let host_devices = &selected.iter().find(|p| p.pubkey == host).unwrap().devices;
        assert_eq!(host_devices[1].third_party, Some(pi()));
    }
}
