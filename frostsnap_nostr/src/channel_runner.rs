use crate::channel::ChannelKeys;
use crate::{EventId, PublicKey};
use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use nostr_sdk::{
    nips::nip44::v2::{self, ConversationKey},
    pool::Output,
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, Metadata, RelayPoolNotification,
    RelayUrl, SingleLetterTag, SubscriptionId, SyncOptions, Tag, TagKind, Timestamp,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

const PROFILE_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Without a limit bincode allocates whatever length a payload claims before reading it. A peer on
/// another app version whose wire types differ can make us read arbitrary bytes as a length and
/// abort the app. The limit counts decoded size, which can exceed the 64 KiB NIP-44 plaintext, so
/// it leaves plenty of headroom.
pub(crate) const BINCODE_CONFIG: bincode::config::Configuration<
    bincode::config::LittleEndian,
    bincode::config::Varint,
    bincode::config::Limit<{ 1 << 20 }>,
> = bincode::config::standard().with_limit::<{ 1 << 20 }>();

// =============================================================================
// Event metadata
// =============================================================================

/// The inner event fields that downstream decoders (e.g. the signing tree)
/// need alongside the decoded payload. `timestamp` is the author-set
/// `created_at`. Extracting this once at the decode boundary avoids passing
/// the full `nostr_sdk::Event` into layers that only care about identity,
/// author, and time.
#[derive(Debug, Clone)]
pub(crate) struct EventMeta {
    pub event_id: EventId,
    pub author: PublicKey,
    pub timestamp: u64,
}

impl EventMeta {
    pub fn from_event(event: &Event) -> Self {
        Self {
            event_id: event.id.into(),
            author: event.pubkey.into(),
            timestamp: event.created_at.as_secs(),
        }
    }
}

// =============================================================================
// Nostr profile (NIP-01 kind 0 metadata)
// =============================================================================

/// Nostr profile metadata (NIP-01 kind 0 event content). Lives with the
/// channel runner because it's the runner that fetches and caches profiles
/// as it sees author pubkeys go past.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NostrProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<PublicKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nip05: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
}

impl NostrProfile {
    pub fn from_metadata(pubkey: PublicKey, metadata: Metadata) -> Self {
        Self {
            pubkey: Some(pubkey),
            name: metadata.name,
            display_name: metadata.display_name,
            about: metadata.about,
            picture: metadata.picture,
            banner: metadata.banner,
            nip05: metadata.nip05,
            website: metadata.website,
        }
    }
}

/// How a member's profile arrived in `ChannelState.members`. Tracks
/// the precedence rule: in-channel publications win over external
/// public kind-0 fetches once they exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileSource {
    /// Decrypted from an in-channel `Kind::Metadata` event.
    InChannel,
    /// Fetched via the channel runner's `spawn_profile_fetch` path
    /// (cache → relay).
    External,
}

/// Runner-internal wrapper around a member's `NostrProfile` that
/// carries source / ordering metadata not part of the wire profile.
#[derive(Debug, Clone)]
pub(crate) struct MemberSlot {
    pub profile: NostrProfile,
    pub source: ProfileSource,
    /// Set only when `source == InChannel`: the `created_at` of the
    /// inner metadata event the profile came from. Used for the
    /// strict-greater-wins fold rule during cache replay.
    pub inchannel_created_at: Option<u64>,
}

// =============================================================================
// Shared state
// =============================================================================

#[derive(Debug, Default)]
pub(crate) struct ChannelState {
    pub members: HashMap<PublicKey, Option<MemberSlot>>,
    pub creation_event: Option<Event>,
}

// =============================================================================
// Send outcome
// =============================================================================

/// Result of a successful `ChannelRunnerHandle::dispatch`: the inner
/// event id (what peers see after decryption, used by protocols for
/// e-tag references) plus per-relay publish outcome from the nostr-sdk
/// `Output<EventId>`. Callers decide what to do with `relay_failed`;
/// `any_relay_success` is the minimum bar for a useful publish.
#[derive(Debug, Clone)]
pub struct SendOutcome {
    pub inner_event_id: EventId,
    pub relay_success: HashSet<RelayUrl>,
    pub relay_failed: HashMap<RelayUrl, String>,
}

impl SendOutcome {
    pub fn any_relay_success(&self) -> bool {
        !self.relay_success.is_empty()
    }
}

// =============================================================================
// Events emitted by the runner
// =============================================================================

/// A member of the channel with their profile (`None` until either
/// an in-channel kind-0 or an external fetch produces one).
#[derive(Debug, Clone)]
pub struct GroupMember {
    pub pubkey: PublicKey,
    pub profile: Option<NostrProfile>,
}

/// Channel-infrastructure events — everything about the CHANNEL
/// (membership, profiles) rather than the app protocol running over
/// it. `Clone` and self-contained so app wrappers (keygen lobby,
/// recovery lobby, chat) forward them verbatim in a single match arm
/// and never fold them.
///
/// Block pattern: every emission carries the FULL current member
/// state (snapshotted from the runner's fold — the only fold), plus
/// a [`MembersChange`] describing what changed relative to the
/// previous emission for consumers that animate insertions/updates.
/// Downstream layers hold no member state of their own; the latest
/// event IS the state.
#[derive(Debug, Clone)]
pub enum ChannelInfraEvent {
    Members {
        members: Vec<GroupMember>,
        change: MembersChange,
    },
}

/// What changed in [`ChannelInfraEvent::Members`] relative to the
/// previous emission.
#[derive(Debug, Clone)]
pub enum MembersChange {
    /// A pubkey was seen in the channel for the first time (profile
    /// not yet known).
    MemberAdded(PublicKey),
    /// A member's profile entered or updated the runner's fold.
    ProfileUpdated(PublicKey),
}

#[derive(Debug)]
pub enum ChannelRunnerEvent {
    ChatMessage {
        message_id: EventId,
        author: PublicKey,
        content: String,
        timestamp: u64,
        reply_to: Option<EventId>,
    },
    /// Domain-specific inner event for consumers to decode. `ack` is
    /// `Some` only for events coming from a local `dispatch` — the
    /// dispatch caller awaits this oneshot, so the consumer must
    /// signal it after `process_event` has run (state updated +
    /// `Sink<T>` notified). Incoming-from-subscription events carry
    /// `ack: None`.
    AppEvent {
        inner_event: Event,
        ack: Option<oneshot::Sender<()>>,
    },
    /// Channel-infrastructure pass-through — see [`ChannelInfraEvent`].
    Channel(ChannelInfraEvent),
    CreationEventReceived,
}

// =============================================================================
// Internal command sent through `cmd_tx` to the runner's background task.
// =============================================================================

enum RunnerCmd {
    /// Publish an already-prepared inner event. On ≥1 relay success,
    /// apply locally through the same path as incoming events (carrying
    /// an ack oneshot) and signal `done` with `Ok(SendOutcome)`. On
    /// zero relay success or publish error, signal `done` with `Err`
    /// and DO NOT apply locally.
    Dispatch {
        inner_event: Event,
        done: oneshot::Sender<Result<SendOutcome>>,
    },
    /// Publish without applying locally. The relay echo is filtered out,
    /// so this session never applies it; it comes back only through the
    /// cache replay on the next start. Used by consumers that manage their
    /// own optimistic local state (e.g. chat's `Pending` → `Sent`
    /// status flow, where the local insert happens synchronously in
    /// the consumer before the publish begins).
    Publish {
        inner_event: Event,
        done: oneshot::Sender<Result<SendOutcome>>,
    },
}

// =============================================================================
// Runner
// =============================================================================

pub struct ChannelRunner {
    channel_keys: ChannelKeys,
    state: Arc<Mutex<ChannelState>>,
    /// Optional inner event to publish as channel creation if not already present
    init_event: Option<Event>,
    /// Duration after which outer events should be marked for expiry
    /// via NIP-40. None means no expiration tag — relays keep events
    /// per their own retention policy. `Some(d)` tags every published
    /// outer event with `expiration = now() + d`. Intended for
    /// short-lived coordination channels (keygen lobby, keygen protocol
    /// subchannel) where stale events are useless after the round.
    message_expiration: Option<Duration>,
    /// Signing keys + optional publish-profile policy. Set by exactly
    /// one of [`ChannelRunner::with_identity`] (user-facing channels)
    /// or [`ChannelRunner::with_ephemeral_signing_keys`] (keygen
    /// subchannels). [`ChannelRunner::run`] panics if neither was
    /// called — caller-bug guard, not a user-reachable path.
    signing: Option<SigningConfig>,
    creation: CreationRules,
}

/// Decides whether an inner `ChannelCreation` event is the channel's real one.
type CreationCheck = Arc<dyn Fn(&Event) -> bool + Send + Sync>;

/// How the runner treats `ChannelCreation` events.
#[derive(Clone, Default)]
struct CreationRules {
    /// Set by [`ChannelRunner::signing_channel`].
    throwaway_author: bool,
    /// Set by [`ChannelRunner::with_creation_check`].
    check: Option<CreationCheck>,
}

impl CreationRules {
    fn accepts(&self, inner: &Event) -> bool {
        inner.kind == Kind::ChannelCreation && self.check.as_ref().is_none_or(|check| check(inner))
    }
}

pub(crate) struct SigningConfig {
    pub keys: Keys,
    pub pubkey: crate::PublicKey,
    /// `Some` triggers the publish-after-fold check with this
    /// profile (pubkey field normalised to the signing pubkey so
    /// equality against fold-observed profiles is structural).
    /// `None` skips publishing entirely (ephemeral protocol keys).
    pub publish_profile: Option<NostrProfile>,
}

impl ChannelRunner {
    pub fn new(channel_keys: ChannelKeys) -> Self {
        Self {
            channel_keys,
            state: Arc::new(Mutex::new(ChannelState::default())),
            init_event: None,
            message_expiration: None,
            signing: None,
            creation: CreationRules::default(),
        }
    }

    /// Marks a signing channel. Its creation event is signed by a throwaway key, so the runner
    /// doesn't count that key as a member. A lobby's creation event is signed by the host, who
    /// is a member.
    pub fn signing_channel(mut self) -> Self {
        self.creation.throwaway_author = true;
        self
    }

    /// Accepts only the creation events that pass `check`. Anyone who can derive a channel's
    /// keys can post a creation event, and the runner keeps the oldest one it accepts, so a
    /// channel whose creation content can be checked should check it here. A forged one could
    /// otherwise shadow the real one for good.
    pub fn with_creation_check(
        mut self,
        check: impl Fn(&Event) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.creation.check = Some(Arc::new(check));
        self
    }

    /// Set the inner channel creation event to publish if one doesn't already
    /// exist on relays. The caller builds the domain-specific init event; the
    /// runner handles lookup, encryption, and wrapping.
    pub fn with_init_event(mut self, init_event: Event) -> Self {
        self.init_event = Some(init_event);
        self
    }

    /// Tag every outer event with NIP-40 expiration `now() + duration`
    /// so cooperating relays can drop them after the round. Not
    /// enforced — relays may ignore the tag — but it signals intent.
    pub fn with_message_expiration(mut self, duration: Duration) -> Self {
        self.message_expiration = Some(duration);
        self
    }

    /// User-facing channels: chat, keygen lobby, remote signing,
    /// recovery lobby. Parses nsec once here — if the stored bech32
    /// is corrupt, this fails and the whole channel spin-up bails
    /// early. Captures `identity.in_channel_profile()` with its
    /// pubkey field normalised for structural equality against the
    /// fold-observed profile at publish-check time.
    pub fn with_identity(mut self, identity: crate::NostrIdentity) -> Result<Self> {
        let keys = identity.keys()?;
        let pubkey = identity.public_key()?;
        let publish_profile = identity.in_channel_profile().map(|mut p| {
            p.pubkey = Some(pubkey);
            p
        });
        self.signing = Some(SigningConfig {
            keys,
            pubkey,
            publish_profile,
        });
        Ok(self)
    }

    /// Internal-only: keygen protocol subchannels sign with an
    /// ephemeral protocol Keys and must not publish any user
    /// profile. `pub(crate)` so downstream crates can't accidentally
    /// reach for it — Dart-side construction always goes through
    /// [`ChannelRunner::with_identity`].
    pub(crate) fn with_ephemeral_signing_keys(mut self, keys: Keys) -> Self {
        let pubkey = keys.public_key().into();
        self.signing = Some(SigningConfig {
            keys,
            pubkey,
            publish_profile: None,
        });
        self
    }

    pub async fn fetch_init_event(&self, client: &Client) -> Result<Option<Event>> {
        let channel_id_hex = self.channel_keys.channel_id_hex();
        let conversation_key = ConversationKey::new(self.channel_keys.shared_secret);
        fetch_init_event_with_key(client, &channel_id_hex, &conversation_key, &self.creation).await
    }

    /// The consumer of the returned receiver must not await the runner
    /// (`dispatch`, `publish_*`) from the loop that drains it: the runner
    /// waits on that loop to apply dispatched events and to make room in
    /// the queue.
    pub async fn run(
        mut self,
        client: Client,
    ) -> Result<(ChannelRunnerHandle, mpsc::Receiver<ChannelRunnerEvent>)> {
        let signing = self.signing.take().expect(
            "ChannelRunner::run called before with_identity or with_ephemeral_signing_keys",
        );
        let channel_id_hex = self.channel_keys.channel_id_hex();
        let conversation_key = ConversationKey::new(self.channel_keys.shared_secret);

        let filter = Filter::new()
            .custom_tag(
                SingleLetterTag::lowercase(Alphabet::H),
                channel_id_hex.clone(),
            )
            .kind(Kind::Custom(4));

        let message_expiration = self.message_expiration;
        let creation = self.creation.clone();

        let (event_tx, event_rx) = mpsc::channel::<ChannelRunnerEvent>(64);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<RunnerCmd>(32);
        let (profile_tx, mut profile_rx) = mpsc::channel::<(PublicKey, NostrProfile)>(32);
        // Shutdown signal held by every `ChannelRunnerHandle` clone.
        // Explicit `shutdown()` flips it; last handle-clone drop closes
        // the channel (Err on `changed()`) — either path breaks the
        // runner's select loop.
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        // Step 1: Load cached events from the local database so the UI
        // shows history even without internet. The runner task replays them.
        let mut initial_events = client.database().query(filter.clone()).await?;
        tracing::debug!(count = initial_events.len(), "loaded cached events");

        // Step 2: Subscribe for live events from relays BEFORE any init-event
        // pre-fetch so newly arriving events aren't missed between pre-fetch
        // and subscription setup. The receiver comes first so it sees
        // everything the subscription delivers. It isn't drained during the
        // replay and can lag on a busy channel; the sync/backfill pass picks
        // up anything it dropped.
        let mut notifications = client.notifications();
        let channel_sub_id: SubscriptionId = client.subscribe(filter.clone(), None).await?.val;

        // Step 3: Check for / publish the channel creation event. Any outer
        // events fetched from relays here are merged into `initial_events` so
        // nostr-sdk's default Tracker-only database (which marks fetched IDs
        // seen without retaining bodies) does not cause pre-existing relay
        // events to be silently dropped by the subscription.
        let mut published_init_event = None;
        if let Some(init_event) = &self.init_event {
            let has_cached_init =
                find_creation_event(&initial_events, &conversation_key, &creation).is_some();
            if !has_cached_init {
                let has_relay_init = match client
                    .fetch_events(filter.clone(), Duration::from_secs(10))
                    .await
                {
                    Ok(fetched) => {
                        let found =
                            find_creation_event(&fetched, &conversation_key, &creation).is_some();
                        initial_events = initial_events.merge(fetched);
                        found
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to fetch channel init");
                        false
                    }
                };

                if !has_relay_init {
                    match send_prepared_message(
                        &client,
                        &self.channel_keys,
                        init_event.clone(),
                        expiration_from(message_expiration),
                    )
                    .await
                    {
                        Ok(output) if !output.success.is_empty() => {
                            published_init_event = Some((output.val, init_event.clone()));
                        }
                        Ok(output) => {
                            tracing::warn!("no relay accepted channel init: {:?}", output.failed,);
                        }
                        Err(e) => tracing::warn!(error = %e, "failed to publish channel init"),
                    }
                }
            }
        }

        let channel_keys = self.channel_keys.clone();
        let state = self.state.clone();

        // Step 4: Sync with relays in background. Sync-discovered events don't
        // arrive through our subscription (sync uses its own ephemeral
        // subscription). On nostr-sdk's default Tracker-only database
        // (`events: false`), both `sync` and any prior `fetch_init_event` mark
        // event IDs seen without retaining bodies, causing `subscribe` to drop
        // them while `database().query()` returns empty. When the DB query is
        // still empty after `sync`, backfill via `fetch_events` so every event
        // `sync` (or an earlier probe) marked seen is delivered with its body.
        let (sync_done_tx, mut sync_done_rx) =
            mpsc::channel::<Option<nostr_sdk::prelude::Events>>(1);
        {
            let sync_client = client.clone();
            let sync_filter = filter;
            tokio::spawn(async move {
                let sync_opts = SyncOptions::default();
                if let Err(e) = sync_client.sync(sync_filter.clone(), &sync_opts).await {
                    tracing::warn!(error = %e, "background sync failed");
                }
                let db_empty = sync_client
                    .database()
                    .query(sync_filter.clone())
                    .await
                    .is_ok_and(|events| events.is_empty());
                let fetched = if db_empty {
                    match sync_client
                        .fetch_events(sync_filter, Duration::from_secs(10))
                        .await
                    {
                        Ok(events) => Some(events),
                        Err(e) => {
                            tracing::warn!(error = %e, "background backfill fetch failed");
                            None
                        }
                    }
                } else {
                    None
                };
                let _ = sync_done_tx.send(fetched).await;
            });
        }

        let mut shutdown_rx_task = shutdown_rx.clone();
        let (replayed_tx, replayed_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            // Replay here, not in `run`: the consumer only gets
            // `event_rx` once `run` returns, so a replay longer than the
            // queue would block there forever. Live events wait in
            // `notifications` until the replay is done.
            let mut seen_ids = HashSet::<nostr_sdk::EventId>::new();
            let mut seen_inner_ids = HashSet::<nostr_sdk::EventId>::new();
            if let Some((outer_event_id, inner_event)) = published_init_event {
                seen_ids.insert(outer_event_id);
                process_inner_event_once(
                    &inner_event,
                    &mut seen_inner_ids,
                    &state,
                    &client,
                    &profile_tx,
                    &event_tx,
                    None,
                    &creation,
                )
                .await;
            }
            // Oldest first so events are processed in order
            for event in initial_events.to_vec().into_iter().rev() {
                if !seen_ids.insert(event.id) {
                    continue;
                }
                if let Ok(inner) = decrypt_inner_event(&event, &conversation_key) {
                    process_inner_event_once(
                        &inner,
                        &mut seen_inner_ids,
                        &state,
                        &client,
                        &profile_tx,
                        &event_tx,
                        None,
                        &creation,
                    )
                    .await;
                }
            }
            let _ = replayed_tx.send(());

            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx_task.changed() => {
                        // shutdown() (or Drop) was called on a handle —
                        // exit cleanly.
                        break;
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(RunnerCmd::Publish { inner_event, done }) => {
                                let raw_inner_id = inner_event.id;
                                let inner_event_id: EventId = raw_inner_id.into();
                                let send_result = send_prepared_message(
                                    &client,
                                    &channel_keys,
                                    inner_event,
                                    expiration_from(message_expiration),
                                ).await;
                                match send_result {
                                    Err(e) => {
                                        let _ = done.send(Err(e));
                                    }
                                    Ok(output) => {
                                        // Only mark seen once at least one relay
                                        // accepted the event, so a failed publish
                                        // does not suppress later retries or
                                        // deliveries. Record both outer and inner
                                        // IDs so a peer cannot re-wrap our inner
                                        // event in a new outer envelope and have
                                        // it re-delivered to us.
                                        if !output.success.is_empty() {
                                            seen_ids.insert(output.val);
                                            seen_inner_ids.insert(raw_inner_id);
                                        }
                                        let _ = done.send(Ok(SendOutcome {
                                            inner_event_id,
                                            relay_success: output.success,
                                            relay_failed: output.failed,
                                        }));
                                    }
                                }
                            }
                            Some(RunnerCmd::Dispatch { inner_event, done }) => {
                                // Inner id is known up-front (the event is
                                // already signed by the user keys before
                                // arriving here). Surface this — not the
                                // outer id — to callers that build protocol
                                // references (e.g. keygen's StartKeygen
                                // e-tags point at Register events' inner ids).
                                let inner_event_id: EventId = inner_event.id.into();
                                let send_result = send_prepared_message(
                                    &client,
                                    &channel_keys,
                                    inner_event.clone(),
                                    expiration_from(message_expiration),
                                ).await;

                                match send_result {
                                    Err(e) => {
                                        let _ = done.send(Err(e));
                                    }
                                    Ok(output) if output.success.is_empty() => {
                                        let failed = output.failed.clone();
                                        let _ = done.send(Err(anyhow!(
                                            "no relay accepted the event: {:?}",
                                            failed
                                        )));
                                        // DO NOT apply locally — keeps
                                        // local state consistent with what
                                        // peers see.
                                    }
                                    Ok(output) => {
                                        seen_ids.insert(output.val);
                                        // Apply locally through the SAME
                                        // path as incoming events. Carry
                                        // an ack so the dispatch future
                                        // resolves only after the consumer
                                        // has finished processing.
                                        let (apply_tx, apply_rx) = oneshot::channel();
                                        process_inner_event_once(
                                            &inner_event,
                                            &mut seen_inner_ids,
                                            &state,
                                            &client,
                                            &profile_tx,
                                            &event_tx,
                                            Some(apply_tx),
                                            &creation,
                                        )
                                        .await;
                                        // `apply_rx` resolves when the
                                        // consumer signals the ack (or
                                        // immediately for non-AppEvent
                                        // kinds — see
                                        // `process_inner_event`). If the
                                        // consumer has been dropped we
                                        // still surface the relay outcome
                                        // — the network succeeded.
                                        let _ = apply_rx.await;
                                        let _ = done.send(Ok(SendOutcome {
                                            inner_event_id,
                                            relay_success: output.success,
                                            relay_failed: output.failed,
                                        }));
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    Some((pubkey, profile)) = profile_rx.recv() => {
                        let updated = {
                            let mut s = state.lock().unwrap();
                            // External fetches only write when the slot
                            // is empty or already External — never
                            // override an in-channel profile (precedence
                            // rule: in-channel wins).
                            match s.members.get(&pubkey) {
                                Some(Some(slot)) if slot.source == ProfileSource::InChannel => {
                                    None
                                }
                                _ => {
                                    let slot = MemberSlot {
                                        profile: profile.clone(),
                                        source: ProfileSource::External,
                                        inchannel_created_at: None,
                                    };
                                    s.members.insert(pubkey, Some(slot));
                                    Some(profile)
                                }
                            }
                        };
                        if updated.is_some() {
                            let _ = event_tx
                                .send(ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
                                    members: members_snapshot(&state),
                                    change: MembersChange::ProfileUpdated(pubkey),
                                }))
                                .await;
                        }
                    }
                    Some(backfill_events) = sync_done_rx.recv() => {
                        // Sync + backfill finished — query DB and merge any
                        // fetched backfill events for anything we missed.
                        let db_filter = Filter::new()
                            .custom_tag(
                                SingleLetterTag::lowercase(Alphabet::H),
                                channel_keys.channel_id_hex(),
                            )
                            .kind(Kind::Custom(4));
                        let merged = match (client.database().query(db_filter).await, backfill_events) {
                            (Ok(events), Some(backfill)) => Some(events.merge(backfill)),
                            (Ok(events), None) => Some(events),
                            (Err(e), backfill) => {
                                tracing::warn!(error = %e, "failed to query after sync");
                                backfill
                            }
                        };
                        if let Some(merged) = merged {
                            for event in merged.to_vec().into_iter().rev() {
                                if !seen_ids.insert(event.id) {
                                    continue;
                                }
                                if let Ok(inner) = decrypt_inner_event(&event, &conversation_key) {
                                    process_inner_event_once(
                                        &inner,
                                        &mut seen_inner_ids,
                                        &state,
                                        &client,
                                        &profile_tx,
                                        &event_tx,
                                        None,
                                        &creation,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                    notification = notifications.recv() => {
                        match notification {
                            Ok(RelayPoolNotification::Event { event, .. }) => {
                                // Match by channel filter (kind 4 + `h` tag) instead of
                                // `subscription_id == channel_sub_id`. `nostr-relay-pool`
                                // emits `RelayPoolNotification::Event` only once per event
                                // per client — tagged with whichever subscription delivered
                                // it first — so a concurrent `fetch_events` (e.g. backfill
                                // or `fetch_inner_event`) closing after EOSE would otherwise
                                // mark a live event seen under its ephemeral sub ID and
                                // cause our main subscription's copy to be suppressed.
                                if !matches_channel(&event, &channel_id_hex) {
                                    continue;
                                }
                                if !seen_ids.insert(event.id) {
                                    continue;
                                }
                                tracing::debug!(event_id = %event.id, sub = %channel_sub_id, "runner received outer event");
                                let inner = match decrypt_inner_event(&event, &conversation_key) {
                                    Ok(e) => e,
                                    Err(e) => {
                                        tracing::warn!(event_id = %event.id, error = %e, "failed to decrypt");
                                        continue;
                                    }
                                };
                                process_inner_event_once(
                                    &inner,
                                    &mut seen_inner_ids,
                                    &state,
                                    &client,
                                    &profile_tx,
                                    &event_tx,
                                    None,
                                    &creation,
                                )
                                .await;
                            }
                            Ok(RelayPoolNotification::Shutdown) => break,
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "notification error");
                            }
                        }
                    }
                }
            }
            // Unsubscribe from the relay so it stops sending events
            // we'll never process.
            client.unsubscribe(&channel_sub_id).await;
            tracing::debug!(sub = %channel_sub_id, "channel runner exited");
        });

        let handle = ChannelRunnerHandle {
            cmd_tx,
            state: self.state,
            channel_keys: self.channel_keys,
            shutdown_tx,
            signing_keys: signing.keys.clone(),
        };

        // Publish-after-fold: if this runner has an in-channel
        // profile policy, check whether the fold already reflects
        // our current profile — if not, spawn a publish. Idempotent:
        // steady state (post-own-publish echoing back into fold) is
        // O(1) no-op. The check waits for the replay, which is where
        // a previously published profile enters the fold.
        if let Some(desired) = signing.publish_profile.clone() {
            let handle = handle.clone();
            tokio::spawn(async move {
                if replayed_rx.await.is_err() {
                    return;
                }
                let signing_pubkey = signing.pubkey;
                let observed = handle
                    .state
                    .lock()
                    .unwrap()
                    .members
                    .get(&signing_pubkey)
                    .and_then(|slot_opt| slot_opt.as_ref())
                    .map(|slot| {
                        let mut p = slot.profile.clone();
                        p.pubkey = Some(signing_pubkey);
                        p
                    });
                if observed.as_ref() != Some(&desired) {
                    handle.spawn_publish_profile(desired, signing.keys.clone());
                }
            });
        }

        Ok((handle, event_rx))
    }
}

// =============================================================================
// Handle
// =============================================================================

#[derive(Clone)]
pub struct ChannelRunnerHandle {
    cmd_tx: mpsc::Sender<RunnerCmd>,
    state: Arc<Mutex<ChannelState>>,
    channel_keys: ChannelKeys,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    /// Signing keys snapshotted from the runner's `SigningConfig` at
    /// spawn time, used by send methods that don't take an explicit
    /// `Keys`, so callers needn't parse an nsec on every send.
    signing_keys: Keys,
}

#[derive(Clone, Debug)]
pub struct ChannelMessageDraft {
    kind: Kind,
    content: String,
    reply_to: Vec<EventId>,
}

impl ChannelMessageDraft {
    pub fn text(content: impl Into<String>, reply_to: Vec<EventId>) -> Self {
        Self {
            kind: Kind::ChannelMessage,
            content: content.into(),
            reply_to,
        }
    }

    pub fn app(kind: Kind, payload: &impl bincode::Encode, reply_to: Vec<EventId>) -> Result<Self> {
        let encoded = bincode::encode_to_vec(payload, BINCODE_CONFIG)?;
        Ok(Self {
            kind,
            content: BASE64.encode(&encoded),
            reply_to,
        })
    }

    pub async fn prepare(self, user_keys: &Keys) -> Result<Event> {
        let mut builder = EventBuilder::new(self.kind, self.content);
        for event_id in self.reply_to {
            builder = builder.tag(Tag::event(nostr_sdk::EventId::from(event_id)));
        }

        let inner_event = builder
            .build(user_keys.public_key())
            .sign(user_keys)
            .await?;
        Ok(inner_event)
    }
}

impl ChannelRunnerHandle {
    /// Publish a prepared inner event to relays, then — if at least
    /// one relay OK'd it — apply it locally through the same path as
    /// incoming subscription events (so consumer `Sink<T>`s fire the
    /// same way). Resolves only after both the relay OK and the
    /// consumer's processing complete. On zero relay success, returns
    /// `Err` WITHOUT applying locally.
    pub async fn dispatch_prepared(&self, prepared: Event) -> Result<SendOutcome> {
        let (done_tx, done_rx) = oneshot::channel();
        self.cmd_tx
            .send(RunnerCmd::Dispatch {
                inner_event: prepared,
                done: done_tx,
            })
            .await
            .map_err(|_| anyhow!("channel runner stopped"))?;
        done_rx
            .await
            .map_err(|_| anyhow!("channel runner dropped pending dispatch"))?
    }

    /// Convenience: build the inner event via
    /// `ChannelMessageDraft::prepare` and dispatch it.
    pub async fn dispatch(
        &self,
        user_keys: &Keys,
        draft: ChannelMessageDraft,
    ) -> Result<SendOutcome> {
        let prepared = draft.prepare(user_keys).await?;
        self.dispatch_prepared(prepared).await
    }

    /// Dispatch signed with the runner's stashed signing keys (from
    /// `with_identity` / `with_ephemeral_signing_keys`). The send methods
    /// on `ChannelHandle` / lobby handles that take no keys route through
    /// this.
    pub async fn dispatch_signed(&self, draft: ChannelMessageDraft) -> Result<SendOutcome> {
        self.dispatch(&self.signing_keys, draft).await
    }

    /// Publish signed with the runner's stashed signing keys —
    /// counterpart to [`Self::dispatch_signed`] on the publish
    /// (relays-only, no local fold) path.
    pub async fn publish_signed(&self, draft: ChannelMessageDraft) -> Result<SendOutcome> {
        self.publish(&self.signing_keys, draft).await
    }

    /// Access to the stashed signing keys — for callers that need to
    /// build a signed event by hand (chat's optimistic-local-echo
    /// path) rather than through `dispatch_signed`.
    pub fn signing_keys(&self) -> &Keys {
        &self.signing_keys
    }

    /// Pure transport — publish to relays, don't apply locally.
    /// Use when the consumer handles its own optimistic local state
    /// and only needs the relay outcome (chat's `Pending` → `Sent`
    /// status transition is the canonical example). The
    /// `SendOutcome` is the same shape as `dispatch`; callers
    /// inspect `any_relay_success` + `relay_failed` as they see fit.
    pub async fn publish_prepared(&self, prepared: Event) -> Result<SendOutcome> {
        let (done_tx, done_rx) = oneshot::channel();
        self.cmd_tx
            .send(RunnerCmd::Publish {
                inner_event: prepared,
                done: done_tx,
            })
            .await
            .map_err(|_| anyhow!("channel runner stopped"))?;
        done_rx
            .await
            .map_err(|_| anyhow!("channel runner dropped pending publish"))?
    }

    /// Convenience: build the inner event via
    /// `ChannelMessageDraft::prepare` and publish it.
    pub async fn publish(
        &self,
        user_keys: &Keys,
        draft: ChannelMessageDraft,
    ) -> Result<SendOutcome> {
        let prepared = draft.prepare(user_keys).await?;
        self.publish_prepared(prepared).await
    }

    /// Single-author profile lookup — used by the publish path's
    /// dedup check before sending a new in-channel kind 0.
    pub fn member_profile(&self, pubkey: &PublicKey) -> Option<NostrProfile> {
        self.state
            .lock()
            .unwrap()
            .members
            .get(pubkey)
            .and_then(|slot_opt| slot_opt.as_ref())
            .map(|slot| slot.profile.clone())
    }

    /// Snapshot of the runner's member fold — same payload shape as
    /// [`ChannelInfraEvent::Members`]. The runner owns precedence
    /// (in-channel beats external fetch, newest wins on replay);
    /// consumers display this, they don't re-fold it.
    pub fn group_members(&self) -> Vec<GroupMember> {
        members_snapshot(&self.state)
    }

    pub fn creation_event(&self) -> Option<Event> {
        self.state.lock().unwrap().creation_event.clone()
    }

    /// Shared handle to the folded channel state. Wrapper tasks that
    /// only need to read state should use this instead of cloning the
    /// full `ChannelRunnerHandle` — a full clone drags `shutdown_tx`
    /// with it and would defeat the drop-based teardown chain.
    pub(crate) fn state_arc(&self) -> Arc<Mutex<ChannelState>> {
        Arc::clone(&self.state)
    }

    pub fn channel_keys(&self) -> &ChannelKeys {
        &self.channel_keys
    }

    /// Signal the runner to shut down. Returns immediately. The runner
    /// task observes the signal on its next `select!` poll, breaks out
    /// of its loop, unsubscribes from the relay, and exits. Idempotent.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Publish the local user's `NostrProfile` as an encrypted
    /// kind 0 inside this channel. The same implementation is
    /// used by both the chat wrapper and the lobby wrapper —
    /// publish/dedup/fold all belong to the encrypted-channel
    /// abstraction.
    ///
    /// Skips if the runner's view of the local user's profile
    /// already matches `profile` (after populating
    /// `profile.pubkey` from `keys`). On publish, the runner's
    /// own fold updates `members[author]` when the event
    /// echoes back from the relay subscription.
    pub async fn publish_profile(
        &self,
        profile: NostrProfile,
        keys: &Keys,
    ) -> Result<Option<EventId>> {
        let mut to_publish = profile;
        let local_pubkey: PublicKey = keys.public_key().into();
        to_publish.pubkey = Some(local_pubkey);
        if let Some(existing) = self.member_profile(&local_pubkey) {
            if existing == to_publish {
                return Ok(None);
            }
        }
        let metadata = nostr_sdk::Metadata {
            name: to_publish.name.clone(),
            display_name: to_publish.display_name.clone(),
            about: to_publish.about.clone(),
            picture: to_publish.picture.clone(),
            banner: to_publish.banner.clone(),
            nip05: to_publish.nip05.clone(),
            website: to_publish.website.clone(),
            ..Default::default()
        };
        let content = serde_json::to_string(&metadata)?;
        let inner_event = nostr_sdk::EventBuilder::new(Kind::Metadata, content)
            .build(keys.public_key())
            .sign(keys)
            .await?;
        let outcome = self.dispatch_prepared(inner_event).await?;
        Ok(Some(outcome.inner_event_id))
    }

    /// Fire-and-forget version of `publish_profile`. Spawns a
    /// tokio task that publishes (or no-ops via the dedup
    /// inside `publish_profile`); errors are logged at WARN
    /// level. Use at connect time when the caller doesn't need
    /// to await the result.
    pub fn spawn_publish_profile(self, profile: NostrProfile, keys: Keys) {
        tokio::spawn(async move {
            if let Err(e) = self.publish_profile(profile, &keys).await {
                tracing::warn!(error = %e, "spawn_publish_profile failed");
            }
        });
    }
}

// =============================================================================
// Helpers
// =============================================================================

/// Snapshot the runner's member fold for a
/// [`ChannelInfraEvent::Members`] emission — the block-pattern
/// payload downstream layers display without folding.
fn members_snapshot(state: &Arc<Mutex<ChannelState>>) -> Vec<GroupMember> {
    state
        .lock()
        .unwrap()
        .members
        .iter()
        .map(|(pk, slot_opt)| GroupMember {
            pubkey: *pk,
            profile: slot_opt.as_ref().map(|slot| slot.profile.clone()),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn process_inner_event_once(
    inner: &Event,
    seen_inner_ids: &mut HashSet<nostr_sdk::EventId>,
    state: &Arc<Mutex<ChannelState>>,
    client: &Client,
    profile_tx: &mpsc::Sender<(PublicKey, NostrProfile)>,
    event_tx: &mpsc::Sender<ChannelRunnerEvent>,
    ack: Option<oneshot::Sender<()>>,
    creation: &CreationRules,
) {
    if !seen_inner_ids.insert(inner.id) {
        // Duplicate — signal the ack anyway so a racing dispatch
        // (e.g. relay echo arriving before our own apply completes)
        // doesn't deadlock the caller.
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        return;
    }
    process_inner_event(inner, state, client, profile_tx, event_tx, ack, creation).await;
}

async fn process_inner_event(
    inner: &Event,
    state: &Arc<Mutex<ChannelState>>,
    client: &Client,
    profile_tx: &mpsc::Sender<(PublicKey, NostrProfile)>,
    event_tx: &mpsc::Sender<ChannelRunnerEvent>,
    ack: Option<oneshot::Sender<()>>,
    creation: &CreationRules,
) {
    if inner.kind == Kind::ChannelCreation && !creation.accepts(inner) {
        tracing::warn!(event_id = %inner.id, "ignoring a creation event the channel's check refused");
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        return;
    }
    let author: PublicKey = inner.pubkey.into();
    let throwaway_author = creation.throwaway_author && inner.kind == Kind::ChannelCreation;
    let is_new_member = !throwaway_author && {
        let mut s = state.lock().unwrap();
        if let std::collections::hash_map::Entry::Vacant(e) = s.members.entry(author) {
            e.insert(None);
            true
        } else {
            false
        }
    };
    if is_new_member {
        spawn_profile_fetch(author, client.clone(), profile_tx.clone());
        let _ = event_tx
            .send(ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
                members: members_snapshot(state),
                change: MembersChange::MemberAdded(author),
            }))
            .await;
    }

    if inner.kind == Kind::Metadata {
        let updated = match serde_json::from_str::<Metadata>(&inner.content)
            .ok()
            .map(|m| NostrProfile::from_metadata(author, m))
        {
            Some(profile) => {
                let inner_created_at = inner.created_at.as_secs();
                let mut s = state.lock().unwrap();
                let should_replace = match s.members.get(&author).and_then(|o| o.as_ref()) {
                    None => true,
                    Some(slot) => match slot.source {
                        ProfileSource::External => true,
                        ProfileSource::InChannel => {
                            // Strict-greater wins: out-of-order cache
                            // replay must not let a stale v1 overwrite v2.
                            slot.inchannel_created_at
                                .is_none_or(|t| inner_created_at > t)
                        }
                    },
                };
                if should_replace {
                    s.members.insert(
                        author,
                        Some(MemberSlot {
                            profile: profile.clone(),
                            source: ProfileSource::InChannel,
                            inchannel_created_at: Some(inner_created_at),
                        }),
                    );
                    Some(profile)
                } else {
                    None
                }
            }
            None => None,
        };
        if updated.is_some() {
            let _ = event_tx
                .send(ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
                    members: members_snapshot(state),
                    change: MembersChange::ProfileUpdated(author),
                }))
                .await;
        }
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
    } else if inner.kind == Kind::ChannelCreation {
        {
            let mut s = state.lock().unwrap();
            if s.creation_event.is_none() {
                s.creation_event = Some(inner.clone());
            }
        }
        let _ = event_tx
            .send(ChannelRunnerEvent::CreationEventReceived)
            .await;
        // `CreationEventReceived` has no `ack` field, so signal the
        // dispatch-ack (if any) right after queueing — the runner's
        // own state was updated synchronously above, and consumer-
        // side handling is a no-op.
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
    } else if inner.kind == Kind::ChannelMessage {
        let reply_to = extract_e_tag(inner);
        let _ = event_tx
            .send(ChannelRunnerEvent::ChatMessage {
                message_id: inner.id.into(),
                author,
                content: inner.content.clone(),
                timestamp: inner.created_at.as_secs(),
                reply_to,
            })
            .await;
        // Chat messages route around the dispatch-ack: chat uses
        // its own optimistic-insert flow (see the `publish` path on
        // the handle). If this ever fires via `Dispatch` we still
        // don't block the caller — queueing on event_tx is enough.
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
    } else {
        let _ = event_tx
            .send(ChannelRunnerEvent::AppEvent {
                inner_event: inner.clone(),
                ack,
            })
            .await;
    }
}

pub(crate) fn decrypt_inner_event(
    outer_event: &Event,
    conversation_key: &ConversationKey,
) -> Result<Event> {
    let encrypted_content = &outer_event.content;
    anyhow::ensure!(!encrypted_content.is_empty(), "empty content");

    let payload = BASE64.decode(encrypted_content)?;
    let decrypted_bytes = v2::decrypt_to_bytes(conversation_key, &payload)?;
    let decrypted = String::from_utf8(decrypted_bytes)?;
    let inner_event: Event = serde_json::from_str(&decrypted)?;

    anyhow::ensure!(
        inner_event.verify().is_ok(),
        "inner event signature invalid"
    );

    Ok(inner_event)
}

pub(crate) fn encrypt_inner_event(
    inner_event: &Event,
    channel_keys: &ChannelKeys,
) -> Result<String> {
    let inner_json = serde_json::to_string(inner_event)?;
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let encrypted_bytes = v2::encrypt_to_bytes(&conversation_key, inner_json.as_bytes())?;
    Ok(BASE64.encode(&encrypted_bytes))
}

pub(crate) async fn send_prepared_message(
    client: &Client,
    channel_keys: &ChannelKeys,
    inner_event: Event,
    expiration: Option<Timestamp>,
) -> Result<Output<nostr_sdk::EventId>> {
    let encrypted = encrypt_inner_event(&inner_event, channel_keys)?;
    let ephemeral_keys = Keys::generate();

    let mut builder = EventBuilder::new(Kind::Custom(4), encrypted).tag(Tag::custom(
        TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
        vec![channel_keys.channel_id_hex()],
    ));
    if let Some(ts) = expiration {
        builder = builder.tag(Tag::expiration(ts));
    }
    let outer_event = builder
        .build(ephemeral_keys.public_key())
        .sign_with_keys(&ephemeral_keys)?;

    // `send_event` (default `AckPolicy::all()`) awaits each selected
    // relay's OK/rejection with a 10s timeout. Returns per-relay
    // `success`/`failed` in the `Output`.
    let output = client.send_event(&outer_event).await?;
    Ok(output)
}

/// Helper: compute the expiration timestamp from an optional duration.
fn expiration_from(duration: Option<Duration>) -> Option<Timestamp> {
    duration.map(|d| Timestamp::from_secs(Timestamp::now().as_secs() + d.as_secs()))
}

pub(crate) fn extract_e_tag(event: &Event) -> Option<EventId> {
    event.tags.iter().find_map(|tag| {
        if tag.kind() == TagKind::e() {
            tag.content()
                .and_then(|s| nostr_sdk::EventId::from_hex(s).ok())
                .map(EventId::from)
        } else {
            None
        }
    })
}

pub(crate) fn extract_e_tags(event: &Event) -> Vec<EventId> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            if tag.kind() == TagKind::e() {
                tag.content()
                    .and_then(|s| nostr_sdk::EventId::from_hex(s).ok())
                    .map(EventId::from)
            } else {
                None
            }
        })
        .collect()
}

pub fn decode_bincode<T: bincode::Decode<()>>(inner_event: &Event) -> Result<T> {
    let content_bytes = BASE64.decode(&inner_event.content)?;
    let (val, _) = bincode::decode_from_slice(&content_bytes, BINCODE_CONFIG)?;
    Ok(val)
}

fn matches_channel(event: &Event, channel_id_hex: &str) -> bool {
    event.kind == Kind::Custom(4)
        && event.tags.iter().any(|tag| {
            tag.kind() == TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H))
                && tag.content() == Some(channel_id_hex)
        })
}

fn find_creation_event(
    events: &nostr_sdk::prelude::Events,
    conversation_key: &ConversationKey,
    creation: &CreationRules,
) -> Option<Event> {
    // `nostr_sdk::prelude::Events` iterates newest-first; reverse so we match oldest-first replay.
    let ordered: Vec<&Event> = events.iter().collect();
    ordered.into_iter().rev().find_map(|event| {
        decrypt_inner_event(event, conversation_key)
            .ok()
            .filter(|inner| creation.accepts(inner))
    })
}

async fn fetch_init_event_with_key(
    client: &Client,
    channel_id_hex: &str,
    conversation_key: &ConversationKey,
    creation: &CreationRules,
) -> Result<Option<Event>> {
    let filter = Filter::new()
        .custom_tag(
            SingleLetterTag::lowercase(Alphabet::H),
            channel_id_hex.to_string(),
        )
        .kind(Kind::Custom(4));

    let events = client.fetch_events(filter, Duration::from_secs(10)).await?;
    Ok(find_creation_event(&events, conversation_key, creation))
}

fn spawn_profile_fetch(
    pubkey: PublicKey,
    client: Client,
    tx: mpsc::Sender<(PublicKey, NostrProfile)>,
) {
    tokio::spawn(async move {
        if let Some(profile) = get_cached_profile(&client, pubkey).await {
            let _ = tx.send((pubkey, profile)).await;
            return;
        }
        if let Some(profile) = fetch_profile_from_relays(&client, pubkey).await {
            let _ = tx.send((pubkey, profile)).await;
        }
    });
}

async fn get_cached_profile(client: &Client, pubkey: PublicKey) -> Option<NostrProfile> {
    let filter = Filter::new()
        .author(nostr_sdk::PublicKey::from(pubkey))
        .kind(Kind::Metadata)
        .limit(1);
    match client.database().query(filter).await {
        Ok(events) => events.into_iter().next().and_then(|event| {
            serde_json::from_str::<nostr_sdk::Metadata>(&event.content)
                .ok()
                .map(|metadata| NostrProfile::from_metadata(pubkey, metadata))
        }),
        Err(_) => None,
    }
}

async fn fetch_profile_from_relays(client: &Client, pubkey: PublicKey) -> Option<NostrProfile> {
    match client
        .fetch_metadata(nostr_sdk::PublicKey::from(pubkey), PROFILE_FETCH_TIMEOUT)
        .await
    {
        Ok(Some(metadata)) => Some(NostrProfile::from_metadata(pubkey, metadata)),
        Ok(None) => None,
        Err(e) => {
            tracing::debug!(pubkey = %pubkey, error = %e, "failed to fetch profile");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ChannelSecret;
    use crate::{NostrIdentity, Nsec, ToBech32};
    use nostr_relay_builder::prelude::{
        BoxedFuture, LocalRelay, MockRelay, PolicyResult, RelayBuilder, WritePolicy,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_identity(keys: &Keys, name: &str) -> NostrIdentity {
        NostrIdentity::Generated {
            nsec: Nsec(keys.secret_key().to_bech32().expect("valid key")),
            name: name.to_string(),
            created_at: 1_700_000_000,
        }
    }

    async fn connected_client(relay_url: &RelayUrl) -> Client {
        let client = Client::builder().build();
        client.add_relay(relay_url).await.unwrap();
        client.connect().await;
        client
    }

    async fn build_creation(keys: &Keys, content: &str, created_at: u64) -> Event {
        EventBuilder::new(Kind::ChannelCreation, content)
            .custom_created_at(Timestamp::from_secs(created_at))
            .build(keys.public_key())
            .sign(keys)
            .await
            .unwrap()
    }

    async fn send_outer_with_created_at(
        client: &Client,
        channel_keys: &ChannelKeys,
        inner_event: Event,
        outer_created_at: u64,
    ) {
        let encrypted = encrypt_inner_event(&inner_event, channel_keys).unwrap();
        let ephemeral = Keys::generate();
        let outer = EventBuilder::new(Kind::Custom(4), encrypted)
            .custom_created_at(Timestamp::from_secs(outer_created_at))
            .tag(Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
                vec![channel_keys.channel_id_hex()],
            ))
            .build(ephemeral.public_key())
            .sign_with_keys(&ephemeral)
            .unwrap();
        let out = client.send_event(&outer).await.unwrap();
        assert!(!out.success.is_empty(), "{:?}", out.failed);
    }

    #[tokio::test]
    async fn with_init_event_delivers_preexisting_relay_events_on_default_db() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x11; 16]));

        let alice = Keys::generate();
        let alice_client = connected_client(&url).await;
        let existing_init = build_creation(&alice, "alice-init", 1_700_000_000).await;
        let preexisting_chat = ChannelMessageDraft::text("hello before join", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let chat_id: EventId = preexisting_chat.id.into();

        send_outer_with_created_at(&alice_client, &channel_keys, existing_init, 1_700_000_000)
            .await;
        send_outer_with_created_at(
            &alice_client,
            &channel_keys,
            preexisting_chat,
            1_700_000_001,
        )
        .await;

        let bob = Keys::generate();
        let bob_client = connected_client(&url).await;
        let bob_init = build_creation(&bob, "bob-init", 1_700_000_010).await;
        let (handle, mut rx) = ChannelRunner::new(channel_keys)
            .with_init_event(bob_init)
            .with_identity(test_identity(&bob, "bob"))
            .unwrap()
            .run(bob_client)
            .await
            .unwrap();

        let mut saw_creation = false;
        let mut saw_chat = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(saw_creation && saw_chat) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ChannelRunnerEvent::CreationEventReceived)) => saw_creation = true,
                Ok(Some(ChannelRunnerEvent::ChatMessage {
                    message_id,
                    content,
                    ..
                })) if message_id == chat_id => {
                    assert_eq!(content, "hello before join");
                    saw_chat = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }

        assert!(saw_creation, "expected CreationEventReceived");
        assert_eq!(
            handle.creation_event().unwrap().content,
            "alice-init",
            "existing creation event must win over local init_event"
        );
        assert!(
            saw_chat,
            "pre-existing relay chat must be delivered even with default MemoryDatabase"
        );
    }

    #[tokio::test]
    async fn fetch_init_event_before_run_delivers_preexisting_events_on_default_db() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x12; 16]));

        let alice = Keys::generate();
        let alice_client = connected_client(&url).await;
        let existing_init = build_creation(&alice, "alice-init", 1_700_000_000).await;
        let preexisting_chat = ChannelMessageDraft::text("already on relay", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let chat_id: EventId = preexisting_chat.id.into();

        send_outer_with_created_at(&alice_client, &channel_keys, existing_init, 1_700_000_000)
            .await;
        send_outer_with_created_at(
            &alice_client,
            &channel_keys,
            preexisting_chat,
            1_700_000_001,
        )
        .await;

        let bob = Keys::generate();
        let bob_client = connected_client(&url).await;
        let runner = ChannelRunner::new(channel_keys)
            .with_identity(test_identity(&bob, "bob"))
            .unwrap();
        let probed = runner.fetch_init_event(&bob_client).await.unwrap().unwrap();
        assert_eq!(probed.content, "alice-init");

        let (_handle, mut rx) = runner.run(bob_client).await.unwrap();

        let mut saw_chat = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_chat {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ChannelRunnerEvent::ChatMessage {
                    message_id,
                    content,
                    ..
                })) if message_id == chat_id => {
                    assert_eq!(content, "already on relay");
                    saw_chat = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }

        assert!(
            saw_chat,
            "pre-existing relay chat must be delivered even after prior fetch_init_event"
        );
    }

    #[tokio::test]
    async fn fetch_init_event_prefers_oldest_creation_event() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x13; 16]));

        let alice = Keys::generate();
        let bob = Keys::generate();
        let publisher = connected_client(&url).await;
        let oldest = build_creation(&alice, "first-creation", 1_700_000_000).await;
        let newer = build_creation(&bob, "second-creation", 1_700_000_100).await;

        send_outer_with_created_at(&publisher, &channel_keys, oldest, 1_700_000_000).await;
        send_outer_with_created_at(&publisher, &channel_keys, newer, 1_700_000_100).await;

        let reader = connected_client(&url).await;
        let runner = ChannelRunner::new(channel_keys);
        let init = runner.fetch_init_event(&reader).await.unwrap().unwrap();
        assert_eq!(init.content, "first-creation");
    }

    #[tokio::test]
    async fn publish_dedups_rewrapped_inner_event() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x14; 16]));

        let alice = Keys::generate();
        let alice_client = connected_client(&url).await;
        let (handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(alice_client)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let own_inner = ChannelMessageDraft::text("my own published msg", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let own_inner_id: EventId = own_inner.id.into();
        let outcome = handle.publish_prepared(own_inner.clone()).await.unwrap();
        assert!(outcome.any_relay_success());

        // Peer re-wraps Alice's exact inner event in a fresh outer event, then sends a sentinel.
        let bob = Keys::generate();
        let bob_client = connected_client(&url).await;
        let rewrap_out = send_prepared_message(&bob_client, &channel_keys, own_inner, None)
            .await
            .unwrap();
        assert!(!rewrap_out.success.is_empty());

        let sentinel = ChannelMessageDraft::text("after-rewrap", vec![])
            .prepare(&bob)
            .await
            .unwrap();
        let sentinel_id: EventId = sentinel.id.into();
        let sentinel_out = send_prepared_message(&bob_client, &channel_keys, sentinel, None)
            .await
            .unwrap();
        assert!(!sentinel_out.success.is_empty());

        let mut saw_rewrapped = false;
        let mut saw_sentinel = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_sentinel {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ChannelRunnerEvent::ChatMessage { message_id, .. }))
                    if message_id == own_inner_id =>
                {
                    saw_rewrapped = true;
                }
                Ok(Some(ChannelRunnerEvent::ChatMessage { message_id, .. }))
                    if message_id == sentinel_id =>
                {
                    saw_sentinel = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }

        assert!(saw_sentinel, "expected sentinel message after rewrap");
        assert!(
            !saw_rewrapped,
            "re-wrapped copy of our own published inner event must be deduplicated"
        );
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

    #[tokio::test]
    async fn rejected_publish_does_not_suppress_later_delivery() {
        let accept = Arc::new(AtomicBool::new(false));
        let relay = LocalRelay::new(RelayBuilder::default().write_policy(ToggleWritePolicy {
            accept: accept.clone(),
        }));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x15; 16]));

        let alice = Keys::generate();
        let alice_client = connected_client(&url).await;
        let (handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(alice_client)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let inner = ChannelMessageDraft::text("retry me", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let inner_id: EventId = inner.id.into();

        // First publish is rejected by relay.
        let outcome = handle.publish_prepared(inner.clone()).await.unwrap();
        assert!(!outcome.any_relay_success());

        // Now relay accepts writes and the same inner event lands on the relay.
        accept.store(true, Ordering::SeqCst);
        let peer_client = connected_client(&url).await;
        let out = send_prepared_message(&peer_client, &channel_keys, inner, None)
            .await
            .unwrap();
        assert!(!out.success.is_empty());

        let mut saw_event = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_event {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ChannelRunnerEvent::ChatMessage { message_id, .. }))
                    if message_id == inner_id =>
                {
                    saw_event = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }

        assert!(
            saw_event,
            "a rejected publish must not poison seen_inner_ids against later delivery"
        );
    }
}
