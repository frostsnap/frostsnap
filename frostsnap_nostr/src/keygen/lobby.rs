use crate::channel::{ChannelKeys, ChannelSecret};
use crate::channel_runner::{
    decode_bincode, extract_e_tags, ChannelInfraEvent, ChannelMessageDraft, ChannelRunner,
    ChannelRunnerEvent, ChannelRunnerHandle, GroupMember, SendOutcome, BINCODE_CONFIG,
};
use crate::{EventId, PublicKey};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_coordinator::Sink;
use frostsnap_core::{coordinator::BeginKeygen, device::KeyPurpose, DeviceId, KeygenId};
use nostr_sdk::{nips::nip44, Client, Event, EventBuilder, Keys, Kind};
use rand_core::OsRng;
use std::collections::{BTreeMap, HashMap, HashSet};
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

#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct DeviceRegistration {
    pub device_id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
}

#[derive(Clone, Debug, bincode::Encode, bincode::Decode, PartialEq, Eq)]
pub enum DeviceKind {
    Frostsnap,
    AppKey,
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
    fn upsert_joining(&mut self, author: PublicKey) {
        self.participants
            .entry(author)
            .or_insert_with(|| ParticipantInfo {
                pubkey: author,
                status: ParticipantStatus::Joining,
                devices: Vec::new(),
                register_event_id: None,
            });
    }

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
    /// The initiator aborted the lobby with `CancelLobby`, or a selected
    /// participant left after `StartKeygen`. Receivers should drop their handles.
    Cancelled,
    /// Every selected participant has published `AckKeygen` (or is the
    /// initiator, whose `StartKeygen` publication counts as the implicit
    /// ack). Consumers can now begin the DKG protocol on the subchannel.
    AllAcked,
}

// =============================================================================
// Helpers
// =============================================================================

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
async fn fetch_inner_events(
    client: &Client,
    channel_keys: &ChannelKeys,
    missing_ids: &HashSet<EventId>,
) -> Vec<Event> {
    use crate::channel_runner::find_channel_events;
    use nostr_sdk::nips::nip44::v2::ConversationKey;

    if missing_ids.is_empty() {
        return Vec::new();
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
    found
}

// =============================================================================
// Client
// =============================================================================

pub struct LobbyClient {
    channel_keys: ChannelKeys,
    channel_secret: ChannelSecret,
}

impl LobbyClient {
    pub fn new(channel_secret: ChannelSecret) -> Self {
        let channel_keys = ChannelKeys::from_channel_secret(&channel_secret);
        Self {
            channel_keys,
            channel_secret,
        }
    }

    pub fn invite_link(&self) -> String {
        self.channel_secret.keygen_invite_link()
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
        let mut runner = ChannelRunner::new(self.channel_keys.clone())
            .with_message_expiration(KEYGEN_MESSAGE_TTL)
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
        tokio::spawn(async move {
            let mut lobby = LobbyState::default();
            // Latest member block from the runner (block pattern).
            let mut members: Vec<GroupMember> = Vec::new();
            let mut events_by_id: HashMap<EventId, Event> = HashMap::new();
            while let Some(event) = events.recv().await {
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
                            lobby.initiator = Some(creation_author);
                            lobby.upsert_joining(creation_author);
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

                            if has_initiator_cancel(&events_by_id, creation_author) {
                                lobby.cancelled = true;
                                sink.send(LobbyEvent::Cancelled);
                            } else if !lobby.cancelled
                                && lobby.keygen.is_none()
                                && lobby.key_name.is_some()
                                && lobby.purpose.is_some()
                            {
                                if let Some(start) =
                                    find_held_start(&events_by_id, creation_author, None)
                                {
                                    process_event(
                                        &start,
                                        &mut lobby,
                                        &members,
                                        &mut events_by_id,
                                        &sink,
                                        &client,
                                        &channel_keys,
                                        &event_loop_keys,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                    ChannelRunnerEvent::AppEvent { inner_event, ack } => {
                        if inner_event.kind == KIND_FROSTSNAP_KEYGEN_LOBBY {
                            process_event(
                                &inner_event,
                                &mut lobby,
                                &members,
                                &mut events_by_id,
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
                        sink.send(snapshot(&lobby, &members));
                    }
                    ChannelRunnerEvent::ChatMessage { .. } => {}
                }
            }
        });

        let handle = LobbyHandle { runner_handle };

        // Joiners publish Presence so others see them in `Joining` state
        // before they've picked devices. Hosts skip — they're already
        // surfaced via the ChannelCreation handler upserting them.
        if !is_host {
            if let Err(e) = handle.announce_presence(&local_nostr_keys).await {
                tracing::warn!(error = %e, "failed to announce initial presence");
            }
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
    pub async fn start_keygen(
        &self,
        keys: &Keys,
        selected_coordinators: &[SelectedCoordinator],
        threshold: u16,
    ) -> Result<SendOutcome> {
        let invites = build_subchannel_invites(keys, selected_coordinators)?;
        let msg = KeygenLobbyMessage::StartKeygen { invites, threshold };
        let e_tags: Vec<EventId> = selected_coordinators
            .iter()
            .map(|selected| selected.register_event_id)
            .collect();
        self.send(keys, &msg, &e_tags).await
    }

    /// Publish `Leave` so other participants remove us from their lobby
    /// view. Idempotent.
    pub async fn leave(&self, keys: &Keys) -> Result<SendOutcome> {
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
        let draft = ChannelMessageDraft::app(KIND_FROSTSNAP_KEYGEN_LOBBY, msg, e_tags.to_vec())?;
        self.runner_handle.dispatch(keys, draft).await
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

fn find_held_start(
    events_by_id: &HashMap<EventId, Event>,
    initiator: PublicKey,
    required_register_id: Option<EventId>,
) -> Option<Event> {
    events_by_id
        .values()
        .filter(|event| {
            PublicKey::from(event.pubkey) == initiator
                && required_register_id.is_none_or(|reg_id| extract_e_tags(event).contains(&reg_id))
                && matches!(
                    decode_bincode(event),
                    Ok(KeygenLobbyMessage::StartKeygen { .. })
                )
        })
        .min_by_key(|event| (event.created_at, event.id))
        .cloned()
}

fn has_initiator_cancel(events_by_id: &HashMap<EventId, Event>, initiator: PublicKey) -> bool {
    events_by_id.values().any(|event| {
        PublicKey::from(event.pubkey) == initiator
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
    events_by_id: &mut HashMap<EventId, Event>,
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

    events_by_id.insert(event_id, inner_event.clone());

    let msg: KeygenLobbyMessage = match decode_bincode(inner_event) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(event_id = %event_id, error = %e, "failed to decode keygen lobby message");
            return;
        }
    };

    let is_initiator = lobby.initiator.as_ref() == Some(&author);

    match msg {
        KeygenLobbyMessage::Presence => {
            lobby.upsert_joining(author);
            sink.send(snapshot(lobby, members));
        }
        KeygenLobbyMessage::Register { devices } => {
            if let Err(reason) = validate_register_devices(&author, &devices) {
                tracing::warn!(event_id = %event_id, %author, reason, "invalid Register, ignoring");
                return;
            }
            lobby.process_register(author, event_id, devices);
            sink.send(snapshot(lobby, members));
            // A start that arrived before this Register was held back; retry it now. Filter by
            // `lobby.initiator` before picking the earliest so a back-dated forged start from a
            // non-initiator cannot shadow the host's start.
            if !lobby.cancelled && lobby.keygen.is_none() {
                if let Some(initiator) = lobby.initiator {
                    if let Some(start) = find_held_start(events_by_id, initiator, Some(event_id)) {
                        Box::pin(process_event(
                            &start,
                            lobby,
                            members,
                            events_by_id,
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
            // The first start wins. A host can retry a start that a relay stored without
            // confirming, and taking the retry would drop the acks already given.
            if lobby.keygen.is_some() {
                tracing::warn!(event_id = %event_id, "StartKeygen after a keygen already started, ignoring");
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

            let e_tags = extract_e_tags(inner_event);
            if e_tags.is_empty() || e_tags.len() > MAX_START_KEYGEN_E_TAGS {
                tracing::warn!(
                    event_id = %event_id,
                    e_tag_count = e_tags.len(),
                    max = MAX_START_KEYGEN_E_TAGS,
                    "StartKeygen has invalid e-tag count; ignoring"
                );
                return;
            }

            let register_event_ids = &e_tags[..];

            // Resolve referenced events, fetching any unseen ones in a single relay round-trip.
            let missing_ids: HashSet<EventId> = register_event_ids
                .iter()
                .copied()
                .filter(|ref_id| !events_by_id.contains_key(ref_id))
                .collect();
            if !missing_ids.is_empty() {
                for inner in fetch_inner_events(client, channel_keys, &missing_ids).await {
                    events_by_id.insert(inner.id.into(), inner);
                }
            }

            let mut registers = Vec::new();
            for &reg_id in register_event_ids {
                match events_by_id.get(&reg_id) {
                    Some(reg_event) => match decode_bincode::<KeygenLobbyMessage>(reg_event) {
                        Ok(KeygenLobbyMessage::Register { devices }) => {
                            registers.push((PublicKey::from(reg_event.pubkey), reg_id, devices));
                        }
                        Ok(other) => {
                            tracing::warn!(%reg_id, msg_type = ?std::mem::discriminant(&other), "e-tag references non-Register event; ignoring StartKeygen");
                            return;
                        }
                        Err(e) => {
                            tracing::warn!(%reg_id, error = %e, "failed to decode referenced register event; ignoring StartKeygen");
                            return;
                        }
                    },
                    None => {
                        // Dropping the member would leave us with a different keygen from
                        // everyone else, so wait: the Register arm retries this start.
                        tracing::info!(%reg_id, "StartKeygen waiting for a Register it references");
                        return;
                    }
                }
            }

            if let Err(reason) = validate_start_registers(&registers) {
                tracing::warn!(event_id = %event_id, reason, "StartKeygen contains invalid or colliding ids, ignoring");
                return;
            }

            // Core panics on a threshold the selected devices can't meet, and an honest host
            // can send one, so drop it here before any coordinator acts on it.
            let n_devices: usize = registers.iter().map(|(_, _, devices)| devices.len()).sum();
            if threshold == 0 || usize::from(threshold) > n_devices {
                tracing::warn!(event_id = %event_id, threshold, n_devices, "StartKeygen threshold can't be met, ignoring");
                return;
            }

            // Make sure the lobby's `participants` map covers everyone in
            // the selected set, even when their `Register` was fetched
            // on-demand via the relay (e.g. we joined late and never saw it
            // land live). Without this, the FFI's `pending.participants`
            // filter_map would silently drop them.
            let participants = registers
                .into_iter()
                .map(|(pubkey, reg_id, devices)| {
                    lobby.process_register(pubkey, reg_id, devices.clone());
                    SelectedParticipant { pubkey, devices }
                })
                .collect();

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
            for ack in events_by_id.values() {
                let ack_author = PublicKey::from(ack.pubkey);
                if extract_e_tags(ack).first() == Some(&event_id)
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
            let e_tags = extract_e_tags(inner_event);
            if e_tags.first() != Some(&resolved.keygen_event_id) {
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
            let local_included = resolved.includes(&PublicKey::from(local_nostr_keys.public_key()));
            sink.send(snapshot(lobby, members));
            if now_all_acked && local_included {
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
            let was_selected = lobby.keygen.as_ref().is_some_and(|r| r.includes(&author));
            let removed = lobby.participants.remove(&author).is_some();
            if was_selected {
                lobby.cancelled = true;
                sink.send(LobbyEvent::Cancelled);
            } else if removed {
                sink.send(snapshot(lobby, members));
            }
        }
        KeygenLobbyMessage::CancelLobby => {
            if !is_initiator {
                tracing::warn!(event_id = %event_id, author = %author, "CancelLobby from non-initiator, ignoring");
                return;
            }
            lobby.cancelled = true;
            sink.send(LobbyEvent::Cancelled);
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
        ChannelMessageDraft::app(KIND_FROSTSNAP_KEYGEN_LOBBY, &msg, e_tags)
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
            let mut events_by_id = HashMap::new();
            for event in events {
                process_event(
                    event,
                    &mut lobby,
                    &[],
                    &mut events_by_id,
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
    async fn held_starts_resolve_to_the_earliest() {
        let members = TwoMembers::new().await;
        let starts = [members.start(1).await, members.start(2).await];
        let earliest = starts
            .iter()
            .min_by_key(|event| (event.created_at, event.id))
            .unwrap();

        for order in [[0, 1], [1, 0]] {
            let (lobby, _) = members
                .joiner_processes(&[
                    &members.host_register,
                    &starts[order[0]],
                    &starts[order[1]],
                    &members.joiner_register,
                ])
                .await;
            assert_eq!(
                lobby.keygen.unwrap().keygen_event_id,
                EventId::from(earliest.id)
            );
        }
    }

    #[tokio::test]
    async fn retried_start_keeps_the_first_and_its_acks() {
        let members = TwoMembers::new().await;
        let first = members.start(2).await;
        let ack = members.ack(&first).await;
        let retry = members.start(1).await;

        let (lobby, _) = members
            .joiner_processes(&[
                &members.host_register,
                &members.joiner_register,
                &first,
                &ack,
                &retry,
            ])
            .await;

        let keygen = lobby.keygen.unwrap();
        assert_eq!(keygen.keygen_event_id, EventId::from(first.id));
        assert!(keygen.all_acked());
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

    #[test]
    fn invite_link_uses_keygen_scheme() {
        let secret = ChannelSecret([0x42; 16]);
        let client = LobbyClient::new(secret.clone());
        let link = client.invite_link();
        assert!(
            link.starts_with("frostsnap://keygen/"),
            "unexpected link scheme: {link}"
        );
        let parsed = crate::channel::parse_keygen_link(&link).unwrap();
        assert_eq!(parsed.0, secret.0);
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
                let mut events_by_id = HashMap::new();
                for event in &events {
                    process_event(
                        event,
                        &mut lobby,
                        &[],
                        &mut events_by_id,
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
        let mut events_by_id = HashMap::new();
        for ev in &reg_events {
            process_event(
                ev,
                &mut lobby,
                &[],
                &mut events_by_id,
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
            &mut events_by_id,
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
    }

    #[tokio::test]
    async fn start_keygen_fetches_multiple_missing_registers_in_one_pass() {
        use crate::channel_runner::send_prepared_message;
        use nostr_relay_builder::MockRelay;

        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;

        let members = TwoMembers::new().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x44; 16]));

        // Publish both Register events directly to the relay, leaving `events_by_id` empty.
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
        let mut events_by_id = HashMap::new();
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let emitted = emitted.clone();
            ().inspect(move |event: &LobbyEvent| emitted.lock().unwrap().push(event.clone()))
        };

        process_event(
            &start,
            &mut lobby,
            &[],
            &mut events_by_id,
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
        assert!(events_by_id.contains_key(&EventId::from(members.host_register.id)));
        assert!(events_by_id.contains_key(&EventId::from(members.joiner_register.id)));
        assert!(emitted
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, LobbyEvent::KeygenResolved { .. })));
    }
}
