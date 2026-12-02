mod events;
mod tree;

pub use events::{
    ChannelEvent, ChannelParticipant, ConfirmedSubsetEntry, ConnectionState, GroupMember,
    ObservationKind, ShareIndexOutOfRange, SigningEvent,
};
use events::{ReceiveAddressPayload, SigningMessage};

use self::tree::{SigningEventTree, TimerAction, WireEvent};
use crate::EventId;
use crate::{
    channel::ChannelKeys,
    channel_runner::{
        decode_bincode, extract_e_tag, ChannelInfraEvent, ChannelMessageDraft, ChannelRunner,
        ChannelRunnerEvent, ChannelRunnerHandle, EventMeta,
    },
};
use anyhow::{anyhow, Result};
use frostsnap_coordinator::Sink;
use frostsnap_core::{
    coordinator::{
        KeyContext, ParticipantBinonces, ParticipantSignatureShares, RemoteSignRandomness,
    },
    WireSignTask,
};
use nostr_sdk::{Client, Event, Keys, Kind};
use std::collections::{BTreeMap, HashMap};
use std::future::{self, Future};
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant};

const KIND_FROSTSNAP_SIGNING: Kind = Kind::Custom(9001);
const KIND_FROSTSNAP_RECEIVE_ADDRESS: Kind = Kind::Custom(7800);

/// How long to wait for more sign offers before deciding the round. Every
/// new offer resets the timer; when this window elapses without a new offer
/// landing, the tree emits [`SigningEvent::RoundConfirmed`] (once threshold
/// shares have been offered) or [`SigningEvent::RoundPending`].
pub const DEFAULT_SETTLING_WINDOW: Duration = Duration::from_millis(4000);

// ============================================================================
// ChannelClient
// ============================================================================

/// The participants of a signing channel's creation event, when its init data belongs to
/// `key_context`. The access structure id commits to the root key, so a creation event for
/// another key, with a share index past 32 bits, or naming a share index or a pubkey twice,
/// gives nothing.
fn init_participants(event: &Event, key_context: &KeyContext) -> Option<Vec<ChannelParticipant>> {
    let init_data = valid_init_data(event, key_context)?;
    match init_data
        .participants
        .iter()
        .map(ChannelParticipant::try_from)
        .collect()
    {
        Ok(participants) => Some(participants),
        Err(e) => {
            tracing::warn!(event_id = %event.id, error = ?e, "channel init data has a share index past 32 bits");
            None
        }
    }
}

/// Whether a creation event agrees with the share owners this member saved. The event must
/// pass [`init_participants`] and give every saved share index to the same pubkey. It may name
/// shares the saved list lacks.
fn owners_agree(
    event: &Event,
    key_context: &KeyContext,
    owners: &[crate::channel::ParticipantShares],
) -> bool {
    let Some(participants) = init_participants(event, key_context) else {
        return false;
    };
    let assigned: std::collections::HashMap<u32, crate::PublicKey> = participants
        .iter()
        .flat_map(|p| p.share_indices.iter().map(move |index| (*index, p.pubkey)))
        .collect();
    let agrees = owners.iter().all(|owner| {
        owner.share_indices.iter().all(|index| {
            u32::try_from(*index)
                .ok()
                .and_then(|index| assigned.get(&index))
                == Some(&owner.pubkey)
        })
    });
    if !agrees {
        tracing::warn!(event_id = %event.id, "creation event gives a saved share to someone else");
    }
    agrees
}

/// Who owns which share, in an order that doesn't depend on how a list was written.
fn roster(
    participants: &[crate::channel::ParticipantShares],
) -> std::collections::BTreeMap<frostsnap_core::schnorr_fun::frost::ShareIndex, crate::PublicKey> {
    participants
        .iter()
        .flat_map(|p| p.share_indices.iter().map(move |index| (*index, p.pubkey)))
        .collect()
}

/// The init data of a creation event for `key_context` that names each share index and each
/// pubkey once.
fn valid_init_data(event: &Event, key_context: &KeyContext) -> Option<crate::ChannelInitData> {
    let init_data = match decode_bincode::<crate::ChannelInitData>(event) {
        Ok(init_data) => init_data,
        Err(e) => {
            tracing::warn!(event_id = %event.id, error = %e, "failed to decode channel init data");
            return None;
        }
    };
    if init_data.access_structure_id() != key_context.access_structure_id()
        || init_data.purpose != key_context.purpose
    {
        tracing::warn!(event_id = %event.id, "channel init data belongs to another key");
        return None;
    }
    let mut indices = std::collections::HashSet::new();
    let mut pubkeys = std::collections::HashSet::new();
    for participant in &init_data.participants {
        if !pubkeys.insert(participant.pubkey) {
            tracing::warn!(event_id = %event.id, "channel init data names a pubkey twice");
            return None;
        }
        if !participant
            .share_indices
            .iter()
            .all(|index| indices.insert(*index))
        {
            tracing::warn!(event_id = %event.id, "channel init data names a share index twice");
            return None;
        }
    }
    Some(init_data)
}

pub struct ChannelClient {
    channel_keys: ChannelKeys,
    key_context: KeyContext,
    init_data: Option<crate::ChannelInitData>,
    settling_window: Duration,
    share_owners: Vec<crate::channel::ParticipantShares>,
    creation_event_id: Option<EventId>,
}

/// Signing events the client holds until the creation event arrives.
const MAX_PRE_CREATION_EVENTS: usize = 256;

impl ChannelClient {
    pub fn new(key_context: KeyContext, init_data: Option<crate::ChannelInitData>) -> Self {
        let channel_keys =
            ChannelKeys::from_access_structure_id(&key_context.access_structure_id());
        Self {
            channel_keys,
            key_context,
            init_data,
            settling_window: DEFAULT_SETTLING_WINDOW,
            share_owners: Vec::new(),
            creation_event_id: None,
        }
    }

    /// Who owns which share, from a source the app trusts more than the channel's creation
    /// event, such as the keygen or recovery this app took part in. Offers naming a share owned
    /// by someone else are refused. The creation event's list only fills in shares this list
    /// leaves out.
    pub fn with_share_owners(mut self, owners: Vec<crate::channel::ParticipantShares>) -> Self {
        self.share_owners = owners;
        self
    }

    /// The inner id of the creation event this member accepts, from a wallet invite link or a
    /// channel state the app saved. Every other creation event is ignored.
    pub fn with_creation_event_id(mut self, creation_event_id: EventId) -> Self {
        self.creation_event_id = Some(creation_event_id);
        self
    }

    /// Override the settling window (how long to wait for more offers before
    /// deciding the round). Tests typically pass a short window, or pair it
    /// with `tokio::time::pause()` (which requires tokio's `test-util` feature).
    pub fn with_settling_window(mut self, d: Duration) -> Self {
        self.settling_window = d;
        self
    }

    pub async fn run(
        self,
        client: Client,
        sink: impl Sink<ChannelEvent> + Clone,
        identity: crate::NostrIdentity,
    ) -> Result<ChannelHandle> {
        sink.send(ChannelEvent::ConnectionState(ConnectionState::Connecting));

        // Build channel init inner event if we have init data to publish
        let mut runner = ChannelRunner::new(self.channel_keys.clone())
            .signing_channel()
            .with_external_profile_fetch(false);
        if let Some(init_data) = &self.init_data {
            let init_inner = init_data.to_channel_creation_event()?;
            // Every member refuses init data that names a share or a pubkey twice, so it would
            // never give the channel a state.
            if init_participants(&init_inner, &self.key_context).is_none() {
                return Err(anyhow::anyhow!(
                    "the wallet's init data names a share or a member twice"
                ));
            }
            // The creator knows the real roster, so it accepts only a creation event with exactly
            // that roster. Another creator's event for the same roster passes even when its
            // display fields differ, so every member keeps the oldest one. A member who posts an
            // event with another roster can't stop the creator from publishing the real one.
            let key_context = self.key_context.clone();
            let own_roster = roster(&init_data.participants);
            let pinned = self.creation_event_id.map(nostr_sdk::EventId::from);
            runner = runner
                .with_init_event(init_inner)
                .with_creation_check(move |event| {
                    pinned.is_none_or(|pinned| event.id == pinned)
                        && valid_init_data(event, &key_context)
                            .is_some_and(|init_data| roster(&init_data.participants) == own_roster)
                });
        } else {
            // Any other member checks the event against the owners it saved. With none saved,
            // that's the checks in `init_participants`.
            let key_context = self.key_context.clone();
            let owners = self.share_owners.clone();
            let pinned = self.creation_event_id.map(nostr_sdk::EventId::from);
            runner = runner.with_creation_check(move |event| {
                pinned.is_none_or(|pinned| event.id == pinned)
                    && owners_agree(event, &key_context, &owners)
            });
        }
        runner = runner.with_identity(identity)?;

        let (runner_handle, mut events) = runner.run(client).await?;

        // Chat keeps the existing cmd_tx flow (optimistic ChatMessage
        // emit + `publish_prepared` + `MessageSent`/`MessageSendFailed`
        // on the sink). Signing events bypass the cmd loop entirely
        // and call `runner_handle.dispatch` directly — the AppEvent
        // branch below then handles the resulting echo identically
        // to a peer event (Sink fires with `pending: false`).
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ChannelCommand>(32);

        sink.send(ChannelEvent::ConnectionState(ConnectionState::Connected));

        // Publishing waits on the runner, and the runner may be waiting
        // for the task below to take its next event, so publishes run in
        // their own task. One task keeps them in send order, and reports
        // outcomes back to the main task so `activity.address_announcements`
        // is populated only on relay acceptance and strictly before
        // `MessageSent` is emitted.
        enum PublishJob {
            Chat(Event),
            ReceiveAddress {
                prepared: Event,
                derivation_index: u32,
            },
        }
        enum PublishResult {
            Sent {
                message_id: EventId,
                receive_address_index: Option<u32>,
            },
            Failed(ChannelEvent),
        }

        let (publish_tx, mut publish_rx) = mpsc::unbounded_channel::<PublishJob>();
        let (publish_done_tx, mut publish_done_rx) = mpsc::unbounded_channel::<PublishResult>();
        {
            let runner_handle = runner_handle.clone();
            tokio::spawn(async move {
                while let Some(job) = publish_rx.recv().await {
                    let (prepared, receive_address_index) = match job {
                        PublishJob::Chat(prepared) => (prepared, None),
                        PublishJob::ReceiveAddress {
                            prepared,
                            derivation_index,
                        } => (prepared, Some(derivation_index)),
                    };
                    let message_id: EventId = prepared.id.into();
                    let kind = prepared.kind;
                    let reason = match runner_handle.publish_prepared(prepared).await {
                        Ok(outcome) if outcome.any_relay_success() => {
                            let _ = publish_done_tx.send(PublishResult::Sent {
                                message_id,
                                receive_address_index,
                            });
                            continue;
                        }
                        Ok(outcome) => format!("no relay accepted: {:?}", outcome.relay_failed),
                        Err(e) => e.to_string(),
                    };
                    tracing::error!(%reason, %kind, "failed to send channel message");
                    let failed_event = if receive_address_index.is_some() {
                        ChannelEvent::ReceiveAddressSendFailed { message_id, reason }
                    } else {
                        ChannelEvent::MessageSendFailed { message_id, reason }
                    };
                    let _ = publish_done_tx.send(PublishResult::Failed(failed_event));
                }
            });
        }

        let runner_handle_for_task = runner_handle.clone();
        let key_context = self.key_context.clone();
        let creation_key_context = self.key_context.clone();
        let settling_window = self.settling_window;
        let share_owners = self.share_owners;
        tokio::spawn(async move {
            let mut tree = SigningEventTree::new(key_context, settling_window);
            tree.add_share_owners(&share_owners);
            let mut timers: HashMap<EventId, Instant> = HashMap::new();
            let mut activity = ActivityState::default();
            let mut publish_done_closed = false;
            // Signing events wait for the creation event, whose share owners the tree checks
            // them against. Without it an offer could take a share the creation event gives
            // someone else, and nothing would take that back.
            let mut creation_seen = false;
            let mut held: std::collections::VecDeque<Event> = Default::default();

            loop {
                tokio::select! {
                    biased;
                    result = publish_done_rx.recv(), if !publish_done_closed => {
                        match result {
                            Some(PublishResult::Sent {
                                message_id,
                                receive_address_index,
                            }) => {
                                if let Some(derivation_index) = receive_address_index {
                                    activity
                                        .address_announcements
                                        .insert(derivation_index, message_id);
                                }
                                sink.send(ChannelEvent::MessageSent { message_id });
                            }
                            Some(PublishResult::Failed(err_event)) => {
                                sink.send(err_event);
                            }
                            None => publish_done_closed = true,
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(ChannelCommand::SendPreparedMessage(prepared)) => {
                                sink.send(ChannelEvent::from_inner_chat_message(
                                    &prepared, true,
                                ));
                                let _ = publish_tx.send(PublishJob::Chat(prepared));
                            }
                            Some(ChannelCommand::SendPreparedReceiveAddress(prepared, payload)) => {
                                let message_id: EventId = prepared.id.into();
                                sink.send(ChannelEvent::ReceiveAddress {
                                    message_id,
                                    author: prepared.pubkey.into(),
                                    timestamp: prepared.created_at.as_secs(),
                                    pending: true,
                                    derivation_index: payload.derivation_index,
                                    memo: payload.memo,
                                });
                                let _ = publish_tx.send(PublishJob::ReceiveAddress {
                                    prepared,
                                    derivation_index: payload.derivation_index,
                                });
                            }
                            Some(ChannelCommand::NotifyTxObserved(tx)) => {
                                handle_notify_tx_observed(&tx, &mut activity, &sink);
                            }
                            None => break,
                        }
                    }
                    event = events.recv() => {
                        match event {
                            Some(ChannelRunnerEvent::ChatMessage { message_id, author, content, timestamp, reply_to }) => {
                                sink.send(ChannelEvent::ChatMessage {
                                    message_id,
                                    author,
                                    content,
                                    timestamp,
                                    reply_to,
                                    pending: false,
                                });
                            }
                            Some(ChannelRunnerEvent::AppEvent { inner_event, ack }) => {
                                if inner_event.kind == KIND_FROSTSNAP_SIGNING && !creation_seen {
                                    if held.len() == MAX_PRE_CREATION_EVENTS {
                                        tracing::warn!("too many signing events before the creation event, dropping the oldest");
                                        held.pop_front();
                                    }
                                    held.push_back(inner_event);
                                } else if inner_event.kind == KIND_FROSTSNAP_SIGNING {
                                    ingest_signing_event(
                                        &inner_event,
                                        &mut tree,
                                        &sink,
                                        &mut timers,
                                        &mut activity,
                                    );
                                } else if inner_event.kind == KIND_FROSTSNAP_RECEIVE_ADDRESS {
                                    match crate::channel_runner::decode_bincode::<ReceiveAddressPayload>(&inner_event) {
                                        Ok(payload) => {
                                            activity.address_announcements.insert(
                                                payload.derivation_index,
                                                inner_event.id.into(),
                                            );
                                            sink.send(ChannelEvent::ReceiveAddress {
                                                message_id: inner_event.id.into(),
                                                author: inner_event.pubkey.into(),
                                                timestamp: inner_event.created_at.as_secs(),
                                                pending: false,
                                                derivation_index: payload.derivation_index,
                                                memo: payload.memo,
                                            });
                                        }
                                        Err(e) => {
                                            sink.send(ChannelEvent::Error {
                                                event_id: inner_event.id.into(),
                                                author: inner_event.pubkey.into(),
                                                timestamp: inner_event.created_at.as_secs(),
                                                reason: format!(
                                                    "failed to decode receive-address payload: {e}"
                                                ),
                                            });
                                        }
                                    }
                                }
                                // Signal the dispatch ack AFTER
                                // `process_signing_inner_event` +
                                // `dispatch_signing_output` — so a
                                // local `dispatch` caller only
                                // resolves once the sink has fired
                                // with the tree update. `None` for
                                // events arriving via subscription.
                                if let Some(ack) = ack {
                                    let _ = ack.send(());
                                }
                            }
                            Some(ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
                                members,
                                ..
                            })) => {
                                // Block pattern: forward the full member
                                // state unperturbed on every change.
                                sink.send(ChannelEvent::GroupMetadata { members });
                            }
                            Some(ChannelRunnerEvent::ReplayComplete) => {}
                            Some(ChannelRunnerEvent::CreationEventReceived) => {
                                // The runner only accepts a creation event that passes
                                // `init_participants`, so this lookup finds participants.
                                let event = runner_handle_for_task.creation_event();
                                let participants = event
                                    .as_ref()
                                    .and_then(|event| init_participants(event, &creation_key_context));
                                if let (Some(event), Some(participants)) = (event, participants) {
                                    // The app's own list of share owners goes in first, so this
                                    // only fills in shares that list leaves out.
                                    if let Ok(init_data) = decode_bincode::<crate::ChannelInitData>(&event) {
                                        tree.add_share_owners(&init_data.participants);
                                    }
                                    sink.send(ChannelEvent::ChannelState {
                                        creation_event_id: event.id.into(),
                                        participants,
                                    });
                                    if !creation_seen {
                                        creation_seen = true;
                                        for held_event in held.drain(..) {
                                            ingest_signing_event(
                                                &held_event,
                                                &mut tree,
                                                &sink,
                                                &mut timers,
                                                &mut activity,
                                            );
                                        }
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    Some(request_id) = next_timer(&timers) => {
                        timers.remove(&request_id);
                        if let Some(signing_event) = tree.timer_expired(request_id)
                        {
                            sink.send(ChannelEvent::Signing {
                                event: signing_event,
                                pending: false,
                            });
                        }
                    }
                }
            }
        });

        Ok(ChannelHandle {
            cmd_tx,
            runner_handle,
        })
    }
}

enum ChannelCommand {
    /// Chat message to be published optimistically (with a `pending`
    /// `ChatMessage` already on the sink) and then reported via
    /// `MessageSent` / `MessageSendFailed`.
    SendPreparedMessage(Event),
    /// Receive-address share message — same optimistic→sent/failed
    /// lifecycle as chat, but emits `ChannelEvent::ReceiveAddress`
    /// (pending=true) on entry and `ReceiveAddressSendFailed` on
    /// failure. Success reuses `MessageSent { id }`.
    SendPreparedReceiveAddress(Event, ReceiveAddressPayload),
    /// Dart pumps each wallet-stream tx through this to drive the
    /// runner's tx-observation correlation fold. Local-only — no
    /// relay traffic.
    NotifyTxObserved(frostsnap_coordinator::bitcoin::wallet::Transaction),
}

/// Per-tx state held by the runner. Resolved correlation fields are
/// set ONCE on first observation and never updated (chronology-only
/// — no back-patching when later chat events arrive).
struct ObservedTx {
    /// BDK's `first_seen` — chat-timeline anchor for the Mempool
    /// emission. Stable across re-observation.
    first_seen: Option<u64>,
    confirmation_time: Option<u64>,
    address_reveal_event: Option<EventId>,
    signing_start_event: Option<EventId>,
    mempool_emitted: bool,
    confirmation_emitted: bool,
}

/// Runner-internal correlation state. Folded from nostr events
/// (`address_announcements`, `signing_starts_by_txid` — replay-
/// derived) and Dart-pumped wallet observations (`observed_txs` —
/// driven by local snapshots, not bitwise-identical across
/// participants).
#[derive(Default)]
struct ActivityState {
    address_announcements: BTreeMap<u32, EventId>,
    signing_starts_by_txid: BTreeMap<String, EventId>,
    observed_txs: BTreeMap<String, ObservedTx>,
}

/// Handle for sending messages to an active channel. Chat goes via
/// `cmd_tx` so the task can drive its "optimistic emit → publish →
/// final status" sink flow. Signing protocol events go direct to
/// `runner_handle.dispatch` — the runner gates local apply on relay
/// OK and the task's AppEvent branch handles the echo identically
/// to a peer event.
#[derive(Clone)]
pub struct ChannelHandle {
    cmd_tx: mpsc::Sender<ChannelCommand>,
    pub runner_handle: ChannelRunnerHandle,
}

impl ChannelHandle {
    pub async fn send_message(
        &self,
        content: String,
        reply_to: Option<EventId>,
        keys: &Keys,
    ) -> Result<EventId> {
        let draft = ChannelMessageDraft::text(content, reply_to.into_iter().collect());
        let prepared = draft.prepare(keys).await?;
        let message_id: EventId = prepared.id.into();

        self.cmd_tx
            .send(ChannelCommand::SendPreparedMessage(prepared))
            .await
            .map_err(|_| anyhow!("channel closed"))?;

        Ok(message_id)
    }

    pub async fn send_receive_address(
        &self,
        keys: &Keys,
        derivation_index: u32,
        memo: String,
    ) -> Result<EventId> {
        let payload = ReceiveAddressPayload {
            derivation_index,
            memo,
        };
        let draft = ChannelMessageDraft::app(KIND_FROSTSNAP_RECEIVE_ADDRESS, &payload, vec![])?;
        let prepared = draft.prepare(keys).await?;
        let message_id: EventId = prepared.id.into();

        self.cmd_tx
            .send(ChannelCommand::SendPreparedReceiveAddress(
                prepared, payload,
            ))
            .await
            .map_err(|_| anyhow!("channel closed"))?;

        Ok(message_id)
    }

    pub async fn send_sign_request(
        &self,
        keys: &Keys,
        sign_task: WireSignTask,
        message: String,
    ) -> Result<EventId> {
        let signing_msg = SigningMessage::Request {
            sign_task,
            message,
            randomness: RemoteSignRandomness::random(&mut rand_core::OsRng),
        };
        self.send_signing_event(keys, &signing_msg, None).await
    }

    /// Pump a wallet-stream tx into the runner. Drives the
    /// tx-observation correlation fold. Local-only — no relay
    /// traffic. Idempotent: repeated notifies of the same tx
    /// don't re-emit events.
    pub async fn notify_tx_observed(
        &self,
        tx: frostsnap_coordinator::bitcoin::wallet::Transaction,
    ) -> Result<()> {
        self.cmd_tx
            .send(ChannelCommand::NotifyTxObserved(tx))
            .await
            .map_err(|_| anyhow!("channel closed"))?;
        Ok(())
    }

    /// Publish a sign offer. Every offer's reply_to is the request's event id.
    pub async fn send_sign_offer(
        &self,
        keys: &Keys,
        request_id: EventId,
        binonces: Vec<ParticipantBinonces>,
    ) -> Result<EventId> {
        let message = SigningMessage::Offer { binonces };
        self.send_signing_event(keys, &message, Some(request_id))
            .await
    }

    /// Publish a signing partial. `offer_subset` names the offer events
    /// whose binonces the caller signed against — combiners resolve each
    /// event_id to its offer and recover `session_id` from those binonces.
    pub async fn send_sign_partial(
        &self,
        keys: &Keys,
        request_id: EventId,
        offer_subset: Vec<EventId>,
        signature_shares: ParticipantSignatureShares,
    ) -> Result<EventId> {
        use self::events::WireEventId;
        let message = SigningMessage::Partial {
            offer_subset: offer_subset.into_iter().map(WireEventId::from).collect(),
            signature_shares,
        };
        self.send_signing_event(keys, &message, Some(request_id))
            .await
    }

    pub async fn send_sign_cancel(&self, keys: &Keys, request_id: EventId) -> Result<EventId> {
        let message = SigningMessage::Cancel;
        self.send_signing_event(keys, &message, Some(request_id))
            .await
    }

    async fn send_signing_event(
        &self,
        keys: &Keys,
        message: &SigningMessage,
        reply_to: Option<EventId>,
    ) -> Result<EventId> {
        let draft = ChannelMessageDraft::app(
            KIND_FROSTSNAP_SIGNING,
            message,
            reply_to.into_iter().collect(),
        )?;
        // Dispatch: publishes to relays, gates on ≥1 relay OK, and
        // — on success — feeds the event through the runner's AppEvent
        // path so the signing tree + sink update identically to a
        // peer-received event. `.await` resolves only after the Sink
        // has fired. No optimistic local apply; no retry queue.
        let outcome = self.runner_handle.dispatch(keys, draft).await?;
        if !outcome.any_relay_success() {
            return Err(anyhow!(
                "no relay accepted the signing event: {:?}",
                outcome.relay_failed
            ));
        }
        Ok(outcome.inner_event_id)
    }
}

// ============================================================================
// Timer helpers
// ============================================================================

/// Feeds one signing event to the tree and passes on what comes out.
fn ingest_signing_event(
    inner_event: &Event,
    tree: &mut SigningEventTree,
    sink: &impl Sink<ChannelEvent>,
    timers: &mut HashMap<EventId, Instant>,
    activity: &mut ActivityState,
) {
    match process_signing_inner_event(inner_event, tree) {
        Ok((signing_evts, timer_acts)) => {
            dispatch_signing_output(signing_evts, timer_acts, false, sink, timers, activity);
        }
        Err(err_event) => sink.send(err_event),
    }
}

fn apply_timer_actions(timers: &mut HashMap<EventId, Instant>, actions: Vec<TimerAction>) {
    for action in actions {
        match action {
            TimerAction::Set {
                request_id,
                duration,
            } => {
                timers.insert(request_id, Instant::now() + duration);
            }
            TimerAction::Cancel { request_id } => {
                timers.remove(&request_id);
            }
        }
    }
}

fn next_timer(
    timers: &HashMap<EventId, Instant>,
) -> Pin<Box<dyn Future<Output = Option<EventId>> + Send + '_>> {
    if let Some((&request_id, &deadline)) = timers.iter().min_by_key(|(_, inst)| **inst) {
        Box::pin(async move {
            sleep_until(deadline).await;
            Some(request_id)
        })
    } else {
        Box::pin(future::pending())
    }
}

// ============================================================================
// Signing event processing
// ============================================================================

#[allow(clippy::result_large_err)]
/// Decode a signing inner event, feed it to the tree, and return the
/// resulting signing events + timer actions. Decode errors come back as
/// `Err(ChannelEvent::Error)`.
fn process_signing_inner_event(
    inner_event: &Event,
    tree: &mut SigningEventTree,
) -> Result<(Vec<SigningEvent>, Vec<TimerAction>), ChannelEvent> {
    let meta = EventMeta::from_event(inner_event);

    let err = |reason: String| ChannelEvent::Error {
        event_id: meta.event_id,
        author: meta.author,
        timestamp: meta.timestamp,
        reason,
    };

    let message: SigningMessage = decode_bincode(inner_event).map_err(|e| {
        tracing::warn!(event_id = %meta.event_id, error = %e, "failed to decode signing message");
        err(format!("failed to decode signing message: {e}"))
    })?;

    let wire = match message {
        SigningMessage::Request {
            sign_task,
            message,
            randomness,
        } => WireEvent::Request {
            sign_task,
            message,
            randomness,
        },
        SigningMessage::Offer { binonces } => {
            let request_id = extract_e_tag(inner_event)
                .ok_or_else(|| err("signing offer missing e-tag".into()))?;
            WireEvent::Offer {
                request_id,
                binonces,
            }
        }
        SigningMessage::Partial {
            offer_subset,
            signature_shares,
        } => {
            let request_id = extract_e_tag(inner_event)
                .ok_or_else(|| err("signing partial missing e-tag".into()))?;
            WireEvent::Partial {
                request_id,
                offer_subset: offer_subset.into_iter().map(EventId::from).collect(),
                signature_shares,
            }
        }
        SigningMessage::Cancel => {
            let request_id = extract_e_tag(inner_event)
                .ok_or_else(|| err("signing cancel missing e-tag".into()))?;
            WireEvent::Cancel { request_id }
        }
    };

    Ok(tree.ingest_wire(meta, wire))
}

/// Wallet observation → correlation fold + emit. Resolves the
/// receive-address and signing-start correlations once at first
/// observation (chronology-only — never back-patches). Emits
/// Mempool / Confirmed events once each per tx.
fn handle_notify_tx_observed(
    tx: &frostsnap_coordinator::bitcoin::wallet::Transaction,
    activity: &mut ActivityState,
    sink: &impl Sink<ChannelEvent>,
) {
    use events::ObservationKind;

    let txid = tx.txid.to_string();
    let first_seen = tx.first_seen;
    let confirmation_time = tx.confirmation_time.as_ref().map(|c| c.time);

    let entry = activity
        .observed_txs
        .entry(txid.clone())
        .or_insert_with(|| {
            // Mine-EXTERNAL-output derivation indices: iterate
            // `tx.inner.output` (NOT `tx.is_mine.values()` — that map
            // mixes input + output owned scripts), and filter to the
            // external keychain (receive addresses). Internal change
            // outputs share the index space but are never the target
            // of an `address_announcements` entry, so excluding them
            // here prevents false-positive quote attachment on
            // outgoing-with-change txs. Lowest index wins for receive
            // correlation.
            let mut mine_output_indices: Vec<u32> = tx
                .inner
                .output
                .iter()
                .filter_map(|txout| {
                    tx.is_mine.get(&txout.script_pubkey).and_then(|path| {
                        (path.account_keychain.keychain
                            == frostsnap_core::tweak::Keychain::External)
                            .then_some(path.index.to_u32())
                    })
                })
                .collect();
            mine_output_indices.sort();
            let address_reveal_event = mine_output_indices
                .iter()
                .find_map(|idx| activity.address_announcements.get(idx).copied());
            let signing_start_event = activity.signing_starts_by_txid.get(&txid).copied();
            ObservedTx {
                first_seen,
                confirmation_time,
                address_reveal_event,
                signing_start_event,
                mempool_emitted: false,
                confirmation_emitted: false,
            }
        });

    // Latch `first_seen` once observed and never retroactively after
    // confirmation: lowering `first_seen` after the Mempool event went
    // out would relax the `Confirmed` clamp below and let `Confirmed`
    // sort before `Mempool`.
    if entry.first_seen.is_none() && !entry.confirmation_emitted {
        entry.first_seen = first_seen;
    }
    if entry.confirmation_time.is_none() {
        entry.confirmation_time = confirmation_time;
    }

    if let Some(fs) = entry.first_seen {
        if !entry.mempool_emitted {
            entry.mempool_emitted = true;
            sink.send(ChannelEvent::TxObservation {
                txid: txid.clone(),
                kind: ObservationKind::Mempool,
                timestamp: fs,
                address_reveal_event: entry.address_reveal_event,
                signing_start_event: entry.signing_start_event,
            });
        }
    }
    if let Some(ct) = entry.confirmation_time {
        if !entry.confirmation_emitted {
            entry.confirmation_emitted = true;
            // Confirmed timestamp must not sort before the Mempool
            // entry. Miner's block.time has ±2h fudge factor and can
            // be earlier than our first_seen. Clamp to
            // first_seen + 1 second so confirmed always lands
            // strictly after the mempool card.
            let timestamp = match entry.first_seen {
                Some(fs) => ct.max(fs.saturating_add(1)),
                None => ct,
            };
            sink.send(ChannelEvent::TxObservation {
                txid,
                kind: ObservationKind::Confirmed,
                timestamp,
                address_reveal_event: entry.address_reveal_event,
                signing_start_event: entry.signing_start_event,
            });
        }
    }
}

/// Send signing events + timer actions to sink/timers. The `pending` flag
/// marks the first signing event as a local optimistic echo. Folds
/// `SigningEvent::Request` entries into `activity.signing_starts_by_txid`
/// for chat→tx correlation on later wallet observations.
fn dispatch_signing_output(
    signing_events: Vec<SigningEvent>,
    timer_actions: Vec<TimerAction>,
    pending: bool,
    sink: &impl Sink<ChannelEvent>,
    timers: &mut HashMap<EventId, Instant>,
    activity: &mut ActivityState,
) {
    for (i, event) in signing_events.into_iter().enumerate() {
        if let SigningEvent::Request {
            event_id,
            sign_task: frostsnap_core::WireSignTask::BitcoinTransaction(template),
            ..
        } = &event
        {
            let txid = template.txid().to_string();
            activity
                .signing_starts_by_txid
                .entry(txid)
                .or_insert(*event_id);
        }
        sink.send(ChannelEvent::Signing {
            event,
            pending: pending && i == 0,
        });
    }
    apply_timer_actions(timers, timer_actions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{ChannelInitData, ParticipantShares};
    use crate::channel_runner::send_prepared_message;
    use crate::{NostrIdentity, Nsec, ToBech32};
    use bitcoin::{absolute::LockTime, transaction::Version, Amount, ScriptBuf, TxOut};
    use frostsnap_coordinator::bitcoin::wallet::{ConfirmationTime, Transaction};
    use frostsnap_core::device::KeyPurpose;
    use frostsnap_core::schnorr_fun::{
        frost::{ShareIndex, SharedKey},
        fun::{g, marker::*, Point, Scalar, G},
    };
    use frostsnap_core::tweak::{BitcoinBip32Path, NormalIndex, Xpub};
    use nostr_relay_builder::prelude::{
        BoxedFuture, LocalRelay, MockRelay, PolicyResult, RelayBuilder, WritePolicy,
    };
    use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    fn test_shared_key(seed: u64, threshold: u16) -> SharedKey {
        let mut rng = ChaCha20Rng::seed_from_u64(seed);
        let poly: Vec<Point<Normal, Public, Zero>> = (0..threshold)
            .map(|_| {
                let scalar = Scalar::<Secret, NonZero>::random(&mut rng);
                g!(scalar * G).normalize().mark_zero()
            })
            .collect();
        SharedKey::from_poly(poly).non_zero().unwrap()
    }

    fn key_context_from(root_shared_key: &SharedKey, purpose: KeyPurpose) -> KeyContext {
        let app_shared_key = Xpub::from_rootkey(root_shared_key.clone()).rootkey_to_master_appkey();
        KeyContext {
            app_shared_key,
            purpose,
        }
    }

    /// Sends `inner` in an outer event dated a minute ago, so it's older than anything a test
    /// sends after it. Returns the outer event id.
    async fn send_backdated(
        client: &Client,
        channel_keys: &ChannelKeys,
        inner: &Event,
    ) -> nostr_sdk::EventId {
        use nostr_sdk::{Alphabet, EventBuilder, SingleLetterTag, Tag, TagKind, Timestamp};
        let content = crate::channel_runner::encrypt_inner_event(inner, channel_keys).unwrap();
        let outer = EventBuilder::new(Kind::Custom(4), content)
            .custom_created_at(Timestamp::from_secs(Timestamp::now().as_secs() - 60))
            .tag(Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
                [channel_keys.channel_id_hex()],
            ))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let out = client.send_event(&outer).await.unwrap();
        assert!(!out.success.is_empty());
        outer.id
    }

    /// Waits until `notifications` carries the outer event `id`. A runner on the same client
    /// reads the same notifications in the same order, so it handles that event before any
    /// event sent later.
    async fn wait_for_outer(
        notifications: &mut tokio::sync::broadcast::Receiver<nostr_sdk::RelayPoolNotification>,
        id: nostr_sdk::EventId,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(nostr_sdk::RelayPoolNotification::Event { event, .. }) =
                    notifications.recv().await
                {
                    if event.id == id {
                        break;
                    }
                }
            }
        })
        .await
        .expect("the forged creation event never reached the member");
    }

    fn test_identity(keys: &Keys, name: &str) -> NostrIdentity {
        NostrIdentity::Generated {
            nsec: Nsec(keys.secret_key().to_bech32().expect("valid key")),
            name: name.to_string(),
            created_at: 1_700_000_000,
        }
    }

    fn make_tx(
        external_index: u32,
        first_seen: Option<u64>,
        confirmation_time: Option<ConfirmationTime>,
    ) -> Transaction {
        // Distinct script per derivation index so each test tx has a distinct txid.
        let mut script_bytes = vec![0x51, 0x20];
        script_bytes.extend_from_slice(&external_index.to_be_bytes());
        script_bytes.extend_from_slice(&[0xAB; 28]);
        let script_pubkey = ScriptBuf::from_bytes(script_bytes);

        let inner = bitcoin::Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: script_pubkey.clone(),
            }],
        };
        let txid = inner.compute_txid();
        let mut is_mine = HashMap::new();
        is_mine.insert(
            script_pubkey,
            BitcoinBip32Path::external(NormalIndex::new(external_index).unwrap()),
        );

        Transaction {
            inner: Arc::new(inner),
            txid,
            confirmation_time,
            confirmations: 0,
            first_seen,
            last_seen: first_seen,
            prevouts: HashMap::new(),
            is_mine,
        }
    }

    fn oversized_share_index() -> ShareIndex {
        let mut bytes = [0u8; 32];
        bytes[27] = 1; // 2^32
        let idx = Scalar::<Public, Zero>::from_bytes(bytes)
            .unwrap()
            .non_zero()
            .unwrap();
        assert!(u32::try_from(idx).is_err());
        idx
    }

    #[derive(Clone)]
    struct VecSink(Arc<Mutex<Vec<ChannelEvent>>>);

    impl Sink<ChannelEvent> for VecSink {
        fn send(&self, event: ChannelEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[derive(Clone)]
    struct MpscSink(mpsc::Sender<ChannelEvent>);

    impl Sink<ChannelEvent> for MpscSink {
        fn send(&self, event: ChannelEvent) {
            let _ = self.0.try_send(event);
        }
    }

    #[derive(Debug)]
    struct ToggleWritePolicy {
        accept: Arc<AtomicBool>,
    }

    impl WritePolicy for ToggleWritePolicy {
        fn admit_event<'a>(
            &'a self,
            _event: &'a Event,
            _addr: &'a std::net::SocketAddr,
        ) -> BoxedFuture<'a, PolicyResult> {
            Box::pin(async move {
                if self.accept.load(Ordering::SeqCst) {
                    PolicyResult::Accept
                } else {
                    PolicyResult::Reject("rejected for test".into())
                }
            })
        }
    }

    #[test]
    fn handle_notify_tx_observed_keeps_first_seen_monotonic() {
        let mut activity = ActivityState::default();
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let sink = VecSink(emitted.clone());

        // First sighting: mempool at t=1000.
        let tx_mempool = make_tx(1, Some(1000), None);
        handle_notify_tx_observed(&tx_mempool, &mut activity, &sink);

        // Later sighting: BDK shifts first_seen earlier to 500 and block confirms at t=700.
        let tx_confirmed = make_tx(
            1,
            Some(500),
            Some(ConfirmationTime {
                height: 100,
                time: 700,
            }),
        );
        handle_notify_tx_observed(&tx_confirmed, &mut activity, &sink);

        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 2);
        let mempool_ts = match &events[0] {
            ChannelEvent::TxObservation {
                kind: ObservationKind::Mempool,
                timestamp,
                ..
            } => *timestamp,
            other => panic!("expected Mempool, got {other:?}"),
        };
        let confirmed_ts = match &events[1] {
            ChannelEvent::TxObservation {
                kind: ObservationKind::Confirmed,
                timestamp,
                ..
            } => *timestamp,
            other => panic!("expected Confirmed, got {other:?}"),
        };
        assert_eq!(mempool_ts, 1000);
        assert!(
            confirmed_ts > mempool_ts,
            "Confirmed ({confirmed_ts}) must sort strictly after Mempool ({mempool_ts})"
        );
    }

    #[test]
    fn handle_notify_tx_observed_does_not_emit_mempool_after_confirmed() {
        let mut activity = ActivityState::default();
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let sink = VecSink(emitted.clone());

        // Confirmed first with no mempool sighting.
        let tx1 = make_tx(
            2,
            None,
            Some(ConfirmationTime {
                height: 200,
                time: 700,
            }),
        );
        handle_notify_tx_observed(&tx1, &mut activity, &sink);

        // Later update adds first_seen.
        let tx2 = make_tx(
            2,
            Some(1000),
            Some(ConfirmationTime {
                height: 200,
                time: 700,
            }),
        );
        handle_notify_tx_observed(&tx2, &mut activity, &sink);

        let events = emitted.lock().unwrap();
        assert_eq!(
            events.len(),
            1,
            "already-confirmed tx must not retroactively emit Mempool"
        );
        assert!(matches!(
            events[0],
            ChannelEvent::TxObservation {
                kind: ObservationKind::Confirmed,
                timestamp: 700,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn failed_receive_address_publish_does_not_correlate_with_tx() {
        let accept = Arc::new(AtomicBool::new(false));
        let relay = LocalRelay::new(RelayBuilder::default().write_policy(ToggleWritePolicy {
            accept: accept.clone(),
        }));
        relay.run().await.unwrap();
        let url = relay.url().await;

        let shared_key = test_shared_key(0x50, 2);
        let key_context = key_context_from(&shared_key, KeyPurpose::Test);
        let keys = Keys::generate();
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;

        let (tx, mut rx) = mpsc::channel(64);
        let handle = ChannelClient::new(key_context, None)
            .run(client, MpscSink(tx), test_identity(&keys, "alice"))
            .await
            .unwrap();

        // Send while relay rejects all writes.
        let failed_id = handle
            .send_receive_address(&keys, 7, "failed invoice".into())
            .await
            .unwrap();

        let mut saw_failed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_failed {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            if let Ok(Some(ChannelEvent::ReceiveAddressSendFailed { message_id, .. })) =
                tokio::time::timeout(rem, rx.recv()).await
            {
                if message_id == failed_id {
                    saw_failed = true;
                }
            }
        }
        assert!(saw_failed, "expected ReceiveAddressSendFailed");

        // Observing a tx paying index 7 must NOT correlate to the failed announcement.
        handle
            .notify_tx_observed(make_tx(7, Some(1000), None))
            .await
            .unwrap();
        let reveal_for_failed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(ChannelEvent::TxObservation {
                    kind: ObservationKind::Mempool,
                    address_reveal_event,
                    ..
                }) = rx.recv().await
                {
                    return address_reveal_event;
                }
            }
        })
        .await
        .expect("timed out waiting for TxObservation");
        assert_eq!(
            reveal_for_failed, None,
            "failed receive-address publish must not be recorded in address_announcements"
        );

        // Now accept writes and confirm a successful publish DOES correlate immediately after MessageSent.
        accept.store(true, Ordering::SeqCst);
        let ok_id = handle
            .send_receive_address(&keys, 8, "good invoice".into())
            .await
            .unwrap();
        let mut saw_sent = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_sent {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            if let Ok(Some(ChannelEvent::MessageSent { message_id })) =
                tokio::time::timeout(rem, rx.recv()).await
            {
                if message_id == ok_id {
                    saw_sent = true;
                }
            }
        }
        assert!(
            saw_sent,
            "expected MessageSent for accepted receive address"
        );

        handle
            .notify_tx_observed(make_tx(8, Some(2000), None))
            .await
            .unwrap();
        let reveal_for_ok = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(ChannelEvent::TxObservation {
                    kind: ObservationKind::Mempool,
                    address_reveal_event,
                    ..
                }) = rx.recv().await
                {
                    return address_reveal_event;
                }
            }
        })
        .await
        .expect("timed out waiting for second TxObservation");
        assert_eq!(reveal_for_ok, Some(ok_id));
    }

    #[tokio::test]
    async fn forged_creation_event_with_oversized_share_index_does_not_panic() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;

        let shared_key = test_shared_key(0x51, 2);
        let key_context = key_context_from(&shared_key, KeyPurpose::Test);
        let channel_keys =
            ChannelKeys::from_access_structure_id(&key_context.access_structure_id());

        let attacker = Keys::generate();
        let attacker_client = Client::builder().build();
        attacker_client.add_relay(&url).await.unwrap();
        attacker_client.connect().await;

        let forged_init = ChannelInitData {
            key_name: "wallet".into(),
            purpose: KeyPurpose::Test,
            root_shared_key: shared_key,
            participants: vec![ParticipantShares {
                pubkey: attacker.public_key().into(),
                share_indices: vec![oversized_share_index()],
            }],
        };
        let init_ev = forged_init.to_channel_creation_event().unwrap();
        let forged_outer = send_backdated(&attacker_client, &channel_keys, &init_ev).await;

        let victim = Keys::generate();
        let victim_client = Client::builder().build();
        victim_client.add_relay(&url).await.unwrap();
        victim_client.connect().await;
        let mut notifications = victim_client.notifications();

        let (tx, mut rx) = mpsc::channel(64);
        let handle = ChannelClient::new(key_context, None)
            .run(
                victim_client,
                MpscSink(tx),
                test_identity(&victim, "victim"),
            )
            .await
            .unwrap();

        // The member handles the forged creation event before this sentinel chat. Seeing the
        // sentinel shows the event loop stayed alive.
        wait_for_outer(&mut notifications, forged_outer).await;
        let sentinel = ChannelMessageDraft::text("still alive", vec![])
            .prepare(&attacker)
            .await
            .unwrap();
        let sentinel_id: EventId = sentinel.id.into();
        let out = send_prepared_message(&attacker_client, &channel_keys, sentinel, None)
            .await
            .unwrap();
        assert!(!out.success.is_empty());

        let mut saw_sentinel = false;
        let mut saw_channel_state = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_sentinel {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, rx.recv()).await {
                Ok(Some(ChannelEvent::ChannelState { .. })) => saw_channel_state = true,
                Ok(Some(ChannelEvent::ChatMessage { message_id, .. }))
                    if message_id == sentinel_id =>
                {
                    saw_sentinel = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(
            saw_sentinel,
            "ChannelClient task must stay alive after forged oversized share index"
        );
        assert!(handle.runner_handle.creation_event().is_none());
        assert!(
            !saw_channel_state,
            "forged creation event with oversized share index must not emit ChannelState"
        );
    }

    #[tokio::test]
    async fn forged_creation_event_with_mismatched_key_context_is_dropped() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;

        let real_key = test_shared_key(0x52, 2);
        let wrong_key = test_shared_key(0x53, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let channel_keys =
            ChannelKeys::from_access_structure_id(&key_context.access_structure_id());

        let attacker = Keys::generate();
        let attacker_client = Client::builder().build();
        attacker_client.add_relay(&url).await.unwrap();
        attacker_client.connect().await;

        let forged_init = ChannelInitData {
            key_name: "wrong-wallet".into(),
            purpose: KeyPurpose::Test,
            root_shared_key: wrong_key,
            participants: vec![ParticipantShares {
                pubkey: attacker.public_key().into(),
                share_indices: vec![ShareIndex::from(core::num::NonZeroU32::new(1).unwrap())],
            }],
        };
        let init_ev = forged_init.to_channel_creation_event().unwrap();
        let forged_outer = send_backdated(&attacker_client, &channel_keys, &init_ev).await;

        let victim = Keys::generate();
        let victim_client = Client::builder().build();
        victim_client.add_relay(&url).await.unwrap();
        victim_client.connect().await;
        let mut notifications = victim_client.notifications();

        let (tx, mut rx) = mpsc::channel(64);
        let handle = ChannelClient::new(key_context, None)
            .run(
                victim_client,
                MpscSink(tx),
                test_identity(&victim, "victim"),
            )
            .await
            .unwrap();

        wait_for_outer(&mut notifications, forged_outer).await;
        let sentinel = ChannelMessageDraft::text("after wrong init", vec![])
            .prepare(&attacker)
            .await
            .unwrap();
        let sentinel_id: EventId = sentinel.id.into();
        let out = send_prepared_message(&attacker_client, &channel_keys, sentinel, None)
            .await
            .unwrap();
        assert!(!out.success.is_empty());

        let mut saw_sentinel = false;
        let mut saw_channel_state = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_sentinel {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, rx.recv()).await {
                Ok(Some(ChannelEvent::ChannelState { .. })) => saw_channel_state = true,
                Ok(Some(ChannelEvent::ChatMessage { message_id, .. }))
                    if message_id == sentinel_id =>
                {
                    saw_sentinel = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(saw_sentinel);
        assert!(handle.runner_handle.creation_event().is_none());
        assert!(
            !saw_channel_state,
            "creation event with mismatched access_structure_id must be dropped"
        );
    }

    /// The init data the runner behind `handle` kept from its creation event.
    fn kept_init_data(handle: &ChannelHandle) -> ChannelInitData {
        crate::channel_runner::decode_bincode(&handle.runner_handle.creation_event().unwrap())
            .unwrap()
    }

    async fn wait_for_channel_state(
        rx: &mut mpsc::Receiver<ChannelEvent>,
        who: &str,
    ) -> Vec<ChannelParticipant> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(ChannelEvent::ChannelState { participants, .. }) => break participants,
                    Some(_) => {}
                    None => panic!("{who} channel closed"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{who} never saw a channel state"))
    }

    /// A member, a creation event posted by someone else first, and the real init data.
    struct ForgedChannel {
        relay: MockRelay,
        key_context: KeyContext,
        real_init: ChannelInitData,
        member: Keys,
        forged_outer: nostr_sdk::EventId,
    }

    impl ForgedChannel {
        /// Posts a creation event for `forged_root_key` with a stranger as its only member and
        /// a different wallet name.
        async fn new(seed: u64, forged_root_key: impl FnOnce(SharedKey) -> SharedKey) -> Self {
            let relay = MockRelay::run().await.unwrap();
            let real_key = test_shared_key(seed, 2);
            let key_context = key_context_from(&real_key, KeyPurpose::Test);
            let channel_keys =
                ChannelKeys::from_access_structure_id(&key_context.access_structure_id());
            let member = Keys::generate();
            let index = |i| ShareIndex::from(core::num::NonZeroU32::new(i).unwrap());
            let forged_init = ChannelInitData {
                key_name: "forged".into(),
                purpose: KeyPurpose::Test,
                root_shared_key: forged_root_key(real_key.clone()),
                participants: vec![ParticipantShares {
                    pubkey: Keys::generate().public_key().into(),
                    share_indices: vec![index(2)],
                }],
            };
            let attacker_client = Self::connect(&relay).await;
            let forged_outer = send_backdated(
                &attacker_client,
                &channel_keys,
                &forged_init.to_channel_creation_event().unwrap(),
            )
            .await;
            let real_init = ChannelInitData {
                key_name: "real".into(),
                purpose: KeyPurpose::Test,
                root_shared_key: real_key,
                participants: vec![ParticipantShares {
                    pubkey: member.public_key().into(),
                    share_indices: vec![index(1)],
                }],
            };
            Self {
                relay,
                key_context,
                real_init,
                member,
                forged_outer,
            }
        }

        async fn connect(relay: &MockRelay) -> Client {
            let client = Client::builder().build();
            client.add_relay(relay.url().await).await.unwrap();
            client.connect().await;
            client
        }

        /// Starts a channel client that has received the forged creation event.
        async fn start(
            &self,
            who: &str,
            init: Option<ChannelInitData>,
        ) -> (ChannelHandle, mpsc::Receiver<ChannelEvent>) {
            let (tx, rx) = mpsc::channel(64);
            let client = Self::connect(&self.relay).await;
            let mut notifications = client.notifications();
            let handle = ChannelClient::new(self.key_context.clone(), init)
                .run(client, MpscSink(tx), test_identity(&Keys::generate(), who))
                .await
                .unwrap();
            wait_for_outer(&mut notifications, self.forged_outer).await;
            (handle, rx)
        }

        fn assert_real(&self, handle: &ChannelHandle, state: &[ChannelParticipant]) {
            assert_eq!(state.len(), 1);
            assert_eq!(
                state[0].pubkey,
                crate::PublicKey::from(self.member.public_key())
            );
            assert_eq!(kept_init_data(handle).key_name, "real");
        }
    }

    #[tokio::test]
    async fn forged_creation_event_for_another_key_cannot_shadow_the_real_one() {
        let channel = ForgedChannel::new(0x54, |_| test_shared_key(0x55, 2)).await;
        // The joiner handles the forged creation event before the real one exists.
        let (joiner, mut joiner_rx) = channel.start("joiner", None).await;
        let (creator, mut creator_rx) = channel
            .start("creator", Some(channel.real_init.clone()))
            .await;
        let state = wait_for_channel_state(&mut creator_rx, "creator").await;
        channel.assert_real(&creator, &state);
        let state = wait_for_channel_state(&mut joiner_rx, "joiner").await;
        channel.assert_real(&joiner, &state);
    }

    /// A joiner still keeps the oldest creation event for the key, since only a signed
    /// creation event on the wire would tell the forged one apart.
    #[tokio::test]
    async fn creator_keeps_its_own_creation_event_over_a_same_key_forgery() {
        let channel = ForgedChannel::new(0x56, |real_key| real_key).await;
        let (creator, mut rx) = channel
            .start("creator", Some(channel.real_init.clone()))
            .await;
        let state = wait_for_channel_state(&mut rx, "creator").await;
        channel.assert_real(&creator, &state);
    }

    fn index(i: u32) -> ShareIndex {
        ShareIndex::from(core::num::NonZeroU32::new(i).unwrap())
    }

    fn owners(one: &Keys, two: &Keys) -> Vec<ParticipantShares> {
        vec![
            ParticipantShares {
                pubkey: one.public_key().into(),
                share_indices: vec![index(1)],
            },
            ParticipantShares {
                pubkey: two.public_key().into(),
                share_indices: vec![index(2)],
            },
        ]
    }

    #[test]
    fn creation_event_with_a_duplicate_index_or_pubkey_is_refused() {
        let real_key = test_shared_key(0x58, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let (alice, bob) = (Keys::generate(), Keys::generate());
        let event = |participants: Vec<ParticipantShares>| {
            ChannelInitData {
                key_name: "wallet".into(),
                purpose: KeyPurpose::Test,
                root_shared_key: real_key.clone(),
                participants,
            }
            .to_channel_creation_event()
            .unwrap()
        };
        assert!(init_participants(&event(owners(&alice, &bob)), &key_context).is_some());

        let mut shared_index = owners(&alice, &bob);
        shared_index[1].share_indices = vec![index(1)];
        assert!(init_participants(&event(shared_index), &key_context).is_none());

        let mut shared_pubkey = owners(&alice, &bob);
        shared_pubkey[1].pubkey = alice.public_key().into();
        assert!(init_participants(&event(shared_pubkey), &key_context).is_none());

        let mut index_twice = owners(&alice, &bob);
        index_twice[0].share_indices = vec![index(3), index(3)];
        assert!(init_participants(&event(index_twice), &key_context).is_none());
    }

    #[tokio::test]
    async fn member_ignores_creation_event_that_reassigns_a_known_share() {
        let relay = MockRelay::run().await.unwrap();
        let real_key = test_shared_key(0x59, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let channel_keys =
            ChannelKeys::from_access_structure_id(&key_context.access_structure_id());
        let (alice, bob, mallory) = (Keys::generate(), Keys::generate(), Keys::generate());
        let init = |name: &str, two: &Keys| ChannelInitData {
            key_name: name.into(),
            purpose: KeyPurpose::Test,
            root_shared_key: real_key.clone(),
            participants: owners(&alice, two),
        };
        // Mallory's backdated creation event gives index 2 to Mallory.
        let attacker = ForgedChannel::connect(&relay).await;
        let forged_outer = send_backdated(
            &attacker,
            &channel_keys,
            &init("forged", &mallory)
                .to_channel_creation_event()
                .unwrap(),
        )
        .await;

        // The member saved {1: alice, 2: bob} from the keygen it took part in.
        let (tx, mut rx) = mpsc::channel(64);
        let client = ForgedChannel::connect(&relay).await;
        let mut notifications = client.notifications();
        let member = ChannelClient::new(key_context.clone(), None)
            .with_share_owners(owners(&alice, &bob))
            .run(
                client,
                MpscSink(tx),
                test_identity(&Keys::generate(), "member"),
            )
            .await
            .unwrap();
        wait_for_outer(&mut notifications, forged_outer).await;

        let (creator_tx, _creator_rx) = mpsc::channel(64);
        let _creator = ChannelClient::new(key_context, Some(init("real", &bob)))
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(creator_tx),
                test_identity(&alice, "alice"),
            )
            .await
            .unwrap();
        let state = wait_for_channel_state(&mut rx, "member").await;
        let bob_pk: crate::PublicKey = bob.public_key().into();
        assert!(state
            .iter()
            .any(|p| p.pubkey == bob_pk && p.share_indices == [2]));
        assert_eq!(kept_init_data(&member).key_name, "real");
    }

    #[tokio::test]
    async fn channel_state_carries_the_accepted_creation_event_id() {
        let channel = ForgedChannel::new(0x5a, |_| test_shared_key(0x5b, 2)).await;
        let (creator, mut rx) = channel
            .start("creator", Some(channel.real_init.clone()))
            .await;
        let creation_event_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(ChannelEvent::ChannelState {
                    creation_event_id, ..
                }) = rx.recv().await
                {
                    break creation_event_id;
                }
            }
        })
        .await
        .unwrap();
        let kept = creator.runner_handle.creation_event().unwrap();
        assert_eq!(creation_event_id, EventId::from(kept.id));
    }

    async fn wait_for_state(
        rx: &mut mpsc::Receiver<ChannelEvent>,
    ) -> (EventId, Vec<ChannelParticipant>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(ChannelEvent::ChannelState {
                    creation_event_id,
                    participants,
                }) = rx.recv().await
                {
                    break (creation_event_id, participants);
                }
            }
        })
        .await
        .expect("a channel state arrives")
    }

    #[tokio::test]
    async fn an_offer_before_the_creation_event_waits_for_its_owners() {
        let relay = MockRelay::run().await.unwrap();
        let real_key = test_shared_key(0x5c, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let (alice, bob, mallory) = (Keys::generate(), Keys::generate(), Keys::generate());
        let init = ChannelInitData {
            key_name: "wallet".into(),
            purpose: KeyPurpose::Test,
            root_shared_key: real_key,
            participants: owners(&alice, &bob),
        };

        // Mallory asks to sign and offers Bob's share before the channel has a creation event.
        let (mallory_tx, _mallory_rx) = mpsc::channel(64);
        let mallory_handle = ChannelClient::new(key_context.clone(), None)
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(mallory_tx),
                test_identity(&mallory, "mallory"),
            )
            .await
            .unwrap();
        let request = mallory_handle
            .send_sign_request(
                &mallory,
                WireSignTask::Test {
                    message: "early".into(),
                },
                "early".into(),
            )
            .await
            .unwrap();
        let offer = mallory_handle
            .send_sign_offer(
                &mallory,
                request,
                vec![ParticipantBinonces {
                    share_index: index(2),
                    binonces: vec![frostsnap_core::schnorr_fun::binonce::Nonce([
                        Point::generator(),
                        Point::generator(),
                    ])],
                }],
            )
            .await
            .unwrap();
        // The creation event comes a second later, so a replay takes Mallory's events first.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let (alice_tx, mut alice_rx) = mpsc::channel(64);
        let _alice = ChannelClient::new(key_context.clone(), Some(init))
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(alice_tx),
                test_identity(&alice, "alice"),
            )
            .await
            .unwrap();
        wait_for_state(&mut alice_rx).await;

        // Bob opens the channel and replays everything.
        let (bob_tx, mut bob_rx) = mpsc::channel(256);
        let _bob = ChannelClient::new(key_context, None)
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(bob_tx),
                test_identity(&bob, "bob"),
            )
            .await
            .unwrap();
        let verdict = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match bob_rx.recv().await {
                    Some(ChannelEvent::Signing {
                        event: SigningEvent::Offer { event_id, .. },
                        ..
                    }) if event_id == offer => break "accepted",
                    Some(ChannelEvent::Signing {
                        event: SigningEvent::Rejected { event_id, .. },
                        ..
                    }) if event_id == offer => break "rejected",
                    Some(_) => {}
                    None => panic!("bob's channel closed"),
                }
            }
        })
        .await
        .expect("bob handles Mallory's offer");
        assert_eq!(verdict, "rejected");
    }

    #[tokio::test]
    async fn a_member_with_a_pinned_creation_event_ignores_a_forgery_that_adds_a_share() {
        let relay = MockRelay::run().await.unwrap();
        let real_key = test_shared_key(0x5d, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let channel_keys =
            ChannelKeys::from_access_structure_id(&key_context.access_structure_id());
        let (alice, bob, mallory) = (Keys::generate(), Keys::generate(), Keys::generate());
        let init = ChannelInitData {
            key_name: "wallet".into(),
            purpose: KeyPurpose::Test,
            root_shared_key: real_key,
            participants: owners(&alice, &bob),
        };
        let (alice_tx, mut alice_rx) = mpsc::channel(64);
        let _alice = ChannelClient::new(key_context.clone(), Some(init.clone()))
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(alice_tx),
                test_identity(&alice, "alice"),
            )
            .await
            .unwrap();
        let (real_id, _) = wait_for_state(&mut alice_rx).await;

        // Mallory's older creation event agrees with every saved owner and adds a share.
        let mut forged = init;
        forged.participants.push(ParticipantShares {
            pubkey: mallory.public_key().into(),
            share_indices: vec![index(3)],
        });
        let forged_outer = send_backdated(
            &ForgedChannel::connect(&relay).await,
            &channel_keys,
            &forged.to_channel_creation_event().unwrap(),
        )
        .await;

        let (tx, mut rx) = mpsc::channel(64);
        let client = ForgedChannel::connect(&relay).await;
        let mut notifications = client.notifications();
        let _bob = ChannelClient::new(key_context, None)
            .with_share_owners(owners(&alice, &bob))
            .with_creation_event_id(real_id)
            .run(client, MpscSink(tx), test_identity(&bob, "bob"))
            .await
            .unwrap();
        wait_for_outer(&mut notifications, forged_outer).await;
        let (seen_id, participants) = wait_for_state(&mut rx).await;
        assert_eq!(seen_id, real_id);
        assert_eq!(participants.len(), 2);
    }

    #[tokio::test]
    async fn init_data_naming_a_share_twice_is_refused_before_publishing() {
        let relay = MockRelay::run().await.unwrap();
        let real_key = test_shared_key(0x5e, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let (alice, bob) = (Keys::generate(), Keys::generate());
        let mut participants = owners(&alice, &bob);
        participants[1].share_indices = vec![index(1)];
        let init = ChannelInitData {
            key_name: "wallet".into(),
            purpose: KeyPurpose::Test,
            root_shared_key: real_key,
            participants,
        };
        let (tx, _rx) = mpsc::channel(64);
        let result = ChannelClient::new(key_context, Some(init))
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(tx),
                test_identity(&alice, "alice"),
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn two_creators_whose_names_differ_keep_one_creation_event() {
        let relay = MockRelay::run().await.unwrap();
        let real_key = test_shared_key(0x5f, 2);
        let key_context = key_context_from(&real_key, KeyPurpose::Test);
        let (alice, bob) = (Keys::generate(), Keys::generate());
        let init = |name: &str| ChannelInitData {
            key_name: name.into(),
            purpose: KeyPurpose::Test,
            root_shared_key: real_key.clone(),
            participants: owners(&alice, &bob),
        };
        let (alice_tx, mut alice_rx) = mpsc::channel(64);
        let _alice = ChannelClient::new(key_context.clone(), Some(init("Alice's name")))
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(alice_tx),
                test_identity(&alice, "alice"),
            )
            .await
            .unwrap();
        let (alice_id, _) = wait_for_state(&mut alice_rx).await;
        let (bob_tx, mut bob_rx) = mpsc::channel(64);
        let _bob = ChannelClient::new(key_context, Some(init("Bob's name")))
            .run(
                ForgedChannel::connect(&relay).await,
                MpscSink(bob_tx),
                test_identity(&bob, "bob"),
            )
            .await
            .unwrap();
        let (bob_id, _) = wait_for_state(&mut bob_rx).await;
        assert_eq!(bob_id, alice_id, "Bob takes Alice's creation event");
    }
}
