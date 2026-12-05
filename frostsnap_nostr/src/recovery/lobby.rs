use crate::channel::{ChannelKeys, LobbyInvite};
use crate::channel_runner::{
    decode_bincode, decode_bincode_with_rest, decode_extension, ChannelInfraEvent,
    ChannelMessageDraft, ChannelRunner, ChannelRunnerEvent, ChannelRunnerHandle, GroupMember,
    SendOutcome, BINCODE_CONFIG,
};
use crate::keygen::{DeviceKind, ThirdPartySigner};
use crate::send_clock::SendClock;
use crate::signing::ChannelParticipant;
use crate::{EventId, PublicKey};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frost_backup::recovery::SearchTooLarge;
use frostsnap_coordinator::Sink;
use frostsnap_core::{
    coordinator::restoration::{RecoverShare, RecoveringAccessStructure},
    device::KeyPurpose,
    message::HeldShare2,
    schnorr_fun::frost::{Fingerprint, ShareImage},
    AccessStructureRef, DeviceId,
};
use nostr_sdk::{Client, Event, EventBuilder, Kind};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// NIP-based custom kind for recovery-lobby wire messages.
/// (Keygen uses 9002; recovery follows in the same range.)
pub const KIND_FROSTSNAP_RECOVERY_LOBBY: Kind = Kind::Custom(9003);

/// Most shares one member keeps in the pool. A member posts one share per device, so this
/// leaves room for any member's devices.
const MAX_SHARES_PER_AUTHOR: usize = 32;

/// Most shares in the pool. The pool takes shares generously, since the work cap below bounds
/// the search, and this cap bounds only memory.
const MAX_SHARES: usize = 64;

/// Most work one fuzzy recovery search does, in the units of
/// [`frost_backup::recovery::find_valid_subset_within`]. A search this long takes about two
/// seconds on a laptop. A pool of honest shares takes one step whatever the threshold, so only
/// junk makes a search this long.
const MAX_SEARCH_WORK: usize = 60_000;

/// Most lobby events held before the creation event arrives.
const MAX_PRE_GATE_EVENTS: usize = 256;

/// How long a held Finish looks on the relays for the shares it names.
const FINISH_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a held Finish waits for its missing shares after the lookup ends, before the lobby
/// reports it as failed. It keeps waiting after that.
const FINISH_SHARE_GRACE: Duration = Duration::from_secs(3);

/// Most shares one Finish may name, the most the pool holds.
const MAX_FINISH_REFS: usize = MAX_SHARES;

/// Most work verifying one Finish does. A Finish names the shares on the key, which takes one
/// step, so only a Finish that names other shares gets near this.
const MAX_FINISH_WORK: usize = MAX_SEARCH_WORK / 10;

/// Most Share events the lobby remembers by id, beyond the ones the newest Finish names.
const MAX_SHARE_EVENTS: usize = 4 * MAX_SHARES;

// =============================================================================
// Wire types
// =============================================================================

/// Payloads carried on the recovery-lobby channel.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub enum RecoveryLobbyMessage {
    /// Explicit "I am here" — parallels keygen's `Presence`.
    Presence,
    /// Contribute a share to the pool.
    Share(SharePost),
    /// Leader-only. Locks in the winning share subset. `share_refs`
    /// point at the `EventId`s of prior `Share` events.
    Finish { share_refs: Vec<EventId> },
    /// Idempotent departure — parallels keygen's `Leave`.
    Leave,
    /// Leader-only. Aborts the lobby.
    CancelLobby,
}

/// Flat wire payload for one contributed share. Deliberately NOT the
/// `frostsnap_core::coordinator::restoration::RecoverShare` type —
/// keeps the wire schema stable while core evolves the internal
/// representation. Same trick keygen uses with `DeviceRegistration`.
#[derive(Clone, Debug)]
pub struct SharePost {
    pub device_id: DeviceId,
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub share_image: ShareImage,
    pub needs_consolidation: bool,
    /// Who made the device, when it's a signer from another manufacturer. It travels in the
    /// message's extension, which members that predate the field never read, so this type's own
    /// encoding leaves it out.
    pub third_party: Option<ThirdPartySigner>,
}

// The encoding members have always sent. `third_party` goes in the extension after the message.
impl bincode::Encode for SharePost {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        bincode::Encode::encode(&self.device_id, encoder)?;
        bincode::Encode::encode(&self.device_name, encoder)?;
        bincode::Encode::encode(&self.device_kind, encoder)?;
        bincode::Encode::encode(&self.share_image, encoder)?;
        bincode::Encode::encode(&self.needs_consolidation, encoder)
    }
}

impl<Context> bincode::Decode<Context> for SharePost {
    fn decode<D: bincode::de::Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        Ok(Self {
            device_id: bincode::Decode::decode(decoder)?,
            device_name: bincode::Decode::decode(decoder)?,
            device_kind: bincode::Decode::decode(decoder)?,
            share_image: bincode::Decode::decode(decoder)?,
            needs_consolidation: bincode::Decode::decode(decoder)?,
            third_party: None,
        })
    }
}

bincode::impl_borrow_decode!(SharePost);

/// What a `Share` carries after the message itself: the device's [`ThirdPartySigner`]. Members
/// write it only when the device has one. Members that predate it ignore the bytes after the
/// message, and an extension that doesn't decode counts as absent.
type ShareExtension = ThirdPartySigner;

/// A recovery lobby message as it goes out, with a `Share`'s extension when it has one.
struct LobbyWire<'a>(&'a RecoveryLobbyMessage);

impl bincode::Encode for LobbyWire<'_> {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        bincode::Encode::encode(self.0, encoder)?;
        match self.0 {
            RecoveryLobbyMessage::Share(SharePost {
                third_party: Some(signer),
                ..
            }) => <ShareExtension as bincode::Encode>::encode(signer, encoder),
            _ => Ok(()),
        }
    }
}

/// Decodes a recovery lobby message, putting a `Share`'s signer from its extension on the post.
pub(crate) fn decode_lobby_message(inner_event: &Event) -> Result<RecoveryLobbyMessage> {
    let (mut msg, rest) = decode_bincode_with_rest::<RecoveryLobbyMessage>(inner_event)?;
    // Only a Share has an extension, so other messages never parse what follows them.
    if let RecoveryLobbyMessage::Share(post) = &mut msg {
        post.third_party =
            decode_extension::<ShareExtension>(&rest).filter(ThirdPartySigner::is_valid);
    }
    Ok(msg)
}

impl SharePost {
    /// Lift the wire payload into a `RecoverShare` for `fuzzy_recovery`.
    /// The `HeldShare2::{access_structure_ref, threshold, key_name,
    /// purpose}` fields are set to `None` — the wire schema doesn't
    /// carry them, and we don't want the transport to be a path for
    /// forged "trusted" metadata.
    pub fn to_recover_share(&self) -> RecoverShare {
        RecoverShare {
            held_by: self.device_id,
            held_share: HeldShare2 {
                access_structure_ref: None,
                share_image: self.share_image,
                threshold: None,
                key_name: None,
                purpose: None,
                needs_consolidation: self.needs_consolidation,
            },
        }
    }
}

/// Leader-authored, bincode-encoded and base64-wrapped into the
/// NIP-28 `ChannelCreation` event's `content` field. Same pattern as
/// keygen's `LobbyChannelMetadata`. Immutable for the life of the
/// channel.
#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct RecoveryChannelMetadata {
    pub key_name: String,
    pub purpose: KeyPurpose,
    pub threshold_hint: Option<u16>,
}

impl RecoveryChannelMetadata {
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

// =============================================================================
// Fold state
// =============================================================================

/// One `SharePost` as observed in the fold — payload plus its
/// nostr envelope for downstream references.
#[derive(Clone, Debug)]
pub struct ObservedShare {
    pub event_id: EventId,
    pub author: PublicKey,
    pub post: SharePost,
}

#[derive(Clone, Debug)]
pub struct RecoveryParticipantInfo {
    pub pubkey: PublicKey,
    pub joined_at_secs: u64,
    pub posted_shares: Vec<EventId>,
    pub left: bool,
}

#[derive(Clone, Debug)]
pub struct RecoveryLobbyState {
    pub metadata: RecoveryChannelMetadata,
    /// The channel creator (authorized to publish Finish/CancelLobby).
    /// Mirrors keygen's `LobbyState.initiator` — UIs badge this row.
    pub leader: PublicKey,
    pub participants: HashMap<PublicKey, RecoveryParticipantInfo>,
    pub shares: Vec<ObservedShare>,
    pub current_recovery: Option<RecoveredKey>,
    pub finished: Option<FinishedRecovery>,
    pub cancelled: bool,
    /// The pool turned a share away, or the last search ran out of work, so the lobby can't
    /// find the key by itself. The leader can still finish with shares it names. Anyone with
    /// the lobby's link can cause this by posting shares, and they can't reach a new lobby,
    /// so the fix is a new lobby whose link goes only to the group.
    pub too_many_shares: bool,
    /// A Finish from the leader that waits for shares the lobby hasn't seen yet.
    pub pending_finish: Option<PendingFinish>,
}

/// How far a held Finish has come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingFinish {
    pub missing: u32,
    pub total: u32,
    /// The lookup and the grace period passed with shares still missing. The lobby keeps the
    /// Finish, so a late share still finishes it.
    pub gave_up: bool,
}

impl RecoveryLobbyState {
    /// The recovered wallet's pubkey -> share-index assignment,
    /// derived from the leader-verified winning subset only (the
    /// assignment must describe the recovered access structure, not
    /// every posted share). Feeds the coordination channel's
    /// creation metadata when recovery has to (re)create it.
    pub fn channel_participants(&self) -> Vec<ChannelParticipant> {
        let Some(finished) = &self.finished else {
            return Vec::new();
        };
        let mut by_author: std::collections::BTreeMap<PublicKey, std::collections::BTreeSet<u32>> =
            Default::default();
        for share_ref in &finished.share_refs {
            if let Some(obs) = self.shares.iter().find(|o| o.event_id == *share_ref) {
                let Ok(index) = u32::try_from(obs.post.share_image.index) else {
                    tracing::warn!(
                        event_id = %obs.event_id,
                        "skipping share with index outside u32 range"
                    );
                    continue;
                };
                by_author.entry(obs.author).or_default().insert(index);
            }
        }
        // A share index two members posted can't name one owner. Every member refuses a
        // creation event that names an index twice, so such an index stays open instead.
        let mut owners_of: std::collections::BTreeMap<u32, usize> = Default::default();
        for index in by_author.values().flatten() {
            *owners_of.entry(*index).or_default() += 1;
        }
        for indices in by_author.values_mut() {
            indices.retain(|index| {
                let shared = owners_of[index] > 1;
                if shared {
                    tracing::warn!(index, "two members posted the same share index");
                }
                !shared
            });
        }
        by_author.retain(|_, indices| !indices.is_empty());
        by_author
            .into_iter()
            .map(|(pubkey, indices)| ChannelParticipant {
                pubkey,
                share_indices: indices.into_iter().collect(),
            })
            .collect()
    }
}

/// The consumer-facing snapshot: the lobby's app fold plus the
/// channel's member block (runner-owned; see
/// [`ChannelInfraEvent::Members`]). One stream, one payload — names
/// and avatars come from `members`, protocol facts from `state`.
/// The wrapper stashes the latest member block unconditionally (no
/// metadata gate on that slot), so profile events arriving before
/// the creation event ride out with the first snapshot instead of
/// being dropped.
#[derive(Clone, Debug)]
pub struct RecoveryLobbySnapshot {
    pub state: RecoveryLobbyState,
    pub members: Vec<GroupMember>,
}

/// Fuzzy-recovery result — the current "if everyone posted their
/// share, this is what we'd get" snapshot. Leader UIs use this to
/// know when it's safe to publish `Finish`.
#[derive(Clone, Debug)]
pub struct RecoveredKey {
    pub access_structure_ref: AccessStructureRef,
    pub winning_share_refs: Vec<EventId>,
}

/// Latched post-`Finish` recovery outcome, as seen by consumers.
/// The `SharedKey` is NOT part of this — it never crosses the FRB
/// boundary, and lives beside this value in the runtime handle's
/// `finished_slot`, consumed by `persist_recovered`.
#[derive(Clone, Debug)]
pub struct FinishedRecovery {
    pub access_structure_ref: AccessStructureRef,
    pub share_refs: Vec<EventId>,
}

// =============================================================================
// Sink event stream
// =============================================================================

#[derive(Clone, Debug)]
pub enum RecoveryLobbyEvent {
    StateChanged(RecoveryLobbySnapshot),
    RecoveryAvailable(RecoveredKey),
    /// The `RecoveringAccessStructure` + metadata ride here so the
    /// FRB layer can stash them in its finished_slot alongside the
    /// FRB-safe `FinishedRecovery`. They never cross the FRB boundary.
    Finished(
        FinishedRecovery,
        RecoveringAccessStructure,
        String,
        KeyPurpose,
    ),
    FinishVerificationFailed,
    /// The lobby ended. A cancelled lobby never finishes.
    Cancelled {
        reason: RecoveryCancelReason,
    },
}

/// Why a recovery lobby ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryCancelReason {
    /// The leader sent `CancelLobby`.
    LeaderCancelled,
    /// The leader's creation event carries metadata the lobby can't read.
    MalformedMetadata,
}

// =============================================================================
// Client
// =============================================================================

pub struct RecoveryLobbyClient {
    channel_keys: ChannelKeys,
    invite: LobbyInvite,
    metadata: Option<RecoveryChannelMetadata>,
    /// FROST fingerprint used to verify reconstructed shared keys.
    /// Production callers stick with the default; tests use a
    /// cheaper fingerprint to avoid grinding cost.
    fingerprint: Fingerprint,
}

impl RecoveryLobbyClient {
    /// The leader builds the invite from a random secret and its own pubkey. A joiner parses it
    /// from the leader's link.
    pub fn new(invite: LobbyInvite) -> Self {
        Self {
            channel_keys: invite.channel_keys(),
            invite,
            metadata: None,
            fingerprint: Fingerprint::default(),
        }
    }

    /// Stash the metadata for `build_creation_event`. Leader-only.
    pub fn with_metadata(mut self, meta: RecoveryChannelMetadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    /// Override the fuzzy-recovery fingerprint. Tests pass a cheap
    /// fingerprint (e.g. `TEST_FINGERPRINT`); production sticks with
    /// `Fingerprint::default()`.
    pub fn with_fingerprint(mut self, fingerprint: Fingerprint) -> Self {
        self.fingerprint = fingerprint;
        self
    }

    /// `frostsnap://recovery/<secret hex>/<leader pubkey hex>` invite link.
    pub fn invite_link(&self) -> String {
        self.invite.recovery_link()
    }

    /// Build the NIP-28 `ChannelCreation` event carrying the stashed
    /// `RecoveryChannelMetadata`. Leader-only; requires `with_metadata`.
    pub async fn build_creation_event(&self, identity: &crate::NostrIdentity) -> Result<Event> {
        let metadata = self
            .metadata
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("build_creation_event requires with_metadata first"))?;
        let keys = identity.keys()?;
        let content = metadata.encode_content()?;
        let inner_event = EventBuilder::new(Kind::ChannelCreation, content)
            .build(keys.public_key())
            .sign(&keys)
            .await?;
        Ok(inner_event)
    }

    /// Spawn the per-lobby runner. Forwards `identity` to
    /// `ChannelRunner::with_identity(identity)?` — that call
    /// captures the signing Keys AND the in-channel profile publish
    /// policy. `init_event` is the leader's `ChannelCreation`; joiners
    /// pass `None`.
    pub async fn run(
        self,
        client: Client,
        identity: crate::NostrIdentity,
        init_event: Option<Event>,
        sink: impl Sink<RecoveryLobbyEvent> + Clone + Sync,
    ) -> Result<RecoveryLobbyHandle> {
        let local_pubkey = identity.public_key()?;
        // Only the leader in the invite may create the lobby. The check reads the author alone,
        // so the leader's own malformed metadata still cancels the lobby.
        let leader = self.invite.host;
        let mut runner = ChannelRunner::new(self.channel_keys.clone())
            .with_message_expiration(super::RECOVERY_MESSAGE_TTL)
            .with_creation_check(move |event| PublicKey::from(event.pubkey) == leader)
            .with_external_profile_fetch(false)
            .with_identity(identity)?;
        if let Some(init) = init_event {
            runner = runner.with_init_event(init);
        }
        let (runner_handle, mut events) = runner.run(client.clone()).await?;

        // Share only the folded state with the wrapper task — NOT a full
        // `ChannelRunnerHandle` clone. Keeping shutdown_tx alive here
        // would defeat the drop-of-last-handle-clone teardown chain.
        let state_for_task = runner_handle.state_arc();
        let fingerprint = self.fingerprint;
        let channel_keys = self.channel_keys.clone();
        let clock = Arc::new(SendClock::default());
        let event_loop_clock = clock.clone();
        tokio::spawn(async move {
            // Wrapper state — see plan §"Emission gate". Everything
            // held here is pre-gate scratch: we can't build a
            // `RecoveryLobbyState` before `RecoveryChannelMetadata`
            // arrives, so we buffer wire events until it does.
            let mut pre_gate_buffer: Vec<Event> = Vec::new();
            // Latest member block from the runner (block pattern).
            // Stashed unconditionally — NOT behind the metadata gate —
            // so early profile events ride out with the first
            // snapshot instead of being dropped.
            let mut members: Vec<GroupMember> = Vec::new();
            let mut fold: Option<RecoveryLobbyState> = None;
            let mut runtime = RecoveryRuntime::default();
            // Fuzzy recovery runs on a blocking thread, one search at a time.
            let (recovered_tx, mut recovered_rx) = mpsc::channel::<SearchResult>(1);
            // A held Finish's relay lookup reports back here.
            let (finish_lookup_tx, mut finish_lookup_rx) = mpsc::channel::<FinishLookupResult>(1);
            // A Finish is verified on a blocking thread too.
            let (verified_tx, mut verified_rx) = mpsc::channel::<VerifiedFinish>(1);

            loop {
                if let Some(state) = &fold {
                    start_finish_lookup(
                        state,
                        &mut runtime,
                        &client,
                        &channel_keys,
                        &finish_lookup_tx,
                    );
                    start_verification(state, &mut runtime, fingerprint, &verified_tx);
                }
                let finish_deadline = runtime.held_finish.as_ref().and_then(|held| held.deadline);
                let event = tokio::select! {
                    event = events.recv() => match event {
                        Some(event) => event,
                        None => {
                            event_loop_clock.caught_up();
                            break;
                        }
                    },
                    Some(verified) = verified_rx.recv() => {
                        if let Some(state) = &mut fold {
                            apply_verification(verified, state, &mut runtime, &members, &sink);
                        }
                        continue;
                    }
                    Some(result) = finish_lookup_rx.recv() => {
                        if let Some(state) = &mut fold {
                            finish_lookup_done(result, state, &mut runtime, &members, &sink);
                            start_recovery_search(state, &mut runtime, fingerprint, &recovered_tx);
                        }
                        continue;
                    }
                    _ = tokio::time::sleep_until(finish_deadline.unwrap_or_else(tokio::time::Instant::now)), if finish_deadline.is_some() => {
                        if let Some(state) = &mut fold {
                            finish_grace_passed(state, &mut runtime, &members, &sink);
                        }
                        continue;
                    }
                    Some(searched) = recovered_rx.recv() => {
                        runtime.recovery_in_flight = false;
                        runtime.search_too_large = searched.is_err();
                        let recovered = searched.unwrap_or(None);
                        if let Some(state) = &mut fold {
                            state.too_many_shares = runtime.too_many_shares();
                            // A Share that came in during the search may have replaced one the
                            // result names, and then the next search gives the answer. A share
                            // added meanwhile leaves the result usable, so a member who keeps
                            // posting can't hold every result back.
                            let still_pooled = recovered.as_ref().is_none_or(|recovered| {
                                recovered.winning_share_refs.iter().all(|id| {
                                    state.shares.iter().any(|share| share.event_id == *id)
                                })
                            });
                            if still_pooled && !state.cancelled && state.finished.is_none() {
                                state.current_recovery = recovered;
                                sink.send(snapshot(state, &members));
                                if let Some(recovered) = &state.current_recovery {
                                    sink.send(RecoveryLobbyEvent::RecoveryAvailable(
                                        recovered.clone(),
                                    ));
                                }
                            }
                            start_recovery_search(state, &mut runtime, fingerprint, &recovered_tx);
                        }
                        continue;
                    }
                };
                match event {
                    ChannelRunnerEvent::CreationEventReceived => {
                        // Metadata decoded here → fold created →
                        // buffered events replayed → first StateChanged.
                        let creation = state_for_task.lock().unwrap().creation_event.clone();
                        let Some(creation) = creation else { continue };
                        if fold.is_some() {
                            // Re-emit shouldn't happen (creation is
                            // once-latched inside the runner state);
                            // if it does, be idempotent.
                            continue;
                        }
                        match RecoveryChannelMetadata::decode_content(&creation.content) {
                            Ok(metadata) => {
                                let leader: PublicKey = creation.pubkey.into();
                                if leader == local_pubkey {
                                    event_loop_clock.observe(creation.created_at);
                                }
                                let mut state = RecoveryLobbyState {
                                    metadata,
                                    leader,
                                    participants: HashMap::new(),
                                    shares: Vec::new(),
                                    current_recovery: None,
                                    finished: None,
                                    cancelled: false,
                                    too_many_shares: false,
                                    pending_finish: None,
                                };
                                // Leader is a participant from t=0.
                                runtime.note_active(leader, creation.created_at);
                                runtime.created_at = Some(creation.created_at);
                                upsert_participant(
                                    &mut state,
                                    &runtime,
                                    leader,
                                    creation.created_at.as_secs(),
                                );

                                // Drain buffered events oldest-first so newest-first
                                // relay bursts replay Share events before Finish.
                                drain_pre_gate_buffer(
                                    &mut pre_gate_buffer,
                                    &mut state,
                                    &mut runtime,
                                    &members,
                                    &sink,
                                );
                                fold = Some(state);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    event_id = %creation.id,
                                    error = %e,
                                    "malformed RecoveryChannelMetadata; emitting Cancelled",
                                );
                                sink.send(RecoveryLobbyEvent::Cancelled {
                                    reason: RecoveryCancelReason::MalformedMetadata,
                                });
                                event_loop_clock.caught_up();
                                return;
                            }
                        }
                    }
                    ChannelRunnerEvent::AppEvent { inner_event, ack } => {
                        if inner_event.kind == KIND_FROSTSNAP_RECOVERY_LOBBY {
                            if PublicKey::from(inner_event.pubkey) == local_pubkey {
                                event_loop_clock.observe(inner_event.created_at);
                            }
                            match &mut fold {
                                Some(state) => {
                                    process_event(
                                        &inner_event,
                                        state,
                                        &mut runtime,
                                        &members,
                                        &sink,
                                    );
                                }
                                None => buffer_before_creation(
                                    &mut pre_gate_buffer,
                                    inner_event,
                                    leader,
                                ),
                            }
                        }
                        // Signal the dispatch ack AFTER processing so a
                        // local `dispatch` caller only resolves once
                        // the sink has fired for it.
                        if let Some(ack) = ack {
                            let _ = ack.send(());
                        }
                    }
                    ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
                        members: new_members,
                        ..
                    }) => {
                        members = new_members;
                        if let Some(state) = &fold {
                            if !state.cancelled && state.finished.is_none() {
                                sink.send(snapshot(state, &members));
                            }
                        }
                    }
                    ChannelRunnerEvent::ChatMessage { .. } => {}
                    ChannelRunnerEvent::ReplayComplete => {
                        event_loop_clock.caught_up();
                        runtime.replayed = true;
                    }
                }
                if let Some(state) = &fold {
                    start_recovery_search(state, &mut runtime, fingerprint, &recovered_tx);
                }
            }
        });

        Ok(RecoveryLobbyHandle {
            runner_handle,
            clock,
        })
    }
}

// =============================================================================
// Handle
// =============================================================================

#[derive(Clone)]
pub struct RecoveryLobbyHandle {
    runner_handle: ChannelRunnerHandle,
    clock: Arc<SendClock>,
}

impl RecoveryLobbyHandle {
    pub fn runner_handle(&self) -> &ChannelRunnerHandle {
        &self.runner_handle
    }

    pub async fn announce_presence(&self) -> Result<SendOutcome> {
        self.send(&RecoveryLobbyMessage::Presence, &[]).await
    }

    pub async fn post_share(&self, post: SharePost) -> Result<SendOutcome> {
        self.send(&RecoveryLobbyMessage::Share(post), &[]).await
    }

    /// Leader-only. Non-leader publishes are dropped receiver-side.
    pub async fn finish(&self, share_refs: Vec<EventId>) -> Result<SendOutcome> {
        self.send(&RecoveryLobbyMessage::Finish { share_refs }, &[])
            .await
    }

    pub async fn leave(&self) -> Result<SendOutcome> {
        self.send(&RecoveryLobbyMessage::Leave, &[]).await
    }

    /// Leader-only. Non-leader publishes are dropped receiver-side.
    pub async fn cancel_lobby(&self) -> Result<SendOutcome> {
        self.send(&RecoveryLobbyMessage::CancelLobby, &[]).await
    }

    async fn send(&self, msg: &RecoveryLobbyMessage, e_tags: &[EventId]) -> Result<SendOutcome> {
        let draft = ChannelMessageDraft::app(
            KIND_FROSTSNAP_RECOVERY_LOBBY,
            &LobbyWire(msg),
            e_tags.to_vec(),
        )?
        .created_at(self.clock.next().await);
        self.runner_handle.dispatch_signed(draft).await
    }
}

// =============================================================================
// Local-device derivation
// =============================================================================

/// Compute the set of local `DeviceId`s for a participant, by
/// walking the fold's `shares` for entries the participant
/// authored. A device is "mine" iff I posted a `SharePost` bearing
/// its DeviceId — the wire-level participants + shares view is the
/// single source of truth for what's local at persistence time.
///
/// Extracted so tests can exercise the derivation directly without
/// standing up the full FRB handle harness. Consumed by the FRB
/// wrapper's `persist_recovered`.
pub fn my_local_devices(
    state: &RecoveryLobbyState,
    me: PublicKey,
) -> std::collections::BTreeSet<DeviceId> {
    let Some(info) = state.participants.get(&me) else {
        return Default::default();
    };
    info.posted_shares
        .iter()
        .filter_map(|id| {
            state
                .shares
                .iter()
                .find(|obs| obs.event_id == *id)
                .map(|obs| obs.post.device_id)
        })
        .collect()
}

// =============================================================================
// Fold helpers
// =============================================================================

/// Event-loop state kept outside [`RecoveryLobbyState`] so its FFI mirror stays the same.
#[derive(Default)]
struct RecoveryRuntime {
    /// Each author's latest Presence or Share by `created_at`.
    active_at: HashMap<PublicKey, nostr_sdk::Timestamp>,
    /// Each author's latest Leave by `created_at`.
    leave_at: HashMap<PublicKey, nostr_sdk::Timestamp>,
    /// `(created_at, event id)` of the share in the pool for each author and device.
    share_order: HashMap<(PublicKey, DeviceId), (nostr_sdk::Timestamp, nostr_sdk::EventId)>,
    /// The pool changed since the last fuzzy recovery search started.
    recovery_dirty: bool,
    /// A fuzzy recovery search is running.
    recovery_in_flight: bool,
    /// The pool turned a share away because it was full.
    pool_refused: bool,
    /// The last search ran out of work.
    search_too_large: bool,
    /// Every Share seen, by event id, so a Finish can name a share that a newer share from the
    /// same device replaced in the pool.
    share_events: HashMap<EventId, ObservedShare>,
    /// Shares the newest Finish names that `share_events` lacks, because it was full when they
    /// arrived. A repost that replaces one of them in the pool doesn't lose it, and a newer
    /// Finish keeps only the ones it names, so this stays bounded across Finishes.
    finish_shares: HashMap<EventId, ObservedShare>,
    /// The runner has replayed what it loaded at start.
    replayed: bool,
    /// The newest Finish the lobby took, whether held, queued, being verified or applied. The
    /// lobby ignores a Finish no newer than this, so of the Finishes a member gets before the
    /// lobby finishes, the newest wins in any delivery order.
    newest_finish: Option<FinishOrder>,
    held_finish: Option<HeldFinish>,
    /// A Finish waiting for verification, and whether one is being verified.
    queued_verification: Option<QueuedVerification>,
    verifying: bool,
    /// When the leader created this lobby. A leader message no newer than this comes from
    /// another lobby, since the leader's clock stamps its own messages after its creation event.
    created_at: Option<nostr_sdk::Timestamp>,
}

/// A Finish's `(created_at, event id)`, which orders the leader's Finishes.
type FinishOrder = (nostr_sdk::Timestamp, nostr_sdk::EventId);

/// A Finish from the leader that waits for shares it names.
struct HeldFinish {
    order: FinishOrder,
    share_refs: Vec<EventId>,
    lookup: FinishLookup,
    /// The relay lookup for this Finish, which stops when a newer Finish takes its place.
    lookup_task: Option<tokio::task::AbortHandle>,
    deadline: Option<tokio::time::Instant>,
}

impl Drop for HeldFinish {
    fn drop(&mut self) {
        if let Some(task) = self.lookup_task.take() {
            task.abort();
        }
    }
}

/// A Finish whose shares have all arrived and wait for verification off the event loop.
struct QueuedVerification {
    order: FinishOrder,
    share_refs: Vec<EventId>,
    named: Vec<ObservedShare>,
}

impl QueuedVerification {
    fn verify(self, threshold_hint: Option<u16>, fingerprint: Fingerprint) -> VerifiedFinish {
        VerifiedFinish {
            ras: verify_finish(&self.named, threshold_hint, fingerprint),
            order: self.order,
            share_refs: self.share_refs,
            named: self.named,
        }
    }
}

/// What a verification found, for the event loop to apply.
struct VerifiedFinish {
    order: FinishOrder,
    share_refs: Vec<EventId>,
    named: Vec<ObservedShare>,
    ras: Option<RecoveringAccessStructure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinishLookup {
    NotStarted,
    Running,
    Done,
}

impl HeldFinish {
    fn missing(&self, state: &RecoveryLobbyState, runtime: &RecoveryRuntime) -> Vec<EventId> {
        self.share_refs
            .iter()
            .filter(|id| known_share(state, runtime, id).is_none())
            .copied()
            .collect()
    }
}

/// A Share the lobby has seen, from its memory of share events, the shares it keeps for the
/// newest Finish, or the pool. The memory stops at `MAX_SHARE_EVENTS`, and the pool still holds
/// what came after.
fn known_share<'a>(
    state: &'a RecoveryLobbyState,
    runtime: &'a RecoveryRuntime,
    id: &EventId,
) -> Option<&'a ObservedShare> {
    runtime
        .share_events
        .get(id)
        .or_else(|| runtime.finish_shares.get(id))
        .or_else(|| {
            state
                .shares
                .iter()
                .find(|observed| observed.event_id == *id)
        })
}

impl RecoveryRuntime {
    /// Whether a leader message stamped `at` belongs to this lobby. Someone invited to two of
    /// the leader's lobbies can copy the leader's signed messages from one into the other, and
    /// only the time tells them apart.
    fn is_this_lobbys(&self, at: nostr_sdk::Timestamp) -> bool {
        self.created_at.is_none_or(|created_at| at > created_at)
    }

    /// Remembers a Share by event id. Once the memory is full, a share the held Finish names
    /// still goes in `finish_shares`.
    fn remember_share(&mut self, observed: ObservedShare) {
        if self.share_events.len() < MAX_SHARE_EVENTS {
            self.share_events.insert(observed.event_id, observed);
        } else if self
            .held_finish
            .as_ref()
            .is_some_and(|held| held.share_refs.contains(&observed.event_id))
        {
            self.finish_shares.insert(observed.event_id, observed);
        }
    }

    /// Fills `finish_shares` for a new Finish. It keeps what the older Finishes kept and adds
    /// what only the pool holds, as far as the new Finish names those shares.
    fn keep_finish_shares(&mut self, share_refs: &[EventId], pool: &[ObservedShare]) {
        self.finish_shares.retain(|id, _| share_refs.contains(id));
        for pooled in pool {
            let id = pooled.event_id;
            if share_refs.contains(&id) && !self.share_events.contains_key(&id) {
                self.finish_shares.insert(id, pooled.clone());
            }
        }
    }

    fn too_many_shares(&self) -> bool {
        self.pool_refused || self.search_too_large
    }

    fn note_active(&mut self, author: PublicKey, at: nostr_sdk::Timestamp) {
        let latest = self.active_at.entry(author).or_insert(at);
        *latest = (*latest).max(at);
    }

    fn note_leave(&mut self, author: PublicKey, at: nostr_sdk::Timestamp) {
        let latest = self.leave_at.entry(author).or_insert(at);
        *latest = (*latest).max(at);
    }

    /// Whether `author`'s latest Leave is at least as new as their latest Presence or Share,
    /// so `left` comes out the same in any delivery order. A Leave in the same second wins,
    /// as in the keygen lobby.
    fn has_left(&self, author: &PublicKey) -> bool {
        self.leave_at.get(author).is_some_and(|left_at| {
            self.active_at
                .get(author)
                .is_none_or(|active_at| left_at >= active_at)
        })
    }
}

fn upsert_participant(
    state: &mut RecoveryLobbyState,
    runtime: &RecoveryRuntime,
    pubkey: PublicKey,
    joined_at_secs: u64,
) {
    let entry = state
        .participants
        .entry(pubkey)
        .or_insert(RecoveryParticipantInfo {
            pubkey,
            joined_at_secs,
            posted_shares: Vec::new(),
            left: false,
        });
    entry.left = runtime.has_left(&pubkey);
}

fn snapshot(state: &RecoveryLobbyState, members: &[GroupMember]) -> RecoveryLobbyEvent {
    RecoveryLobbyEvent::StateChanged(RecoveryLobbySnapshot {
        state: state.clone(),
        members: members.to_vec(),
    })
}

/// Holds an event that came before the creation event. The runner never delivers an inner event
/// twice, so a dropped event is gone for good. When the buffer is full, a leader's event takes
/// the place of the oldest event from anyone else, so a flood of other events can't cost the
/// lobby the leader's Finish or CancelLobby.
fn buffer_before_creation(pre_gate_buffer: &mut Vec<Event>, event: Event, leader: PublicKey) {
    if pre_gate_buffer.len() < MAX_PRE_GATE_EVENTS {
        pre_gate_buffer.push(event);
        return;
    }
    let from_leader = |event: &Event| PublicKey::from(event.pubkey) == leader;
    if from_leader(&event) {
        if let Some(oldest_other) = pre_gate_buffer.iter().position(|held| !from_leader(held)) {
            pre_gate_buffer.remove(oldest_other);
            pre_gate_buffer.push(event);
            return;
        }
    }
    tracing::warn!(event_id = %event.id, "recovery lobby buffer is full before the creation event");
}

fn drain_pre_gate_buffer(
    pre_gate_buffer: &mut Vec<Event>,
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    members: &[GroupMember],
    sink: &impl Sink<RecoveryLobbyEvent>,
) {
    let buffered_timestamps: HashMap<EventId, nostr_sdk::Timestamp> = pre_gate_buffer
        .iter()
        .map(|ev| (EventId::from(ev.id), ev.created_at))
        .collect();

    // Sort oldest-first while ensuring every buffered `Finish` sorts after all
    // buffered events referenced in its `share_refs` even on same-second ties or
    // minor clock skew, while preserving timestamp ordering against `CancelLobby`.
    // The key decodes each event, so compute it once per event.
    pre_gate_buffer.sort_by_cached_key(|ev| {
        if let Ok(RecoveryLobbyMessage::Finish { share_refs }) = decode_bincode(ev) {
            let max_ref_ts = share_refs
                .iter()
                .filter_map(|id| buffered_timestamps.get(id).copied())
                .max()
                .unwrap_or(ev.created_at);
            (ev.created_at.max(max_ref_ts), true, ev.id)
        } else {
            (ev.created_at, false, ev.id)
        }
    });

    for ev in pre_gate_buffer.drain(..) {
        process_event(&ev, state, runtime, members, sink);
    }
    if !state.cancelled && state.finished.is_none() {
        sink.send(snapshot(state, members));
    }
}

fn process_event(
    inner_event: &Event,
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    members: &[GroupMember],
    sink: &impl Sink<RecoveryLobbyEvent>,
) {
    if state.cancelled || state.finished.is_some() {
        return;
    }

    let event_id: EventId = inner_event.id.into();
    let author: PublicKey = inner_event.pubkey.into();

    let msg = match decode_lobby_message(inner_event) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(%event_id, error = %e, "failed to decode recovery lobby message");
            return;
        }
    };

    match msg {
        RecoveryLobbyMessage::Presence => {
            runtime.note_active(author, inner_event.created_at);
            upsert_participant(state, runtime, author, inner_event.created_at.as_secs());
            sink.send(snapshot(state, members));
        }
        RecoveryLobbyMessage::Share(post) => {
            if post.device_id.try_pubkey().is_none() {
                tracing::warn!(
                    %event_id,
                    %author,
                    "ignoring Share whose device id isn't a valid secp256k1 point"
                );
                return;
            }
            if u32::try_from(post.share_image.index).is_err() {
                tracing::warn!(%event_id, %author, "Share has index outside u32 range; ignoring");
                return;
            }
            runtime.note_active(author, inner_event.created_at);
            upsert_participant(state, runtime, author, inner_event.created_at.as_secs());
            runtime.remember_share(ObservedShare {
                event_id,
                author,
                post: post.clone(),
            });
            if add_share(state, runtime, inner_event, post) {
                runtime.recovery_dirty = true;
            }
            resolve_held_finish(state, runtime);
            sink.send(snapshot(state, members));
        }
        RecoveryLobbyMessage::Finish { share_refs } => {
            if author != state.leader {
                tracing::warn!(%event_id, %author, "Finish from non-leader; ignoring");
                return;
            }
            if !runtime.is_this_lobbys(inner_event.created_at) {
                tracing::warn!(%event_id, "Finish from before this lobby; ignoring");
                return;
            }
            let order = (inner_event.created_at, inner_event.id);
            if runtime.newest_finish.is_some_and(|newest| newest >= order) {
                tracing::warn!(%event_id, "Finish no newer than the newest one; ignoring");
                return;
            }
            if let Err(reason) = check_finish_refs(&share_refs, state.metadata.threshold_hint) {
                tracing::warn!(%event_id, reason, "malformed Finish");
                // Every failure comes with the state it leaves, so listeners needn't keep the
                // last one.
                sink.send(snapshot(state, members));
                sink.send(RecoveryLobbyEvent::FinishVerificationFailed);
                return;
            }
            // This Finish takes the place of every older one. A verification still running for
            // an older Finish comes back to a lobby that drops its result.
            runtime.newest_finish = Some(order);
            runtime.queued_verification = None;
            runtime.keep_finish_shares(&share_refs, &state.shares);
            let held = HeldFinish {
                order,
                share_refs,
                lookup: FinishLookup::NotStarted,
                lookup_task: None,
                deadline: None,
            };
            // The older held Finish goes either way, and its lookup stops.
            if held.missing(state, runtime).is_empty() {
                queue_verification(state, runtime, order, &held.share_refs);
                runtime.held_finish = None;
            } else {
                runtime.held_finish = Some(held);
            }
            update_pending_finish(state, runtime, false);
            sink.send(snapshot(state, members));
        }
        RecoveryLobbyMessage::Leave => {
            runtime.note_leave(author, inner_event.created_at);
            if let Some(entry) = state.participants.get_mut(&author) {
                entry.left = runtime.has_left(&author);
            }
            sink.send(snapshot(state, members));
        }
        RecoveryLobbyMessage::CancelLobby => {
            if author != state.leader {
                tracing::warn!(%event_id, %author, "CancelLobby from non-leader; ignoring");
                return;
            }
            if !runtime.is_this_lobbys(inner_event.created_at) {
                tracing::warn!(%event_id, "CancelLobby from before this lobby; ignoring");
                return;
            }
            runtime.held_finish = None;
            state.pending_finish = None;
            state.cancelled = true;
            sink.send(snapshot(state, members));
            sink.send(RecoveryLobbyEvent::Cancelled {
                reason: RecoveryCancelReason::LeaderCancelled,
            });
        }
    }
}

/// Why a Finish's share list can't stand, before any share arrives.
fn check_finish_refs(
    share_refs: &[EventId],
    threshold_hint: Option<u16>,
) -> std::result::Result<(), &'static str> {
    if share_refs.is_empty() {
        return Err("Finish names no shares");
    }
    if share_refs.len() > MAX_FINISH_REFS {
        return Err("Finish names more shares than the pool holds");
    }
    if share_refs.iter().collect::<BTreeSet<_>>().len() != share_refs.len() {
        return Err("Finish names a share twice");
    }
    if threshold_hint.is_some_and(|threshold| share_refs.len() < usize::from(threshold)) {
        return Err("Finish names fewer shares than the threshold");
    }
    Ok(())
}

/// Sets `pending_finish` from the held Finish.
fn update_pending_finish(state: &mut RecoveryLobbyState, runtime: &RecoveryRuntime, gave_up: bool) {
    state.pending_finish = runtime.held_finish.as_ref().map(|held| PendingFinish {
        missing: held.missing(state, runtime).len() as u32,
        total: held.share_refs.len() as u32,
        gave_up,
    });
}

/// Queues the held Finish for verification once every share it names has arrived, and
/// otherwise updates how many shares it still waits for.
fn resolve_held_finish(state: &mut RecoveryLobbyState, runtime: &mut RecoveryRuntime) {
    let Some(held) = &runtime.held_finish else {
        return;
    };
    if !held.missing(state, runtime).is_empty() {
        let gave_up = state
            .pending_finish
            .as_ref()
            .is_some_and(|pending| pending.gave_up);
        update_pending_finish(state, runtime, gave_up);
        return;
    }
    let (order, share_refs) = (held.order, held.share_refs.clone());
    queue_verification(state, runtime, order, &share_refs);
    runtime.held_finish = None;
    state.pending_finish = None;
}

/// Queues the newest Finish once every share it names has arrived, for verification off the
/// event loop. Only the newest Finish is ever held or queued, so the queue never goes back to
/// an older Finish.
fn queue_verification(
    state: &RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    order: FinishOrder,
    share_refs: &[EventId],
) {
    let named = share_refs
        .iter()
        .filter_map(|id| known_share(state, runtime, id).cloned())
        .collect();
    runtime.queued_verification = Some(QueuedVerification {
        order,
        share_refs: share_refs.to_vec(),
        named,
    });
}

/// Starts verifying the queued Finish on a blocking thread, one at a time.
fn start_verification(
    state: &RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    fingerprint: Fingerprint,
    verified_tx: &mpsc::Sender<VerifiedFinish>,
) {
    if runtime.verifying || state.cancelled || state.finished.is_some() {
        return;
    }
    let Some(queued) = runtime.queued_verification.take() else {
        return;
    };
    runtime.verifying = true;
    let threshold_hint = state.metadata.threshold_hint;
    let verified_tx = verified_tx.clone();
    tokio::spawn(async move {
        let verified =
            tokio::task::spawn_blocking(move || queued.verify(threshold_hint, fingerprint)).await;
        if let Ok(verified) = verified {
            let _ = verified_tx.send(verified).await;
        }
    });
}

/// Finishes the lobby when a verified Finish reconstructs a key, and reports the failure
/// otherwise. The shares it names join the pool and their authors' posted shares, so the
/// finished state lists every share the recovery used. A lobby that was cancelled or finished
/// meanwhile stays as it is, and so does a lobby that took a newer Finish meanwhile, since the
/// newer Finish gets its own verification.
fn apply_verification(
    verified: VerifiedFinish,
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    members: &[GroupMember],
    sink: &impl Sink<RecoveryLobbyEvent>,
) {
    runtime.verifying = false;
    if state.cancelled || state.finished.is_some() {
        return;
    }
    if runtime.newest_finish != Some(verified.order) {
        return;
    }
    let Some((ras, shared_key)) = verified
        .ras
        .and_then(|ras| ras.shared_key.clone().map(|key| (ras, key)))
    else {
        sink.send(snapshot(state, members));
        sink.send(RecoveryLobbyEvent::FinishVerificationFailed);
        return;
    };
    for observed in verified.named {
        if state.shares.iter().any(|o| o.event_id == observed.event_id) {
            continue;
        }
        if let Some(entry) = state.participants.get_mut(&observed.author) {
            entry.posted_shares.push(observed.event_id);
        }
        state.shares.push(observed);
    }
    runtime.held_finish = None;
    runtime.queued_verification = None;
    state.pending_finish = None;
    let finished = FinishedRecovery {
        access_structure_ref: AccessStructureRef::from_root_shared_key(&shared_key),
        share_refs: verified.share_refs,
    };
    state.finished = Some(finished.clone());
    sink.send(snapshot(state, members));
    sink.send(RecoveryLobbyEvent::Finished(
        finished,
        ras,
        state.metadata.key_name.clone(),
        state.metadata.purpose,
    ));
}

/// Verifies every queued Finish on the spot, for tests that drive the fold without its loop.
#[cfg(test)]
fn verify_queued_now(
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    members: &[GroupMember],
    sink: &impl Sink<RecoveryLobbyEvent>,
    fingerprint: Fingerprint,
) {
    while let Some(queued) = runtime.queued_verification.take() {
        if state.cancelled || state.finished.is_some() {
            return;
        }
        let verified = queued.verify(state.metadata.threshold_hint, fingerprint);
        apply_verification(verified, state, runtime, members, sink);
    }
}

/// The recovery the shares a Finish names give, when fuzzy recovery over only those shares
/// finds a key within `MAX_FINISH_WORK`.
fn verify_finish(
    named: &[ObservedShare],
    threshold_hint: Option<u16>,
    fingerprint: Fingerprint,
) -> Option<RecoveringAccessStructure> {
    let images: Vec<_> = named
        .iter()
        .map(|obs| obs.post.share_image.into())
        .collect();
    let subset = frost_backup::recovery::find_valid_subset_within(
        &images,
        fingerprint,
        threshold_hint.map(usize::from),
        MAX_FINISH_WORK,
    )
    .ok()??;
    Some(RecoveringAccessStructure {
        starting_threshold: threshold_hint,
        held_shares: named
            .iter()
            .map(|obs| obs.post.to_recover_share())
            .collect(),
        shared_key: Some(subset.shared_key.non_zero()?),
    })
}

/// Starts the relay lookup for a held Finish's missing shares, once the runner has replayed
/// what it loaded, so the lookup asks only for shares the replay didn't bring.
fn start_finish_lookup(
    state: &RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    client: &Client,
    channel_keys: &ChannelKeys,
    found_tx: &mpsc::Sender<FinishLookupResult>,
) {
    if !runtime.replayed || state.cancelled || state.finished.is_some() {
        return;
    }
    let Some(held) = &runtime.held_finish else {
        return;
    };
    if held.lookup != FinishLookup::NotStarted {
        return;
    }
    let order = held.order;
    let missing: BTreeSet<nostr_sdk::EventId> = held
        .missing(state, runtime)
        .into_iter()
        .map(|id| nostr_sdk::EventId::from_byte_array(id.0))
        .collect();
    if let Some(held) = &mut runtime.held_finish {
        held.lookup = FinishLookup::Running;
    }
    let (client, channel_keys, found_tx) = (client.clone(), channel_keys.clone(), found_tx.clone());
    let task = tokio::spawn(async move {
        let found = crate::channel_runner::lookup_inner_events(
            &client,
            &channel_keys,
            &missing,
            FINISH_LOOKUP_TIMEOUT,
        )
        .await;
        let _ = found_tx.send(FinishLookupResult { order, found }).await;
    });
    if let Some(held) = &mut runtime.held_finish {
        held.lookup_task = Some(task.abort_handle());
    }
}

/// The shares a held Finish's lookup found, tagged with that Finish's order.
struct FinishLookupResult {
    order: FinishOrder,
    found: Vec<Event>,
}

/// Records what a held Finish's relay lookup brought back, and starts the grace period when
/// shares are still missing.
fn finish_lookup_done(
    result: FinishLookupResult,
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    members: &[GroupMember],
    sink: &impl Sink<RecoveryLobbyEvent>,
) {
    // The lookup asked for shares, so anything else it brings back is ignored.
    for event in result.found {
        let is_share = event.kind == KIND_FROSTSNAP_RECOVERY_LOBBY
            && matches!(
                decode_bincode::<RecoveryLobbyMessage>(&event),
                Ok(RecoveryLobbyMessage::Share(_))
            );
        if is_share {
            process_event(&event, state, runtime, members, sink);
        }
    }
    // A newer Finish that took the held one's place runs a lookup of its own.
    if let Some(held) = &mut runtime.held_finish {
        if held.order == result.order {
            held.lookup = FinishLookup::Done;
            held.deadline = Some(tokio::time::Instant::now() + FINISH_SHARE_GRACE);
        }
    }
}

/// Reports a held Finish as failed once its grace period passed with shares still missing. The
/// lobby keeps the Finish, so a late share still finishes the lobby.
fn finish_grace_passed(
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    members: &[GroupMember],
    sink: &impl Sink<RecoveryLobbyEvent>,
) {
    let Some(held) = &mut runtime.held_finish else {
        return;
    };
    held.deadline = None;
    update_pending_finish(state, runtime, true);
    sink.send(snapshot(state, members));
    sink.send(RecoveryLobbyEvent::FinishVerificationFailed);
}

/// Puts a Share in the pool and returns whether the pool changed. Each author and device
/// keeps only its newest share, and the pool stays within `MAX_SHARES_PER_AUTHOR` per member
/// and `MAX_SHARES` in total. A refused share sets `too_many_shares`, so the lobby says why it
/// can't find the key.
fn add_share(
    state: &mut RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    inner_event: &Event,
    post: SharePost,
) -> bool {
    let author: PublicKey = inner_event.pubkey.into();
    let event_id: EventId = inner_event.id.into();
    let slot = (author, post.device_id);
    let order = (inner_event.created_at, inner_event.id);
    match runtime.share_order.get(&slot) {
        Some(existing) if order <= *existing => return false,
        Some(&(_, replaced)) => {
            let replaced = EventId::from(replaced);
            state
                .shares
                .retain(|observed| observed.event_id != replaced);
            if let Some(entry) = state.participants.get_mut(&author) {
                entry.posted_shares.retain(|id| *id != replaced);
            }
        }
        None => {
            let from_author = state.shares.iter().filter(|o| o.author == author).count();
            if from_author >= MAX_SHARES_PER_AUTHOR || state.shares.len() >= MAX_SHARES {
                tracing::warn!(%event_id, %author, "recovery share pool is full; ignoring Share");
                runtime.pool_refused = true;
                state.too_many_shares = true;
                return false;
            }
        }
    }
    runtime.share_order.insert(slot, order);
    state.shares.push(ObservedShare {
        event_id,
        author,
        post,
    });
    if let Some(entry) = state.participants.get_mut(&author) {
        entry.posted_shares.push(event_id);
    }
    true
}

/// Starts a fuzzy recovery search on a blocking thread when the pool changed and no search
/// is running. The result comes back on `recovered_tx`.
fn start_recovery_search(
    state: &RecoveryLobbyState,
    runtime: &mut RecoveryRuntime,
    fingerprint: Fingerprint,
    recovered_tx: &mpsc::Sender<SearchResult>,
) {
    if !runtime.recovery_dirty
        || runtime.recovery_in_flight
        || state.cancelled
        || state.finished.is_some()
    {
        return;
    }
    runtime.recovery_dirty = false;
    runtime.recovery_in_flight = true;
    let shares = state.shares.clone();
    let threshold_hint = state.metadata.threshold_hint;
    let recovered_tx = recovered_tx.clone();
    tokio::spawn(async move {
        let recovered = tokio::task::spawn_blocking(move || {
            find_recovery(&shares, threshold_hint, fingerprint, MAX_SEARCH_WORK)
        })
        .await
        .unwrap_or(Ok(None));
        let _ = recovered_tx.send(recovered).await;
    });
}

/// What one fuzzy recovery search found, or that it ran out of work.
type SearchResult = std::result::Result<Option<RecoveredKey>, SearchTooLarge>;

/// Recompute the fuzzy-recovery snapshot over the full bundle of
/// observed shares.
#[cfg(test)]
fn recompute_current_recovery(state: &mut RecoveryLobbyState, fingerprint: Fingerprint) {
    let searched = find_recovery(
        &state.shares,
        state.metadata.threshold_hint,
        fingerprint,
        MAX_SEARCH_WORK,
    );
    state.too_many_shares = searched.is_err();
    state.current_recovery = searched.unwrap_or(None);
}

/// Runs fuzzy recovery once over the whole pool, within `max_work`. It can take long,
/// so the lobby runs it on a blocking thread. A single search over every share keeps a junk
/// share that arrived first from fixing the threshold, which adding shares one at a time to a
/// `RecoveringAccessStructure` would do.
fn find_recovery(
    observed: &[ObservedShare],
    threshold_hint: Option<u16>,
    fingerprint: Fingerprint,
    max_work: usize,
) -> SearchResult {
    let images: Vec<_> = observed
        .iter()
        .map(|obs| obs.post.share_image.into())
        .collect();
    let Some(subset) = frost_backup::recovery::find_valid_subset_within(
        &images,
        fingerprint,
        threshold_hint.map(usize::from),
        max_work,
    )?
    else {
        return Ok(None);
    };
    let Some(shared_key) = subset.shared_key.non_zero() else {
        return Ok(None);
    };
    let winning_share_refs = observed
        .iter()
        .filter(|obs| shared_key.share_image(obs.post.share_image.index) == obs.post.share_image)
        .map(|obs| obs.event_id)
        .collect();
    Ok(Some(RecoveredKey {
        access_structure_ref: AccessStructureRef::from_root_shared_key(&shared_key),
        winning_share_refs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn identity(keys: &nostr_sdk::Keys, name: &str) -> crate::NostrIdentity {
        crate::NostrIdentity::Generated {
            nsec: crate::Nsec(nostr_sdk::ToBech32::to_bech32(keys.secret_key()).unwrap()),
            name: name.into(),
            created_at: 1_700_000_000,
        }
    }

    #[derive(Clone)]
    struct UnboundedSink(tokio::sync::mpsc::UnboundedSender<RecoveryLobbyEvent>);

    impl Sink<RecoveryLobbyEvent> for UnboundedSink {
        fn send(&self, event: RecoveryLobbyEvent) {
            let _ = self.0.send(event);
        }
    }

    #[tokio::test]
    async fn creation_from_a_non_leader_is_ignored() {
        use crate::channel_runner::send_outer_at;
        use nostr_relay_builder::MockRelay;

        let relay = MockRelay::run().await.unwrap();
        let connect = || async {
            let client = Client::builder().build();
            client.add_relay(relay.url().await).await.unwrap();
            client.connect().await;
            client
        };
        let leader = nostr_sdk::Keys::generate();
        let attacker = nostr_sdk::Keys::generate();
        let invite = LobbyInvite {
            secret: crate::ChannelSecret([0x4b; 16]),
            host: leader.public_key().into(),
        };
        let channel_keys = invite.channel_keys();
        let builder =
            RecoveryLobbyClient::new(invite.clone()).with_metadata(RecoveryChannelMetadata {
                key_name: "wallet".into(),
                purpose: KeyPurpose::Test,
                threshold_hint: Some(2),
            });
        let attacker_creation = builder
            .build_creation_event(&identity(&attacker, "attacker"))
            .await
            .unwrap();
        let leader_creation = builder
            .build_creation_event(&identity(&leader, "leader"))
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let joiner_client = connect().await;
        let mut notifications = joiner_client.notifications();
        let _handle = RecoveryLobbyClient::new(invite)
            .run(
                joiner_client,
                identity(&nostr_sdk::Keys::generate(), "joiner"),
                None,
                UnboundedSink(tx),
            )
            .await
            .unwrap();

        // The joiner handles the attacker's backdated creation event before the leader's.
        let poster = connect().await;
        let backdated = nostr_sdk::Timestamp::from_secs(nostr_sdk::Timestamp::now().as_secs() - 60);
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
        send_outer_at(
            &poster,
            &channel_keys,
            &leader_creation,
            nostr_sdk::Timestamp::now(),
        )
        .await;

        let seen_leader = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(RecoveryLobbyEvent::StateChanged(snapshot)) = rx.recv().await {
                    break snapshot.state.leader;
                }
            }
        })
        .await
        .expect("the joiner saw a creation event");
        assert_eq!(seen_leader, PublicKey::from(leader.public_key()));
    }

    fn pk(byte: u8) -> PublicKey {
        PublicKey([byte; 32])
    }
    fn eid(byte: u8) -> EventId {
        EventId([byte; 32])
    }
    fn did(byte: u8) -> DeviceId {
        use core::num::NonZeroU32;
        use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};
        let scalar = Scalar::<Secret, NonZero>::from(NonZeroU32::new(u32::from(byte) + 1).unwrap());
        DeviceId::new(g!(scalar * G).normalize())
    }

    fn base_state() -> RecoveryLobbyState {
        RecoveryLobbyState {
            metadata: RecoveryChannelMetadata {
                key_name: "t".into(),
                purpose: KeyPurpose::Test,
                threshold_hint: Some(2),
            },
            leader: pk(0),
            participants: HashMap::new(),
            shares: Vec::new(),
            current_recovery: None,
            finished: None,
            cancelled: false,
            too_many_shares: false,
            pending_finish: None,
        }
    }

    fn add_participant(state: &mut RecoveryLobbyState, who: PublicKey, posted: Vec<EventId>) {
        state.participants.insert(
            who,
            RecoveryParticipantInfo {
                pubkey: who,
                joined_at_secs: 0,
                posted_shares: posted,
                left: false,
            },
        );
    }

    fn dummy_share_image(idx: u16) -> frostsnap_core::schnorr_fun::frost::ShareImage {
        use core::num::NonZeroU32;
        use frostsnap_core::schnorr_fun::fun::{marker::Zero, Point};
        frostsnap_core::schnorr_fun::frost::ShareImage {
            index: frostsnap_core::schnorr_fun::frost::ShareIndex::from(
                NonZeroU32::new(u32::from(idx) + 1).unwrap(),
            ),
            image: Point::<_, _, Zero>::zero(),
        }
    }

    fn push_share(
        state: &mut RecoveryLobbyState,
        event_id: EventId,
        author: PublicKey,
        device_id: DeviceId,
        share_idx: u16,
    ) {
        state.shares.push(ObservedShare {
            event_id,
            author,
            post: SharePost {
                device_id,
                device_name: format!("d-{share_idx}"),
                device_kind: DeviceKind::Frostsnap,
                share_image: dummy_share_image(share_idx),
                needs_consolidation: true,
                third_party: None,
            },
        });
    }

    #[test]
    fn my_local_devices_empty_when_participant_absent() {
        let state = base_state();
        assert!(my_local_devices(&state, pk(1)).is_empty());
    }

    #[test]
    fn my_local_devices_empty_when_no_shares_posted() {
        let mut state = base_state();
        add_participant(&mut state, pk(1), vec![]);
        assert!(my_local_devices(&state, pk(1)).is_empty());
    }

    #[test]
    fn my_local_devices_returns_devices_of_own_posted_shares() {
        let mut state = base_state();
        let me = pk(1);
        let peer = pk(2);
        add_participant(&mut state, me, vec![eid(0xA1), eid(0xA2)]);
        add_participant(&mut state, peer, vec![eid(0xB1)]);
        push_share(&mut state, eid(0xA1), me, did(0x11), 1);
        push_share(&mut state, eid(0xA2), me, did(0x22), 2);
        push_share(&mut state, eid(0xB1), peer, did(0x33), 3);

        let expected: BTreeSet<_> = [did(0x11), did(0x22)].into_iter().collect();
        assert_eq!(my_local_devices(&state, me), expected);
        // Peer sees a different set.
        assert_eq!(
            my_local_devices(&state, peer),
            [did(0x33)].into_iter().collect(),
        );
    }

    /// The channel-creation assignment comes from WINNING shares
    /// only, grouped by author — a posted-but-losing share must not
    /// appear in the recovered wallet's metadata.
    #[test]
    fn channel_participants_groups_winning_shares_by_author() {
        let mut state = base_state();
        let alice = pk(1);
        let bob = pk(2);
        add_participant(&mut state, alice, vec![eid(0xA1), eid(0xA2)]);
        add_participant(&mut state, bob, vec![eid(0xB1), eid(0xB2)]);
        push_share(&mut state, eid(0xA1), alice, did(1), 1);
        push_share(&mut state, eid(0xA2), alice, did(2), 2);
        push_share(&mut state, eid(0xB1), bob, did(3), 3);
        // Bob also posted a share that did NOT make the winning subset.
        push_share(&mut state, eid(0xB2), bob, did(5), 5);

        // No finished recovery yet -> no assignment.
        assert!(state.channel_participants().is_empty());

        state.finished = Some(FinishedRecovery {
            access_structure_ref: AccessStructureRef {
                key_id: frostsnap_core::KeyId([0; 32]),
                access_structure_id: frostsnap_core::AccessStructureId([0; 32]),
            },
            share_refs: vec![eid(0xA1), eid(0xA2), eid(0xB1)],
        });

        let participants = state.channel_participants();
        // dummy_share_image(i) has index i + 1.
        assert_eq!(
            participants
                .iter()
                .map(|p| (p.pubkey, p.share_indices.clone()))
                .collect::<Vec<_>>(),
            vec![(alice, vec![2, 3]), (bob, vec![4])],
        );
    }

    /// Regression: "I don't know the threshold" must reach
    /// `find_valid_subset` as `None` (inference mode), not `Some(0)`
    /// (a pinned threshold of zero — no zero-share subset ever
    /// reconstructs, so recovery could never complete).
    #[test]
    fn recompute_finds_recovery_without_threshold_hint() {
        use core::num::NonZeroU32;
        use frostsnap_core::schnorr_fun::frost::ShareIndex;
        use frostsnap_core::schnorr_fun::fun::{g, marker::*, s, Scalar, G};

        // Real share images on f(x) = 5 + 3x (a threshold-2 poly);
        // a zero-bit fingerprint accepts the first reconstruction.
        let poly_share_image = |idx: u32| {
            let x = Scalar::<Public, Zero>::from(idx + 1);
            let a0 = Scalar::<Public, Zero>::from(5_u32);
            let a1 = Scalar::<Public, Zero>::from(3_u32);
            let v = s!(a0 + a1 * x);
            ShareImage {
                index: ShareIndex::from(NonZeroU32::new(idx + 1).unwrap()),
                image: g!(v * G).normalize(),
            }
        };
        let zero_fp = Fingerprint {
            bits_per_coeff: 0,
            max_bits_total: 0,
            tag: "test",
        };

        let mut state = base_state();
        state.metadata.threshold_hint = None;
        for i in 0..3_u32 {
            let author = pk(i as u8 + 1);
            let event_id = eid(0xA0 + i as u8);
            add_participant(&mut state, author, vec![event_id]);
            state.shares.push(ObservedShare {
                event_id,
                author,
                post: SharePost {
                    device_id: did(i as u8 + 1),
                    device_name: format!("d-{i}"),
                    device_kind: DeviceKind::Frostsnap,
                    share_image: poly_share_image(i),
                    needs_consolidation: true,
                    third_party: None,
                },
            });
        }

        recompute_current_recovery(&mut state, zero_fp);

        let recovered = state
            .current_recovery
            .as_ref()
            .expect("fuzzy recovery must infer the threshold when the hint is None");
        // All three shares lie on the recovered polynomial.
        let winning: BTreeSet<_> = recovered.winning_share_refs.iter().copied().collect();
        let expected: BTreeSet<_> = [eid(0xA0), eid(0xA1), eid(0xA2)].into_iter().collect();
        assert_eq!(winning, expected);
    }

    #[tokio::test]
    async fn share_pool_keeps_every_device_of_a_member_and_says_when_full() {
        let share_at = |keys: &nostr_sdk::Keys, device: u8, index: u32, ts: u64| {
            let msg = RecoveryLobbyMessage::Share(SharePost {
                device_id: did(device),
                device_name: format!("d-{device}"),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(index),
                needs_consolidation: false,
                third_party: None,
            });
            let encoded = bincode::encode_to_vec(&msg, BINCODE_CONFIG).unwrap();
            EventBuilder::new(KIND_FROSTSNAP_RECOVERY_LOBBY, BASE64.encode(encoded))
                .custom_created_at(nostr_sdk::Timestamp::from_secs(ts))
                .sign_with_keys(keys)
                .unwrap()
        };
        let mut state = base_state();
        let mut runtime = RecoveryRuntime::default();
        let mut feed = |state: &mut RecoveryLobbyState, event: &Event| {
            process_event(event, state, &mut runtime, &[], &())
        };
        let member = nostr_sdk::Keys::generate();
        let member_pk = PublicKey::from(member.public_key());
        let from_member = |state: &RecoveryLobbyState| {
            state
                .shares
                .iter()
                .filter(|o| o.author == member_pk)
                .count()
        };

        // One member with five devices keeps all five, as a 5-of-5 needs.
        for device in 0..5 {
            feed(
                &mut state,
                &share_at(&member, device, 100 + u32::from(device), 10),
            );
        }
        assert_eq!(from_member(&state), 5);

        // A newer share for a device replaces the older one, and an older one changes nothing.
        let newer = share_at(&member, 0, 200, 20);
        feed(&mut state, &newer);
        feed(&mut state, &share_at(&member, 0, 300, 15));
        assert_eq!(from_member(&state), 5);
        let device0: Vec<_> = state
            .shares
            .iter()
            .filter(|o| o.post.device_id == did(0))
            .map(|o| o.event_id)
            .collect();
        assert_eq!(device0, [EventId::from(newer.id)]);
        assert_eq!(state.participants[&member_pk].posted_shares.len(), 5);
        assert!(!state.too_many_shares);

        // A member keeps at most MAX_SHARES_PER_AUTHOR shares, and the lobby says so.
        for device in 5..40 {
            feed(
                &mut state,
                &share_at(&member, device, 100 + u32::from(device), 10),
            );
        }
        assert_eq!(from_member(&state), MAX_SHARES_PER_AUTHOR);
        assert!(state.too_many_shares);

        // The pool as a whole keeps at most MAX_SHARES shares.
        for member in 0..40u8 {
            let keys = nostr_sdk::Keys::generate();
            feed(
                &mut state,
                &share_at(&keys, 50 + member, 400 + u32::from(member), 10),
            );
        }
        assert_eq!(state.shares.len(), MAX_SHARES);
    }

    /// Share images of a `threshold`-of-`n` key, and the fingerprint it was ground for.
    fn real_shares(threshold: usize, n: usize, seed: u64) -> (Vec<ShareImage>, Fingerprint) {
        use rand_core::SeedableRng;
        let fingerprint = Fingerprint {
            bits_per_coeff: 10,
            max_bits_total: 20,
            tag: "test",
        };
        let mut rng = rand_chacha::ChaCha20Rng::seed_from_u64(seed);
        let secret = frostsnap_core::schnorr_fun::fun::Scalar::random(&mut rng);
        let (shares, _) =
            frost_backup::ShareBackup::generate_shares(secret, threshold, n, fingerprint, &mut rng);
        let images = shares
            .iter()
            .map(|share| share.share_image().non_zero().unwrap())
            .collect();
        (images, fingerprint)
    }

    fn observed(author: PublicKey, images: &[ShareImage]) -> Vec<ObservedShare> {
        images
            .iter()
            .enumerate()
            .map(|(i, image)| ObservedShare {
                event_id: eid(0x80 + i as u8),
                author,
                post: SharePost {
                    device_id: did(0x80 + i as u8),
                    device_name: format!("d-{i}"),
                    device_kind: DeviceKind::Frostsnap,
                    share_image: *image,
                    needs_consolidation: false,
                    third_party: None,
                },
            })
            .collect()
    }

    #[test]
    fn honest_shares_recover_at_any_threshold_in_one_step() {
        // One member's five devices of a 5-of-5, and twelve devices of a 12-of-12.
        for (threshold, n) in [(5, 5), (12, 12)] {
            let (images, fingerprint) = real_shares(threshold, n, threshold as u64);
            let pool = observed(pk(1), &images);
            let recovered = find_recovery(&pool, None, fingerprint, 1)
                .expect("one step finds a pool of honest shares")
                .expect("the shares recover the key");
            assert_eq!(recovered.winning_share_refs.len(), n);
        }
    }

    #[test]
    fn a_search_past_its_work_says_so() {
        let (images, fingerprint) = real_shares(2, 2, 9);
        // Junk at the honest indices, ahead of the honest shares.
        let mut pool: Vec<ShareImage> = (0..20)
            .map(|i| ShareImage {
                index: images[i % 2].index,
                ..poly_share_image(100 + i as u32)
            })
            .collect();
        pool.extend(images);
        let pool = observed(pk(2), &pool);
        assert_eq!(
            find_recovery(&pool, Some(2), fingerprint, 100).unwrap_err(),
            SearchTooLarge
        );
        assert!(find_recovery(&pool, Some(2), fingerprint, MAX_SEARCH_WORK)
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn left_is_the_same_in_every_delivery_order() {
        let joiner = nostr_sdk::Keys::generate();
        let joiner_pk = PublicKey::from(joiner.public_key());
        let at = |msg: RecoveryLobbyMessage, ts: u64| {
            let encoded =
                bincode::encode_to_vec(&msg, crate::channel_runner::BINCODE_CONFIG).unwrap();
            nostr_sdk::EventBuilder::new(
                KIND_FROSTSNAP_RECOVERY_LOBBY,
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, encoded),
            )
            .custom_created_at(nostr_sdk::Timestamp::from_secs(ts))
            .sign_with_keys(&joiner)
            .unwrap()
        };
        let presence = |ts| at(RecoveryLobbyMessage::Presence, ts);
        let leave = |ts| at(RecoveryLobbyMessage::Leave, ts);
        let cases = [
            // A Leave after the Presence means the member left.
            (vec![presence(10), leave(11)], true),
            // Coming back after the Leave clears it.
            (vec![presence(10), leave(11), presence(12)], false),
            // A Leave in the same second wins.
            (vec![presence(11), leave(11)], true),
        ];
        for (events, left) in cases {
            for order in [events.clone(), events.iter().rev().cloned().collect()] {
                let mut state = base_state();
                let mut runtime = RecoveryRuntime::default();
                for event in &order {
                    process_event(event, &mut state, &mut runtime, &[], &());
                }
                assert_eq!(state.participants[&joiner_pk].left, left, "{order:?}");
            }
        }
    }

    /// Ghost posted_shares (event_id present on the participant but
    /// no matching ObservedShare) get silently dropped. This is
    /// defensive against fold/state drift; must not panic.
    #[test]
    fn my_local_devices_drops_ghost_posted_share_refs() {
        let mut state = base_state();
        let me = pk(1);
        // Participant claims to have posted eid(0xA1), but no
        // matching ObservedShare in `shares`.
        add_participant(&mut state, me, vec![eid(0xA1)]);
        assert!(my_local_devices(&state, me).is_empty());
    }

    async fn recovery_event(keys: &nostr_sdk::Keys, msg: RecoveryLobbyMessage) -> Event {
        ChannelMessageDraft::app(KIND_FROSTSNAP_RECOVERY_LOBBY, &LobbyWire(&msg), vec![])
            .unwrap()
            .prepare(keys)
            .await
            .unwrap()
    }

    fn poly_share_image(idx: u32) -> ShareImage {
        use core::num::NonZeroU32;
        use frostsnap_core::schnorr_fun::frost::ShareIndex;
        use frostsnap_core::schnorr_fun::fun::{g, marker::*, s, Scalar, G};
        let x = Scalar::<Public, Zero>::from(idx);
        let a0 = Scalar::<Public, Zero>::from(5_u32);
        let a1 = Scalar::<Public, Zero>::from(3_u32);
        let v = s!(a0 + a1 * x);
        ShareImage {
            index: ShareIndex::from(NonZeroU32::new(idx).unwrap()),
            image: g!(v * G).normalize(),
        }
    }

    fn oversized_share_index() -> frostsnap_core::schnorr_fun::frost::ShareIndex {
        use frostsnap_core::schnorr_fun::fun::{marker::*, Scalar};
        let mut bytes = [0u8; 32];
        // 2^32 in big-endian: strictly greater than u32::MAX.
        bytes[27] = 1;
        let idx = Scalar::<Public, Zero>::from_bytes(bytes)
            .unwrap()
            .non_zero()
            .unwrap();
        assert!(u32::try_from(idx).is_err());
        idx
    }

    fn zero_fingerprint() -> Fingerprint {
        Fingerprint {
            bits_per_coeff: 0,
            max_bits_total: 0,
            tag: "test",
        }
    }

    #[tokio::test]
    async fn cancel_lobby_rejects_subsequent_finish_and_share() {
        let leader = nostr_sdk::Keys::generate();
        let joiner = nostr_sdk::Keys::generate();
        let leader_pk: PublicKey = leader.public_key().into();

        let mut state = base_state();
        state.leader = leader_pk;

        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let emitted = emitted.clone();
            ().inspect(move |ev: &RecoveryLobbyEvent| emitted.lock().unwrap().push(ev.clone()))
        };

        let share1 = recovery_event(
            &leader,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(1),
                device_name: "d-1".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(1),
                needs_consolidation: true,
                third_party: None,
            }),
        )
        .await;
        let share2 = recovery_event(
            &joiner,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(2),
                device_name: "d-2".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(2),
                needs_consolidation: true,
                third_party: None,
            }),
        )
        .await;
        let cancel = recovery_event(&leader, RecoveryLobbyMessage::CancelLobby).await;
        let finish = recovery_event(
            &leader,
            RecoveryLobbyMessage::Finish {
                share_refs: vec![share1.id.into(), share2.id.into()],
            },
        )
        .await;
        let late_share = recovery_event(
            &joiner,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(3),
                device_name: "d-3".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(3),
                needs_consolidation: true,
                third_party: None,
            }),
        )
        .await;

        let mut runtime = RecoveryRuntime::default();
        process_event(&share1, &mut state, &mut runtime, &[], &sink);
        process_event(&share2, &mut state, &mut runtime, &[], &sink);
        process_event(&cancel, &mut state, &mut runtime, &[], &sink);
        emitted.lock().unwrap().clear();

        process_event(&finish, &mut state, &mut runtime, &[], &sink);
        process_event(&late_share, &mut state, &mut runtime, &[], &sink);

        assert!(state.cancelled);
        assert!(
            state.finished.is_none(),
            "Finish after CancelLobby must be ignored"
        );
        assert_eq!(
            state.shares.len(),
            2,
            "Share after CancelLobby must be ignored"
        );
        assert!(
            emitted.lock().unwrap().is_empty(),
            "no events should be emitted after CancelLobby"
        );
    }

    #[tokio::test]
    async fn finished_lobby_rejects_subsequent_cancel_and_share() {
        let leader = nostr_sdk::Keys::generate();
        let joiner = nostr_sdk::Keys::generate();
        let leader_pk: PublicKey = leader.public_key().into();

        let mut state = base_state();
        state.leader = leader_pk;

        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let emitted = emitted.clone();
            ().inspect(move |ev: &RecoveryLobbyEvent| emitted.lock().unwrap().push(ev.clone()))
        };

        let share1 = recovery_event(
            &leader,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(1),
                device_name: "d-1".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(1),
                needs_consolidation: true,
                third_party: None,
            }),
        )
        .await;
        let share2 = recovery_event(
            &joiner,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(2),
                device_name: "d-2".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(2),
                needs_consolidation: true,
                third_party: None,
            }),
        )
        .await;
        let finish = recovery_event(
            &leader,
            RecoveryLobbyMessage::Finish {
                share_refs: vec![share1.id.into(), share2.id.into()],
            },
        )
        .await;
        let cancel = recovery_event(&leader, RecoveryLobbyMessage::CancelLobby).await;

        let fp = zero_fingerprint();
        let mut runtime = RecoveryRuntime::default();
        process_event(&share1, &mut state, &mut runtime, &[], &sink);
        process_event(&share2, &mut state, &mut runtime, &[], &sink);
        process_event(&finish, &mut state, &mut runtime, &[], &sink);
        verify_queued_now(&mut state, &mut runtime, &[], &sink, fp);
        assert!(state.finished.is_some());
        emitted.lock().unwrap().clear();

        process_event(&cancel, &mut state, &mut runtime, &[], &sink);
        assert!(!state.cancelled, "CancelLobby after Finish must be ignored");
        assert!(
            emitted.lock().unwrap().is_empty(),
            "no events should be emitted after Finish"
        );
    }

    #[tokio::test]
    async fn out_of_u32_range_share_index_is_dropped_and_never_panics() {
        use frostsnap_core::schnorr_fun::fun::{marker::Zero, Point};

        let attacker = nostr_sdk::Keys::generate();
        let big_index = oversized_share_index();
        let bad_post = SharePost {
            device_id: did(9),
            device_name: "evil".into(),
            device_kind: DeviceKind::Frostsnap,
            share_image: ShareImage {
                index: big_index,
                image: Point::<_, _, Zero>::zero(),
            },
            needs_consolidation: true,
            third_party: None,
        };

        // Wire path: process_event must drop Share posts whose index >= 2^32.
        let mut state = base_state();
        let bad_ev = recovery_event(&attacker, RecoveryLobbyMessage::Share(bad_post.clone())).await;
        process_event(
            &bad_ev,
            &mut state,
            &mut RecoveryRuntime::default(),
            &[],
            &(),
        );
        assert!(
            state.shares.is_empty(),
            "Share with index >= 2^32 must be rejected on arrival"
        );

        // Defense in depth: channel_participants must not panic even if state.shares
        // directly contains an oversized index.
        let alice = pk(1);
        let bob = pk(2);
        push_share(&mut state, eid(0x01), alice, did(1), 1);
        state.shares.push(ObservedShare {
            event_id: eid(0x02),
            author: bob,
            post: bad_post,
        });
        state.finished = Some(FinishedRecovery {
            access_structure_ref: AccessStructureRef {
                key_id: frostsnap_core::KeyId([0; 32]),
                access_structure_id: frostsnap_core::AccessStructureId([0; 32]),
            },
            share_refs: vec![eid(0x01), eid(0x02)],
        });

        let participants = state.channel_participants();
        assert_eq!(participants.len(), 1);
        assert_eq!(participants[0].pubkey, alice);
        assert_eq!(participants[0].share_indices, vec![2]);
    }

    #[tokio::test]
    async fn pre_gate_buffer_drains_oldest_first_and_skips_post_terminal_snapshot() {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine};

        let make_at = |keys: &nostr_sdk::Keys, msg: RecoveryLobbyMessage, ts: u64| {
            let encoded =
                bincode::encode_to_vec(&msg, crate::channel_runner::BINCODE_CONFIG).unwrap();
            nostr_sdk::EventBuilder::new(KIND_FROSTSNAP_RECOVERY_LOBBY, BASE64.encode(encoded))
                .custom_created_at(nostr_sdk::Timestamp::from_secs(ts))
                .build(keys.public_key())
                .sign_with_keys(keys)
                .unwrap()
        };

        let leader = nostr_sdk::Keys::generate();
        let joiner = nostr_sdk::Keys::generate();

        let share1 = make_at(
            &leader,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(1),
                device_name: "d-1".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(1),
                needs_consolidation: true,
                third_party: None,
            }),
            100,
        );
        let share2 = make_at(
            &joiner,
            RecoveryLobbyMessage::Share(SharePost {
                device_id: did(2),
                device_name: "d-2".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(2),
                needs_consolidation: true,
                third_party: None,
            }),
            101,
        );
        let finish = make_at(
            &leader,
            RecoveryLobbyMessage::Finish {
                share_refs: vec![share1.id.into(), share2.id.into()],
            },
            102,
        );

        // Buffer arrives newest-first (Finish before Share2 before Share1) prior to ChannelCreation.
        let mut buffer = vec![finish, share2, share1];
        let mut state = base_state();
        state.leader = leader.public_key().into();
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let emitted = emitted.clone();
            ().inspect(move |ev: &RecoveryLobbyEvent| emitted.lock().unwrap().push(ev.clone()))
        };

        let mut runtime = RecoveryRuntime::default();
        drain_pre_gate_buffer(&mut buffer, &mut state, &mut runtime, &[], &sink);
        verify_queued_now(&mut state, &mut runtime, &[], &sink, zero_fingerprint());

        assert!(
            state.finished.is_some(),
            "newest-first pre_gate_buffer must drain Shares before Finish"
        );
        let events = emitted.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, RecoveryLobbyEvent::FinishVerificationFailed)),
            "Finish must not fail verification when Shares arrived in the same pre-gate burst"
        );
        assert!(
            matches!(events.last(), Some(RecoveryLobbyEvent::Finished(..))),
            "Finished must be the terminal event with no trailing StateChanged snapshot"
        );
    }

    #[tokio::test]
    async fn pre_gate_buffer_orders_shares_before_same_second_finish() {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine};

        let make_at = |keys: &nostr_sdk::Keys, msg: RecoveryLobbyMessage, ts: u64| {
            let encoded =
                bincode::encode_to_vec(&msg, crate::channel_runner::BINCODE_CONFIG).unwrap();
            nostr_sdk::EventBuilder::new(KIND_FROSTSNAP_RECOVERY_LOBBY, BASE64.encode(encoded))
                .custom_created_at(nostr_sdk::Timestamp::from_secs(ts))
                .build(keys.public_key())
                .sign_with_keys(keys)
                .unwrap()
        };

        // Loop until we hit a case where `finish.id < share1.id` OR `finish.id < share2.id`
        // at the exact same timestamp, directly exercising the same-second tie-breaker.
        let (leader, share1, share2, finish) = loop {
            let leader = nostr_sdk::Keys::generate();
            let joiner = nostr_sdk::Keys::generate();
            let s1 = make_at(
                &leader,
                RecoveryLobbyMessage::Share(SharePost {
                    device_id: did(1),
                    device_name: "d-1".into(),
                    device_kind: DeviceKind::Frostsnap,
                    share_image: poly_share_image(1),
                    needs_consolidation: true,
                    third_party: None,
                }),
                500,
            );
            let s2 = make_at(
                &joiner,
                RecoveryLobbyMessage::Share(SharePost {
                    device_id: did(2),
                    device_name: "d-2".into(),
                    device_kind: DeviceKind::Frostsnap,
                    share_image: poly_share_image(2),
                    needs_consolidation: true,
                    third_party: None,
                }),
                500,
            );
            let fin = make_at(
                &leader,
                RecoveryLobbyMessage::Finish {
                    share_refs: vec![s1.id.into(), s2.id.into()],
                },
                500,
            );
            if fin.id < s1.id || fin.id < s2.id {
                break (leader, s1, s2, fin);
            }
        };

        let mut buffer = vec![finish, share2, share1];
        let mut state = base_state();
        state.leader = leader.public_key().into();
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let emitted = emitted.clone();
            ().inspect(move |ev: &RecoveryLobbyEvent| emitted.lock().unwrap().push(ev.clone()))
        };

        let mut runtime = RecoveryRuntime::default();
        drain_pre_gate_buffer(&mut buffer, &mut state, &mut runtime, &[], &sink);
        verify_queued_now(&mut state, &mut runtime, &[], &sink, zero_fingerprint());

        assert!(
            state.finished.is_some(),
            "same-second Share events must be replayed before Finish even when Finish.id < Share.id"
        );
        assert!(
            !emitted
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, RecoveryLobbyEvent::FinishVerificationFailed)),
            "same-second Finish must not fail verification"
        );
    }

    /// A pool of honest shares as large as the pool gets recovers at any threshold, with the
    /// hint or without it.
    #[test]
    fn honest_full_pools_recover_at_every_threshold() {
        for threshold in [2, 3, 32, MAX_SHARES] {
            let (images, fingerprint) = real_shares(threshold, MAX_SHARES, threshold as u64);
            let pool = observed(pk(3), &images);
            for hint in [None, Some(threshold as u16)] {
                let recovered = find_recovery(&pool, hint, fingerprint, MAX_SEARCH_WORK)
                    .expect("an honest pool fits the work")
                    .expect("the shares recover the key");
                assert_eq!(recovered.winning_share_refs.len(), MAX_SHARES);
            }
        }
    }

    /// A lobby fold that records what it emits.
    struct Fold {
        state: RecoveryLobbyState,
        runtime: RecoveryRuntime,
        emitted: Arc<std::sync::Mutex<Vec<RecoveryLobbyEvent>>>,
    }

    impl Fold {
        fn new(leader: &nostr_sdk::Keys) -> Self {
            let mut state = base_state();
            state.leader = leader.public_key().into();
            Self {
                state,
                runtime: RecoveryRuntime::default(),
                emitted: Arc::default(),
            }
        }

        fn sink(&self) -> impl Sink<RecoveryLobbyEvent> {
            let emitted = self.emitted.clone();
            ().inspect(move |ev: &RecoveryLobbyEvent| emitted.lock().unwrap().push(ev.clone()))
        }

        fn feed(&mut self, event: &Event) {
            self.deliver(event);
            self.verify();
        }

        /// Processes an event and leaves a Finish it queues unverified, like the event loop
        /// before the verification comes back.
        fn deliver(&mut self, event: &Event) {
            let sink = self.sink();
            process_event(event, &mut self.state, &mut self.runtime, &[], &sink);
        }

        fn verify(&mut self) {
            let sink = self.sink();
            verify_queued_now(
                &mut self.state,
                &mut self.runtime,
                &[],
                &sink,
                zero_fingerprint(),
            );
        }

        fn failures(&self) -> usize {
            self.emitted
                .lock()
                .unwrap()
                .iter()
                .filter(|ev| matches!(ev, RecoveryLobbyEvent::FinishVerificationFailed))
                .count()
        }

        fn lookup_found(&mut self, found: Vec<Event>) {
            let sink = self.sink();
            let order = self.runtime.held_finish.as_ref().unwrap().order;
            finish_lookup_done(
                FinishLookupResult { order, found },
                &mut self.state,
                &mut self.runtime,
                &[],
                &sink,
            );
            self.verify();
        }

        fn grace_passed(&mut self) {
            let sink = self.sink();
            finish_grace_passed(&mut self.state, &mut self.runtime, &[], &sink);
        }
    }

    async fn share_on_line(keys: &nostr_sdk::Keys, device: u8, index: u32, at: u64) -> Event {
        let msg = RecoveryLobbyMessage::Share(SharePost {
            device_id: did(device),
            device_name: format!("d-{device}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: poly_share_image(index),
            needs_consolidation: false,
            third_party: None,
        });
        lobby_message_at(keys, &msg, at).await
    }

    async fn finish_at(keys: &nostr_sdk::Keys, shares: &[&Event], at: u64) -> Event {
        let msg = RecoveryLobbyMessage::Finish {
            share_refs: shares.iter().map(|share| share.id.into()).collect(),
        };
        lobby_message_at(keys, &msg, at).await
    }

    async fn lobby_message_at(
        keys: &nostr_sdk::Keys,
        msg: &RecoveryLobbyMessage,
        at: u64,
    ) -> Event {
        ChannelMessageDraft::app(KIND_FROSTSNAP_RECOVERY_LOBBY, msg, vec![])
            .unwrap()
            .created_at(nostr_sdk::Timestamp::from_secs(at))
            .prepare(keys)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn finish_before_its_shares_resolves_when_shares_arrive() {
        let (leader, joiner) = (nostr_sdk::Keys::generate(), nostr_sdk::Keys::generate());
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&joiner, 2, 2, 100).await;
        let finish = finish_at(&leader, &[&s1, &s2], 101).await;
        let mut fold = Fold::new(&leader);

        // What the lobby tells its listeners, not only its state, counts down.
        let reported = |fold: &Fold| {
            fold.emitted
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|event| match event {
                    RecoveryLobbyEvent::StateChanged(snapshot) => {
                        Some(snapshot.state.pending_finish.as_ref().map(|p| p.missing))
                    }
                    _ => None,
                })
                .flatten()
        };
        fold.feed(&finish);
        assert_eq!(reported(&fold), Some(2));
        fold.feed(&s1);
        assert_eq!(reported(&fold), Some(1));
        fold.feed(&s2);
        assert!(fold.state.finished.is_some());
        assert!(fold
            .emitted
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, RecoveryLobbyEvent::Finished(..))));
        assert_eq!(fold.state.pending_finish, None);
        assert_eq!(fold.failures(), 0);
    }

    #[tokio::test]
    async fn unknown_share_fails_once_after_lookup_and_grace() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let never = share_on_line(&leader, 2, 2, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&s1);
        fold.feed(&finish_at(&leader, &[&s1, &never], 101).await);
        assert_eq!(fold.failures(), 0, "a held Finish waits");

        let before = tokio::time::Instant::now();
        fold.lookup_found(Vec::new());
        let deadline = fold.runtime.held_finish.as_ref().unwrap().deadline.unwrap();
        assert!(deadline >= before + FINISH_SHARE_GRACE);
        assert_eq!(fold.failures(), 0, "the grace period comes first");

        fold.grace_passed();
        assert_eq!(fold.failures(), 1);
        assert_eq!(
            fold.state.pending_finish,
            Some(PendingFinish {
                missing: 1,
                total: 2,
                gave_up: true,
            })
        );
        assert!(fold
            .runtime
            .held_finish
            .as_ref()
            .unwrap()
            .deadline
            .is_none());
    }

    #[tokio::test]
    async fn late_share_after_giving_up_still_finishes() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let late = share_on_line(&leader, 2, 2, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&s1);
        fold.feed(&finish_at(&leader, &[&s1, &late], 101).await);
        fold.lookup_found(Vec::new());
        fold.grace_passed();
        assert_eq!(fold.failures(), 1);

        fold.feed(&late);
        assert!(fold.state.finished.is_some());
        assert_eq!(fold.state.pending_finish, None);
        assert_eq!(fold.failures(), 1);
    }

    #[tokio::test]
    async fn a_lookup_that_finds_the_shares_finishes_the_lobby() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let missed = share_on_line(&leader, 2, 2, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&s1);
        fold.feed(&finish_at(&leader, &[&s1, &missed], 101).await);
        fold.lookup_found(vec![missed]);
        assert!(fold.state.finished.is_some());
        assert_eq!(fold.failures(), 0);
    }

    #[tokio::test]
    async fn finish_naming_a_share_replaced_in_the_pool_resolves() {
        let (leader, alice) = (nostr_sdk::Keys::generate(), nostr_sdk::Keys::generate());
        let s1 = share_on_line(&alice, 1, 1, 100).await;
        let s1b = share_on_line(&alice, 1, 1, 105).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let finish = finish_at(&leader, &[&s1, &s2], 101).await;

        // Both shares arrive before the Finish in each order, and a repost of s1 replaces it
        // in the pool before or after the Finish.
        for order in [[&s1, &s2, &finish, &s1b], [&s1, &s2, &s1b, &finish]] {
            let mut fold = Fold::new(&leader);
            add_participant(&mut fold.state, alice.public_key().into(), Vec::new());
            for event in order {
                fold.feed(event);
            }
            assert!(fold.state.finished.is_some(), "every member finishes");
            assert_eq!(fold.failures(), 0);
            let alice_pk: PublicKey = alice.public_key().into();
            assert!(fold
                .state
                .channel_participants()
                .iter()
                .any(|p| p.pubkey == alice_pk));
        }
    }

    #[tokio::test]
    async fn malformed_refs_fail_at_once() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let too_many: Vec<Event> = {
            let mut shares = Vec::new();
            for i in 0..=MAX_FINISH_REFS as u32 {
                shares.push(share_on_line(&leader, 3, 3 + i, 100).await);
            }
            shares
        };
        let too_many: Vec<&Event> = too_many.iter().collect();
        for refs in [
            vec![],
            vec![&s1, &s1],
            too_many,
            // The base state's threshold hint is 2.
            vec![&s2],
        ] {
            let mut fold = Fold::new(&leader);
            fold.feed(&finish_at(&leader, &refs, 101).await);
            assert_eq!(fold.failures(), 1);
            // The failure comes with the state it leaves.
            let emitted = fold.emitted.lock().unwrap();
            assert!(matches!(
                emitted[..],
                [
                    ..,
                    RecoveryLobbyEvent::StateChanged(_),
                    RecoveryLobbyEvent::FinishVerificationFailed
                ]
            ));
            drop(emitted);
            assert!(fold.runtime.held_finish.is_none());
            assert_eq!(fold.state.pending_finish, None);
        }
    }

    #[tokio::test]
    async fn newer_finish_replaces_a_held_one_and_older_is_ignored() {
        let leader = nostr_sdk::Keys::generate();
        let shares = [
            share_on_line(&leader, 1, 1, 100).await,
            share_on_line(&leader, 2, 2, 100).await,
            share_on_line(&leader, 3, 3, 100).await,
        ];
        let older = finish_at(&leader, &[&shares[0], &shares[1]], 101).await;
        let newer = finish_at(&leader, &[&shares[0], &shares[2]], 102).await;
        for order in [[&older, &newer], [&newer, &older]] {
            let mut fold = Fold::new(&leader);
            for finish in order {
                fold.feed(finish);
            }
            let held = fold.runtime.held_finish.as_ref().unwrap();
            assert_eq!(held.order.1, newer.id);
            // The older Finish's last share no longer finishes the lobby.
            fold.feed(&shares[1]);
            assert!(fold.state.finished.is_none());
            fold.feed(&shares[0]);
            fold.feed(&shares[2]);
            assert_eq!(
                fold.state.finished.as_ref().unwrap().share_refs,
                vec![shares[0].id.into(), shares[2].id.into()]
            );
        }
    }

    #[tokio::test]
    async fn an_older_finish_with_every_share_loses_to_a_newer_one() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let s3 = share_on_line(&leader, 3, 3, 100).await;
        let older = finish_at(&leader, &[&s1, &s2], 101).await;
        let older_malformed = finish_at(&leader, &[&s1, &s1], 101).await;
        let newer = finish_at(&leader, &[&s1, &s3], 102).await;
        // The newer Finish waits for its last share, or for verification once it has them all.
        for s3_first in [false, true] {
            let mut fold = Fold::new(&leader);
            fold.feed(&s1);
            fold.feed(&s2);
            if s3_first {
                fold.feed(&s3);
            }
            fold.deliver(&newer);
            // Every share the older Finish names is here, and it still loses to the newer one.
            // An older malformed Finish reports no failure either.
            fold.deliver(&older);
            fold.deliver(&older_malformed);
            fold.verify();
            if !s3_first {
                assert!(fold.state.finished.is_none());
                assert_eq!(fold.runtime.held_finish.as_ref().unwrap().order.1, newer.id);
                fold.feed(&s3);
            }
            assert_eq!(
                fold.state.finished.as_ref().unwrap().share_refs,
                vec![s1.id.into(), s3.id.into()]
            );
            assert_eq!(fold.failures(), 0);
        }
    }

    #[tokio::test]
    async fn a_newer_finish_with_every_share_drops_the_held_older_one() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let s3 = share_on_line(&leader, 3, 3, 100).await;
        let older = finish_at(&leader, &[&s1, &s2], 101).await;
        let newer = finish_at(&leader, &[&s1, &s3], 102).await;
        let mut fold = Fold::new(&leader);
        fold.deliver(&s1);
        fold.deliver(&older);
        let lookup = tokio::spawn(std::future::pending::<()>());
        fold.runtime.held_finish.as_mut().unwrap().lookup_task = Some(lookup.abort_handle());
        fold.deliver(&s3);
        fold.deliver(&newer);
        assert!(fold.runtime.held_finish.is_none());
        assert_eq!(fold.state.pending_finish, None);
        // Listeners see the older Finish stop waiting too.
        assert!(matches!(
            fold.emitted.lock().unwrap().last(),
            Some(RecoveryLobbyEvent::StateChanged(snapshot))
                if snapshot.state.pending_finish.is_none()
        ));
        let ended = tokio::time::timeout(Duration::from_secs(1), lookup).await;
        assert!(ended
            .expect("the older lookup stopped")
            .unwrap_err()
            .is_cancelled());
        // The older Finish's last share arrives while the newer one waits for verification.
        fold.deliver(&s2);
        fold.verify();
        assert_eq!(
            fold.state.finished.as_ref().unwrap().share_refs,
            vec![s1.id.into(), s3.id.into()]
        );
        assert_eq!(fold.failures(), 0);
    }

    #[tokio::test]
    async fn a_verification_a_newer_finish_overtook_never_finishes_the_lobby() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let s3 = share_on_line(&leader, 3, 3, 100).await;
        let older = finish_at(&leader, &[&s1, &s2], 101).await;
        let newer = finish_at(&leader, &[&s1, &s3], 102).await;
        // The newer Finish goes to the queue when its last share came first, and waits for
        // that share otherwise. The older Finish's result neither finishes the lobby nor reports
        // a failure.
        for (s3_first, older_verifies) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut fold = Fold::new(&leader);
            fold.feed(&s1);
            fold.feed(&s2);
            if s3_first {
                fold.feed(&s3);
            }
            fold.deliver(&older);
            // The event loop starts verifying the older Finish, and the newer one arrives.
            let in_flight = fold.runtime.queued_verification.take().unwrap();
            fold.runtime.verifying = true;
            fold.deliver(&newer);
            let mut verified =
                in_flight.verify(fold.state.metadata.threshold_hint, zero_fingerprint());
            if !older_verifies {
                verified.ras = None;
            }
            let sink = fold.sink();
            apply_verification(verified, &mut fold.state, &mut fold.runtime, &[], &sink);
            assert!(fold.state.finished.is_none());
            assert!(!fold.runtime.verifying);
            if !s3_first {
                fold.deliver(&s3);
            }
            fold.verify();
            assert_eq!(
                fold.state.finished.as_ref().unwrap().share_refs,
                vec![s1.id.into(), s3.id.into()]
            );
            assert_eq!(fold.failures(), 0);
        }
    }

    #[tokio::test]
    async fn a_newer_finish_takes_the_queued_older_ones_place() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let s3 = share_on_line(&leader, 3, 3, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&s1);
        fold.feed(&s2);
        // The older Finish is still in the queue when the newer one arrives.
        fold.deliver(&finish_at(&leader, &[&s1, &s2], 101).await);
        fold.deliver(&finish_at(&leader, &[&s1, &s3], 102).await);
        assert!(fold.runtime.queued_verification.is_none());
        fold.verify();
        assert!(fold.state.finished.is_none());
        fold.feed(&s3);
        assert_eq!(
            fold.state.finished.as_ref().unwrap().share_refs,
            vec![s1.id.into(), s3.id.into()]
        );
    }

    #[tokio::test]
    async fn a_newer_finish_keeps_a_share_kept_past_the_memory_cap() {
        let (leader, spammer) = (nostr_sdk::Keys::generate(), nostr_sdk::Keys::generate());
        let mut spam = Vec::new();
        for i in 0..MAX_SHARE_EVENTS as u64 {
            spam.push(share_on_line(&spammer, 9, 9, 100 + i).await);
        }
        let kept = share_on_line(&leader, 1, 1, 1_000).await;
        let repost = share_on_line(&leader, 1, 1, 1_001).await;
        let other = share_on_line(&leader, 2, 2, 1_000).await;
        let late = share_on_line(&leader, 3, 3, 1_000).await;
        let older = finish_at(&leader, &[&kept, &other], 2_000).await;
        let newer = finish_at(&leader, &[&kept, &late], 2_001).await;
        // Past the memory cap, the repost takes the kept share's place in the pool, so only the
        // Finishes keep it. The older Finish is held, or being verified, when the newer one
        // arrives, and it took the kept share as it arrived or from the pool.
        let sequences: [(&[&Event], bool); 4] = [
            (&[&older, &kept, &repost], false),
            (&[&kept, &older, &repost], false),
            (&[&older, &kept, &repost, &other], true),
            // The older Finish has every share and goes straight to the queue.
            (&[&kept, &other, &older, &repost], true),
        ];
        for (sequence, older_in_flight) in sequences {
            let mut fold = Fold::new(&leader);
            for share in &spam {
                fold.feed(share);
            }
            for event in sequence {
                fold.deliver(event);
            }
            let in_flight = older_in_flight.then(|| {
                fold.runtime.verifying = true;
                fold.runtime.queued_verification.take().unwrap()
            });
            fold.deliver(&newer);
            assert_eq!(fold.state.pending_finish.as_ref().unwrap().missing, 1);
            if let Some(in_flight) = in_flight {
                let verified =
                    in_flight.verify(fold.state.metadata.threshold_hint, zero_fingerprint());
                let sink = fold.sink();
                apply_verification(verified, &mut fold.state, &mut fold.runtime, &[], &sink);
            }
            fold.feed(&late);
            assert_eq!(
                fold.state.finished.as_ref().unwrap().share_refs,
                vec![kept.id.into(), late.id.into()]
            );
        }
    }

    #[tokio::test]
    async fn a_held_finish_keeps_a_pooled_share_a_repost_replaces() {
        let (leader, spammer) = (nostr_sdk::Keys::generate(), nostr_sdk::Keys::generate());
        let mut fold = Fold::new(&leader);
        for i in 0..MAX_SHARE_EVENTS as u64 {
            fold.feed(&share_on_line(&spammer, 9, 9, 100 + i).await);
        }
        let pooled = share_on_line(&leader, 1, 1, 1_000).await;
        let repost = share_on_line(&leader, 1, 1, 1_001).await;
        let late = share_on_line(&leader, 2, 2, 1_000).await;
        // Past the memory cap, only the pool holds the share when the Finish arrives, so the
        // Finish's lookup never asks for it.
        fold.feed(&pooled);
        fold.feed(&finish_at(&leader, &[&pooled, &late], 2_000).await);
        fold.feed(&repost);
        assert_eq!(fold.state.pending_finish.as_ref().unwrap().missing, 1);
        fold.feed(&late);
        assert_eq!(
            fold.state.finished.as_ref().unwrap().share_refs,
            vec![pooled.id.into(), late.id.into()]
        );
    }

    #[tokio::test]
    async fn a_repeat_of_the_newest_finish_changes_nothing() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let finish = finish_at(&leader, &[&s1, &s2], 101).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&finish);
        let lookup = tokio::spawn(std::future::pending::<()>());
        fold.runtime.held_finish.as_mut().unwrap().lookup_task = Some(lookup.abort_handle());
        fold.feed(&finish);
        // The held Finish and its lookup stay as they were.
        assert!(fold
            .runtime
            .held_finish
            .as_ref()
            .unwrap()
            .lookup_task
            .is_some());
        lookup.abort();
    }

    #[tokio::test]
    async fn a_newer_malformed_finish_leaves_the_held_one_in_place() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&finish_at(&leader, &[&s1, &s2], 101).await);
        fold.feed(&finish_at(&leader, &[&s1, &s1], 102).await);
        assert_eq!(fold.failures(), 1);
        fold.feed(&s1);
        fold.feed(&s2);
        assert_eq!(
            fold.state.finished.as_ref().unwrap().share_refs,
            vec![s1.id.into(), s2.id.into()]
        );
    }

    #[tokio::test]
    async fn leader_cancel_drops_a_held_finish_without_a_failure() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let s2 = share_on_line(&leader, 2, 2, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&finish_at(&leader, &[&s1, &s2], 101).await);
        fold.feed(&lobby_message_at(&leader, &RecoveryLobbyMessage::CancelLobby, 102).await);
        assert!(fold.state.cancelled);
        assert!(fold.runtime.held_finish.is_none());
        assert_eq!(fold.state.pending_finish, None);
        fold.feed(&s1);
        fold.feed(&s2);
        assert!(fold.state.finished.is_none());
        assert_eq!(fold.failures(), 0);
    }

    #[tokio::test]
    async fn held_finish_fetches_a_share_the_subscription_missed() {
        use nostr_relay_builder::MockRelay;
        let relay = MockRelay::run().await.unwrap();
        let connect = || async {
            let client = Client::builder().build();
            client.add_relay(relay.url().await).await.unwrap();
            client.connect().await;
            client
        };
        let (leader, joiner, bob) = (
            nostr_sdk::Keys::generate(),
            nostr_sdk::Keys::generate(),
            nostr_sdk::Keys::generate(),
        );
        let invite = LobbyInvite {
            secret: crate::ChannelSecret([0x4c; 16]),
            host: leader.public_key().into(),
        };
        let lobby = || {
            RecoveryLobbyClient::new(invite.clone())
                .with_fingerprint(zero_fingerprint())
                .with_metadata(RecoveryChannelMetadata {
                    key_name: "wallet".into(),
                    purpose: KeyPurpose::Test,
                    threshold_hint: Some(2),
                })
        };
        let creation = lobby()
            .build_creation_event(&identity(&leader, "leader"))
            .await
            .unwrap();
        let (leader_tx, _leader_rx) = tokio::sync::mpsc::unbounded_channel();
        let leader_handle = lobby()
            .run(
                connect().await,
                identity(&leader, "leader"),
                Some(creation),
                UnboundedSink(leader_tx),
            )
            .await
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let joiner_client = connect().await;
        let _joiner_handle = lobby()
            .run(
                joiner_client.clone(),
                identity(&joiner, "joiner"),
                None,
                UnboundedSink(tx),
            )
            .await
            .unwrap();
        // Let the joiner finish its start-up replay, so only the lookup can find Bob's share.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        let s1 = leader_handle
            .post_share(SharePost {
                device_id: did(1),
                device_name: "d-1".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image: poly_share_image(1),
                needs_consolidation: false,
                third_party: None,
            })
            .await
            .unwrap()
            .inner_event_id;
        // Bob's share reaches the relay, but the joiner's database already counts it seen,
        // so its live subscription never delivers it.
        let s2 = share_on_line(&bob, 2, 2, nostr_sdk::Timestamp::now().as_secs()).await;
        let channel_keys = invite.channel_keys();
        let outer = EventBuilder::new(
            Kind::Custom(4),
            crate::channel_runner::encrypt_inner_event(&s2, &channel_keys).unwrap(),
        )
        .tag(nostr_sdk::Tag::custom(
            nostr_sdk::TagKind::SingleLetter(nostr_sdk::SingleLetterTag::lowercase(
                nostr_sdk::Alphabet::H,
            )),
            [channel_keys.channel_id_hex()],
        ))
        .sign_with_keys(&nostr_sdk::Keys::generate())
        .unwrap();
        joiner_client.database().save_event(&outer).await.unwrap();
        connect().await.send_event(&outer).await.unwrap();

        leader_handle.finish(vec![s1, s2.id.into()]).await.unwrap();
        let finished = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(RecoveryLobbyEvent::Finished(..)) = rx.recv().await {
                    break;
                }
            }
        })
        .await;
        assert!(
            finished.is_ok(),
            "the joiner finds Bob's share and finishes"
        );
    }

    #[tokio::test]
    async fn a_pooled_share_counts_for_a_finish_past_the_memory_cap() {
        let (leader, spammer, alice) = (
            nostr_sdk::Keys::generate(),
            nostr_sdk::Keys::generate(),
            nostr_sdk::Keys::generate(),
        );
        let mut fold = Fold::new(&leader);
        // Reposts of one device fill the lobby's memory of share events, while the pool keeps
        // one share for that device.
        for i in 0..MAX_SHARE_EVENTS as u64 {
            fold.feed(&share_on_line(&spammer, 9, 9, 100 + i).await);
        }
        assert_eq!(fold.runtime.share_events.len(), MAX_SHARE_EVENTS);
        let s1 = share_on_line(&leader, 1, 1, 1_000).await;
        let s2 = share_on_line(&alice, 2, 2, 1_000).await;
        fold.feed(&s1);
        fold.feed(&s2);
        assert_eq!(fold.runtime.share_events.len(), MAX_SHARE_EVENTS);
        fold.feed(&finish_at(&leader, &[&s1, &s2], 1_001).await);
        assert!(fold.state.finished.is_some());
        assert_eq!(fold.failures(), 0);
    }

    #[tokio::test]
    async fn successive_held_finishes_keep_the_share_memory_bounded() {
        let (leader, spammer) = (nostr_sdk::Keys::generate(), nostr_sdk::Keys::generate());
        let mut fold = Fold::new(&leader);
        for i in 0..MAX_SHARE_EVENTS as u64 {
            fold.feed(&share_on_line(&spammer, 9, 9, 100 + i).await);
        }
        // Each Finish names one share that arrives and one that never does, and a newer
        // Finish replaces it.
        for round in 0..3u32 {
            let arrives = share_on_line(&leader, 1, 1, 1_000 + u64::from(round)).await;
            let never = share_on_line(&leader, 2, 2, 1_000 + u64::from(round)).await;
            fold.feed(&finish_at(&leader, &[&arrives, &never], 2_000 + u64::from(round)).await);
            fold.feed(&arrives);
        }
        assert_eq!(fold.runtime.share_events.len(), MAX_SHARE_EVENTS);
        assert_eq!(fold.runtime.finish_shares.len(), 1);
    }

    #[tokio::test]
    async fn a_newer_finish_stops_the_older_ones_lookup() {
        let leader = nostr_sdk::Keys::generate();
        let missing = share_on_line(&leader, 1, 1, 100).await;
        let other = share_on_line(&leader, 2, 2, 100).await;
        let mut fold = Fold::new(&leader);
        fold.feed(&finish_at(&leader, &[&missing, &other], 101).await);
        let lookup = tokio::spawn(std::future::pending::<()>());
        fold.runtime.held_finish.as_mut().unwrap().lookup_task = Some(lookup.abort_handle());
        fold.feed(&finish_at(&leader, &[&missing, &other], 102).await);
        let ended = tokio::time::timeout(Duration::from_secs(1), lookup).await;
        assert!(ended
            .expect("the old lookup stopped")
            .unwrap_err()
            .is_cancelled());
    }

    #[tokio::test]
    async fn the_leaders_events_survive_a_full_buffer_before_the_creation_event() {
        let (leader, flooder) = (nostr_sdk::Keys::generate(), nostr_sdk::Keys::generate());
        let leader_pk: PublicKey = leader.public_key().into();
        let mut buffer = Vec::new();
        for i in 0..MAX_PRE_GATE_EVENTS as u64 {
            let presence = lobby_message_at(&flooder, &RecoveryLobbyMessage::Presence, i).await;
            buffer_before_creation(&mut buffer, presence, leader_pk);
        }
        let cancel = lobby_message_at(&leader, &RecoveryLobbyMessage::CancelLobby, 1_000).await;
        buffer_before_creation(&mut buffer, cancel.clone(), leader_pk);
        assert_eq!(buffer.len(), MAX_PRE_GATE_EVENTS);
        assert!(buffer.iter().any(|event| event.id == cancel.id));
    }

    #[tokio::test]
    async fn leader_messages_from_before_this_lobby_are_ignored() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 300).await;
        let s2 = share_on_line(&leader, 2, 2, 300).await;
        let mut fold = Fold::new(&leader);
        // The leader created this lobby at 200, and someone copied in the leader's Finish and
        // CancelLobby from an earlier lobby.
        fold.runtime.created_at = Some(nostr_sdk::Timestamp::from_secs(200));
        fold.feed(&s1);
        fold.feed(&s2);
        fold.feed(&finish_at(&leader, &[&s1, &s2], 150).await);
        fold.feed(&lobby_message_at(&leader, &RecoveryLobbyMessage::CancelLobby, 151).await);
        assert!(fold.state.finished.is_none());
        assert!(!fold.state.cancelled);
        fold.feed(&finish_at(&leader, &[&s1, &s2], 301).await);
        assert!(fold.state.finished.is_some());
    }

    #[tokio::test]
    async fn a_finish_lookup_handles_only_shares() {
        let leader = nostr_sdk::Keys::generate();
        let s1 = share_on_line(&leader, 1, 1, 100).await;
        let cancel = lobby_message_at(&leader, &RecoveryLobbyMessage::CancelLobby, 100).await;
        let mut fold = Fold::new(&leader);
        // A Finish that names a CancelLobby as a share.
        fold.feed(&finish_at(&leader, &[&s1, &cancel], 101).await);
        fold.lookup_found(vec![cancel]);
        assert!(!fold.state.cancelled);
    }

    #[test]
    fn a_share_index_two_members_posted_stays_out_of_the_channel() {
        let mut state = base_state();
        let (alice, bob) = (pk(1), pk(2));
        add_participant(&mut state, alice, vec![eid(0xA1), eid(0xA2)]);
        add_participant(&mut state, bob, vec![eid(0xB1)]);
        push_share(&mut state, eid(0xA1), alice, did(1), 1);
        push_share(&mut state, eid(0xA2), alice, did(2), 2);
        // Bob posted Alice's second share under a device of his own.
        push_share(&mut state, eid(0xB1), bob, did(3), 2);
        state.finished = Some(FinishedRecovery {
            access_structure_ref: AccessStructureRef {
                key_id: frostsnap_core::KeyId([0; 32]),
                access_structure_id: frostsnap_core::AccessStructureId([0; 32]),
            },
            share_refs: vec![eid(0xA1), eid(0xA2), eid(0xB1)],
        });
        let participants = state.channel_participants();
        assert_eq!(
            participants
                .iter()
                .map(|p| (p.pubkey, p.share_indices.clone()))
                .collect::<Vec<_>>(),
            vec![(alice, vec![2])],
        );
    }

    fn pi() -> ThirdPartySigner {
        ThirdPartySigner {
            manufacturer: "OpenFROST".into(),
            model: "Pi Zero".into(),
        }
    }

    fn post_from_a_pi() -> SharePost {
        SharePost {
            device_id: did(1),
            device_name: "pi".into(),
            device_kind: DeviceKind::Frostsnap,
            share_image: poly_share_image(1),
            needs_consolidation: true,
            third_party: Some(pi()),
        }
    }

    /// The share post as members before the third-party extension derived it.
    mod before_the_extension {
        use super::*;

        #[derive(Debug, bincode::Encode, bincode::Decode)]
        pub struct SharePost {
            pub device_id: DeviceId,
            pub device_name: String,
            pub device_kind: DeviceKind,
            pub share_image: ShareImage,
            pub needs_consolidation: bool,
        }

        #[derive(Debug, bincode::Encode, bincode::Decode)]
        #[allow(clippy::large_enum_variant)]
        pub enum RecoveryLobbyMessage {
            Presence,
            Share(SharePost),
        }
    }

    fn content_bytes(event: &Event) -> Vec<u8> {
        BASE64.decode(&event.content).unwrap()
    }

    #[tokio::test]
    async fn a_share_names_its_third_party_signer_and_older_members_still_read_it() {
        let keys = nostr_sdk::Keys::generate();
        let event = recovery_event(&keys, RecoveryLobbyMessage::Share(post_from_a_pi())).await;

        let Ok(RecoveryLobbyMessage::Share(post)) = decode_lobby_message(&event) else {
            panic!("a Share comes back as a Share");
        };
        assert_eq!(post.third_party, Some(pi()));

        let (old, _) = bincode::decode_from_slice::<before_the_extension::RecoveryLobbyMessage, _>(
            &content_bytes(&event),
            BINCODE_CONFIG,
        )
        .unwrap();
        let before_the_extension::RecoveryLobbyMessage::Share(old) = old else {
            panic!("an older member reads a Share");
        };
        assert_eq!(old.device_id, did(1));
        assert_eq!(old.share_image, poly_share_image(1));
    }

    #[tokio::test]
    async fn a_share_without_a_third_party_signer_keeps_its_old_bytes() {
        let keys = nostr_sdk::Keys::generate();
        let post = SharePost {
            third_party: None,
            ..post_from_a_pi()
        };
        let event = recovery_event(&keys, RecoveryLobbyMessage::Share(post.clone())).await;

        let old =
            before_the_extension::RecoveryLobbyMessage::Share(before_the_extension::SharePost {
                device_id: post.device_id,
                device_name: post.device_name,
                device_kind: post.device_kind,
                share_image: post.share_image,
                needs_consolidation: post.needs_consolidation,
            });
        assert_eq!(
            content_bytes(&event),
            bincode::encode_to_vec(&old, BINCODE_CONFIG).unwrap()
        );
    }

    #[tokio::test]
    async fn a_share_extension_that_doesnt_fit_is_ignored() {
        let keys = nostr_sdk::Keys::generate();
        let msg = RecoveryLobbyMessage::Share(SharePost {
            third_party: None,
            ..post_from_a_pi()
        });
        let too_long = ThirdPartySigner {
            manufacturer: "OpenFROST".into(),
            model: "x".repeat(ThirdPartySigner::FIELD_MAX + 1),
        };
        let mut trailers = vec![
            bincode::encode_to_vec(&too_long, BINCODE_CONFIG).unwrap(),
            vec![0xff],
        ];
        trailers.push(vec![]);
        for trailer in trailers {
            let mut bytes = bincode::encode_to_vec(&msg, BINCODE_CONFIG).unwrap();
            bytes.extend(trailer);
            let event =
                nostr_sdk::EventBuilder::new(KIND_FROSTSNAP_RECOVERY_LOBBY, BASE64.encode(bytes))
                    .build(keys.public_key())
                    .sign(&keys)
                    .await
                    .unwrap();
            let Ok(RecoveryLobbyMessage::Share(post)) = decode_lobby_message(&event) else {
                panic!("the message still decodes");
            };
            assert_eq!(post.third_party, None);
        }
    }

    #[tokio::test]
    async fn the_lobby_keeps_a_shares_third_party_signer() {
        let member = nostr_sdk::Keys::generate();
        let event = recovery_event(&member, RecoveryLobbyMessage::Share(post_from_a_pi())).await;
        let mut state = base_state();
        let mut runtime = RecoveryRuntime::default();

        process_event(&event, &mut state, &mut runtime, &[], &());

        assert_eq!(state.shares[0].post.third_party, Some(pi()));
    }

    struct BufferWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for BufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A Share whose device id isn't a point is ignored with a warning, a Finish naming that
    /// share waits like one naming an unknown share, and honest shares still finish the lobby.
    #[tokio::test]
    async fn share_with_invalid_device_id_is_ignored_and_honest_shares_still_finish() {
        // Test a bad prefix and a 0x02 prefix whose x isn't on the curve, since 5³ + 7 has no
        // square root mod p.
        let mut off_curve = [0u8; 33];
        off_curve[0] = 0x02;
        off_curve[32] = 5;
        let bad_ids = [DeviceId([0u8; 33]), DeviceId(off_curve)];
        assert!(bad_ids.iter().all(|id| id.try_pubkey().is_none()));

        for bad_id in bad_ids {
            let (leader, joiner, attacker) = (
                nostr_sdk::Keys::generate(),
                nostr_sdk::Keys::generate(),
                nostr_sdk::Keys::generate(),
            );
            let attacker_pk: PublicKey = attacker.public_key().into();
            let s1 = share_on_line(&leader, 1, 1, 100).await;
            let s2 = share_on_line(&joiner, 2, 2, 100).await;
            let bad_share = lobby_message_at(
                &attacker,
                &RecoveryLobbyMessage::Share(SharePost {
                    device_id: bad_id,
                    device_name: "bad".into(),
                    device_kind: DeviceKind::Frostsnap,
                    // Use an image on the polynomial so only the device id check stops the share
                    // and any Finish that names the share.
                    share_image: poly_share_image(3),
                    needs_consolidation: false,
                    third_party: None,
                }),
                100,
            )
            .await;

            let mut fold = Fold::new(&leader);
            let logs = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
            let make_writer = {
                let logs = logs.clone();
                move || BufferWriter(logs.clone())
            };
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(make_writer)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                fold.feed(&bad_share);
            });

            assert!(
                fold.state.shares.is_empty(),
                "invalid device id must stay out of the share pool"
            );
            assert!(
                !fold.state.participants.contains_key(&attacker_pk),
                "an ignored Share must not add its author as a participant"
            );
            assert!(
                fold.runtime.share_events.is_empty(),
                "an ignored Share must not enter share_events"
            );
            assert!(
                fold.emitted.lock().unwrap().is_empty(),
                "an ignored Share must emit no lobby events"
            );
            let logged = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
            assert!(
                logged.contains("WARN") && logged.contains(&EventId::from(bad_share.id).to_hex()),
                "an ignored Share must log a warning naming the event, got: {logged:?}"
            );

            // A Finish naming the ignored share behaves like one naming an unknown share. The
            // lobby holds the Finish as missing, ignores the bad share if lookup returns the
            // event, and fails once the grace period passes.
            fold.feed(&s1);
            fold.feed(&finish_at(&leader, &[&s1, &bad_share], 101).await);
            assert!(fold.state.finished.is_none());
            assert_eq!(
                fold.state.pending_finish,
                Some(PendingFinish {
                    missing: 1,
                    total: 2,
                    gave_up: false,
                })
            );
            assert_eq!(fold.failures(), 0);

            fold.lookup_found(vec![bad_share.clone()]);
            assert!(fold.state.finished.is_none());
            assert_eq!(
                fold.state.pending_finish.as_ref().map(|p| p.missing),
                Some(1)
            );

            fold.grace_passed();
            assert_eq!(fold.failures(), 1);
            assert_eq!(
                fold.state.pending_finish,
                Some(PendingFinish {
                    missing: 1,
                    total: 2,
                    gave_up: true,
                })
            );

            // A late delivery of the ignored share still leaves the Finish unfinished.
            fold.feed(&bad_share);
            assert!(fold.state.finished.is_none());

            // Honest shares and a Finish naming them still complete the recovery.
            fold.feed(&s2);
            fold.feed(&finish_at(&leader, &[&s1, &s2], 102).await);
            assert_eq!(
                fold.state.finished.as_ref().map(|f| f.share_refs.clone()),
                Some(vec![s1.id.into(), s2.id.into()])
            );
            assert_eq!(fold.state.pending_finish, None);
            assert_eq!(fold.failures(), 1);
        }
    }
}
