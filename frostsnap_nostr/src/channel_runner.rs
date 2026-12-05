use crate::channel::ChannelKeys;
use crate::{EventId, PublicKey};
use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use nostr_sdk::{
    nips::nip44::v2::{self, ConversationKey},
    pool::Output,
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, Metadata, RelayPoolNotification,
    RelayUrl, SingleLetterTag, SubscriptionId, Tag, TagKind, Timestamp,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

mod fetch;
mod walk;
pub(crate) use fetch::find_channel_events;
use fetch::{channel_filter, fetch_channel_history, read_local_history};
use nostr_sdk::prelude::Events;

const PROFILE_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum base64-encoded length of a NIP-44 v2 payload
/// (`ceil(65_603 / 3) * 4`: 1B version + 32B nonce + 2B length + 65,536B max
/// padded ciphertext + 32B MAC). Checked before base64 decoding so oversized
/// untrusted outer events cannot force unbounded allocations.
const MAX_OUTER_CONTENT_BASE64_LEN: usize = 87_472;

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
    /// The start-up replay is over. The local database has gone out, and so has a read of the
    /// relays that was complete, or the last of a few tries when no read was. Sent once. A
    /// lobby waits for it before it sends, so a new handle's clock has seen this member's
    /// earlier messages.
    ReplayComplete,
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
    /// Whether cache-miss member profile lookups may query public relays for kind-0 metadata.
    /// Defaults to `true` on bare `ChannelRunner::new`. Higher-level Frostsnap protocol clients
    /// turn it off so member pubkeys are never queried on public relays.
    external_profile_fetch: bool,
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
            external_profile_fetch: true,
        }
    }

    /// Control whether cache-miss member profile lookups may query relays for
    /// external kind-0 metadata. When `false`, only locally cached profiles and
    /// in-channel kind-0 events are used.
    pub fn with_external_profile_fetch(mut self, enabled: bool) -> Self {
        self.external_profile_fetch = enabled;
        self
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
        let external_profile_fetch = self.external_profile_fetch;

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
        // The read goes a page at a time and keeps only events that decrypt,
        // so junk stored under the channel's public tag can't fill memory.
        let local = read_local_history(&client, &channel_id_hex, &conversation_key).await;
        if local.cut_short {
            tracing::warn!("the local database holds more of the channel than one read keeps");
        }
        let mut initial_events = local.events;
        // A long history can leave the creation event beyond what the read kept, so look for it
        // on its own. Without it an offline member has no channel state, and a creator could
        // publish a second creation event.
        if local.cut_short
            && find_creation_event(&initial_events, &conversation_key, &creation).is_none()
        {
            if let Some(outer) =
                database_creation(&client, &channel_id_hex, &conversation_key, &creation).await
            {
                initial_events.insert(outer);
            }
        }
        tracing::debug!(count = initial_events.len(), "loaded cached events");

        // Step 2: Subscribe for live events from relays BEFORE any init-event
        // pre-fetch so newly arriving events aren't missed between pre-fetch
        // and subscription setup. The receiver comes first so it sees
        // everything the subscription delivers. It isn't drained during the
        // replay and can lag on a busy channel. A lag starts a catch-up read
        // that recovers anything the receiver dropped.
        let mut notifications = client.notifications();
        let channel_sub_id: SubscriptionId = client.subscribe(filter.clone(), None).await?.val;

        // Step 3: Check for / publish the channel creation event. Any outer
        // events fetched from relays here are merged into `initial_events` so
        // nostr-sdk's default Tracker-only database (which marks fetched IDs
        // seen without retaining bodies) does not cause pre-existing relay
        // events to be silently dropped by the subscription.
        let mut published_init_event = None;
        // Set when the creation check couldn't read the whole history, so the
        // background task settles it.
        let mut unsettled_init = None;
        // Whether the creation check above already read the relays in full.
        let mut read_in_full = false;
        if let Some(init_event) = &self.init_event {
            let has_cached_init =
                find_creation_event(&initial_events, &conversation_key, &creation).is_some();
            if !has_cached_init {
                let history = fetch_channel_history(
                    &client,
                    &channel_id_hex,
                    &conversation_key,
                    HISTORY_TIMEOUT,
                )
                .await;
                let found =
                    find_creation_event(&history.events, &conversation_key, &creation).is_some();
                let cut_short = history.cut_short;
                read_in_full = !cut_short;
                initial_events = initial_events.merge(history.events);
                // A read that was cut short may have missed an old creation event, so look
                // for it on its own before calling it missing.
                let creation_lookup = if found {
                    None
                } else if cut_short {
                    Some(
                        creation_lookup(&client, &channel_id_hex, &conversation_key, &creation)
                            .await,
                    )
                } else {
                    Some(CreationLookup::Absent)
                };
                match creation_lookup {
                    None => {}
                    Some(CreationLookup::Found(outer, _)) => {
                        initial_events.insert(outer);
                    }
                    Some(CreationLookup::Absent) => {
                        published_init_event = publish_init_event(
                            &client,
                            &self.channel_keys,
                            init_event,
                            message_expiration,
                        )
                        .await;
                        // A publish no relay took gets another try in the background.
                        if published_init_event.is_none() {
                            unsettled_init = Some(init_event.clone());
                        }
                    }
                    Some(CreationLookup::Unknown) => unsettled_init = Some(init_event.clone()),
                }
            }
        }

        let channel_keys = self.channel_keys.clone();
        let state = self.state.clone();

        // Step 4: Catch up with the relays in the background. A paged walk reads each
        // relay's copy of the channel and hands back the events that decrypt. It replaces
        // negentropy sync, which downloads whatever a relay holds under the channel's public
        // tag with no bound. A walk re-reads the history on every start, but it stops at a
        // budget and a timeout, and it reports a read it couldn't finish.
        let (catch_up_tx, mut catch_up_rx) = mpsc::channel::<CatchUp>(2);
        let lag_catch_up = LagCatchUp {
            tx: catch_up_tx.clone(),
            running: Arc::default(),
            again: Arc::default(),
        };
        {
            let client = client.clone();
            let channel_keys = self.channel_keys.clone();
            let creation = creation.clone();
            let creation_known =
                find_creation_event(&initial_events, &conversation_key, &creation).is_some();
            let shutdown_rx = shutdown_rx.clone();
            tokio::spawn(async move {
                if !read_in_full
                    && !initial_read(
                        &client,
                        &channel_keys,
                        &creation,
                        creation_known,
                        &catch_up_tx,
                    )
                    .await
                {
                    return;
                }
                let replayed = CatchUp {
                    initial: true,
                    ..CatchUp::default()
                };
                if catch_up_tx.send(replayed).await.is_err() {
                    return;
                }
                if let Some(init_event) = unsettled_init {
                    let settled = settle_creation(
                        &client,
                        &channel_keys,
                        &creation,
                        init_event,
                        message_expiration,
                        shutdown_rx,
                    )
                    .await;
                    if let Some(settled) = settled {
                        let _ = catch_up_tx.send(settled).await;
                    }
                }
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
                    external_profile_fetch,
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
                        external_profile_fetch,
                    )
                    .await;
                }
            }
            let _ = replayed_tx.send(());
            // The first catch-up read completes the start-up replay.
            let mut replay_complete = false;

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
                                            external_profile_fetch,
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
                    Some(catch_up) = catch_up_rx.recv() => {
                        let first = catch_up.initial && !replay_complete;
                        if let Some((outer_event_id, inner_event)) = catch_up.published_init {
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
                                external_profile_fetch,
                            )
                            .await;
                        }
                        // Oldest first, as in the replay.
                        for event in catch_up.events.to_vec().into_iter().rev() {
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
                                    external_profile_fetch,
                                )
                                .await;
                            }
                        }
                        if first {
                            replay_complete = true;
                            let _ = event_tx.send(ChannelRunnerEvent::ReplayComplete).await;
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
                                // or `fetch_inner_events`) closing after EOSE would otherwise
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
                                    external_profile_fetch,
                                )
                                .await;
                            }
                            Ok(RelayPoolNotification::Shutdown) => break,
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                                tracing::warn!(
                                    missed,
                                    "live events overflowed the queue, so the runner reads the history again"
                                );
                                lag_catch_up.start(&client, &channel_keys, &creation);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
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
    created_at: Option<Timestamp>,
}

impl ChannelMessageDraft {
    pub fn text(content: impl Into<String>, reply_to: Vec<EventId>) -> Self {
        Self {
            kind: Kind::ChannelMessage,
            content: content.into(),
            reply_to,
            created_at: None,
        }
    }

    pub fn app(kind: Kind, payload: &impl bincode::Encode, reply_to: Vec<EventId>) -> Result<Self> {
        let encoded = bincode::encode_to_vec(payload, BINCODE_CONFIG)?;
        Ok(Self {
            kind,
            content: BASE64.encode(&encoded),
            reply_to,
            created_at: None,
        })
    }

    /// Stamps the inner event with `created_at` in place of the current time.
    pub fn created_at(mut self, created_at: Timestamp) -> Self {
        self.created_at = Some(created_at);
        self
    }

    pub async fn prepare(self, user_keys: &Keys) -> Result<Event> {
        let mut builder = EventBuilder::new(self.kind, self.content);
        for event_id in self.reply_to {
            builder = builder.tag(Tag::event(nostr_sdk::EventId::from(event_id)));
        }
        if let Some(created_at) = self.created_at {
            builder = builder.custom_created_at(created_at);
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
    external_profile_fetch: bool,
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
    process_inner_event(
        inner,
        state,
        client,
        profile_tx,
        event_tx,
        ack,
        creation,
        external_profile_fetch,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn process_inner_event(
    inner: &Event,
    state: &Arc<Mutex<ChannelState>>,
    client: &Client,
    profile_tx: &mpsc::Sender<(PublicKey, NostrProfile)>,
    event_tx: &mpsc::Sender<ChannelRunnerEvent>,
    ack: Option<oneshot::Sender<()>>,
    creation: &CreationRules,
    external_profile_fetch: bool,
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
        spawn_profile_fetch(
            author,
            client.clone(),
            profile_tx.clone(),
            external_profile_fetch,
        );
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

/// Looks up inner events by id across the channel's whole history on the relays. An inner
/// event counts only when its signature checks out. A lookup that fails or runs out of time
/// returns what it found.
pub(crate) async fn lookup_inner_events(
    client: &Client,
    channel_keys: &ChannelKeys,
    ids: &std::collections::BTreeSet<nostr_sdk::EventId>,
    timeout: Duration,
) -> Vec<Event> {
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let lookup = find_channel_events(
        client,
        &channel_keys.channel_id_hex(),
        &conversation_key,
        timeout,
        |inner| ids.contains(&inner.id),
        // The lookup keeps each inner event once.
        |found| found.len() >= ids.len(),
    )
    .await;
    lookup.found.into_iter().map(|(_, inner)| inner).collect()
}

pub(crate) fn decrypt_inner_event(
    outer_event: &Event,
    conversation_key: &ConversationKey,
) -> Result<Event> {
    let encrypted_content = &outer_event.content;
    anyhow::ensure!(!encrypted_content.is_empty(), "empty content");
    anyhow::ensure!(
        encrypted_content.len() <= MAX_OUTER_CONTENT_BASE64_LEN,
        "outer content exceeds NIP-44 max size"
    );

    let payload = BASE64.decode(encrypted_content)?;
    let decrypted_bytes = v2::decrypt_to_bytes(conversation_key, &payload)?;
    let decrypted = String::from_utf8(decrypted_bytes)?;
    let inner_event: Event = serde_json::from_str(&decrypted)
        .map_err(|e| anyhow!("invalid inner event JSON ({:?})", e.classify()))?;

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

/// Sends `inner` in an outer event dated `outer_created_at`. A sender picks the outer date
/// freely, so tests use this to backdate a forgery.
#[cfg(test)]
pub(crate) async fn send_outer_at(
    client: &Client,
    channel_keys: &ChannelKeys,
    inner: &Event,
    outer_created_at: Timestamp,
) -> nostr_sdk::EventId {
    let outer = EventBuilder::new(
        Kind::Custom(4),
        encrypt_inner_event(inner, channel_keys).unwrap(),
    )
    .custom_created_at(outer_created_at)
    .tag(Tag::custom(
        TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
        [channel_keys.channel_id_hex()],
    ))
    .sign_with_keys(&Keys::generate())
    .unwrap();
    let out = client.send_event(&outer).await.unwrap();
    assert!(!out.success.is_empty(), "{:?}", out.failed);
    outer.id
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
    // relay's OK/rejection with a 10s timeout, and saves `outer_event`
    // to `client.database()` before sending. If no relay accepts it,
    // purge it from the local DB so event-storing backends (e.g.
    // NostrLMDB) cannot replay a rejected event on sync or restart.
    // Note: `MemoryDatabase` with `events: true` tombstones deleted IDs
    // (explicit retries wrap in a fresh ephemeral outer ID), whereas
    // production `NostrLMDB` deletes without tombstoning.
    let result = client.send_event(&outer_event).await;
    let rejected = match &result {
        Err(_) => true,
        Ok(output) => output.success.is_empty(),
    };
    if rejected {
        if let Err(del_err) = client
            .database()
            .delete(Filter::new().id(outer_event.id))
            .await
        {
            tracing::warn!(
                outer_event_id = %outer_event.id,
                error = %del_err,
                "failed to purge rejected outer event from local database"
            );
        }
    }
    Ok(result?)
}

/// Helper: compute the expiration timestamp from an optional duration.
fn expiration_from(duration: Option<Duration>) -> Option<Timestamp> {
    duration.map(|d| Timestamp::from_secs(Timestamp::now().as_secs() + d.as_secs()))
}

pub(crate) fn extract_e_tag(event: &Event) -> Option<EventId> {
    let first_e = event.tags.iter().find(|tag| tag.kind() == TagKind::e())?;
    first_e
        .content()
        .and_then(|s| nostr_sdk::EventId::from_hex(s).ok())
        .map(EventId::from)
}

/// Strictly parse all `e`-tags on `event`, requiring between `1` and `max_len`
/// raw `TagKind::e()` tags and rejecting any missing or malformed hex ID.
pub(crate) fn extract_strict_e_tags(
    event: &Event,
    max_len: usize,
) -> std::result::Result<Vec<EventId>, &'static str> {
    let mut ids = Vec::new();
    for tag in event.tags.iter().filter(|tag| tag.kind() == TagKind::e()) {
        if ids.len() >= max_len {
            return Err("too many e-tags");
        }
        let Some(hex) = tag.content() else {
            return Err("e-tag missing event id");
        };
        let Ok(id) = nostr_sdk::EventId::from_hex(hex) else {
            return Err("malformed e-tag event id");
        };
        ids.push(EventId::from(id));
    }
    if ids.is_empty() {
        return Err("no e-tags");
    }
    Ok(ids)
}

pub fn decode_bincode<T: bincode::Decode<()>>(inner_event: &Event) -> Result<T> {
    let content_bytes = BASE64.decode(&inner_event.content)?;
    let (val, _) = bincode::decode_from_slice(&content_bytes, BINCODE_CONFIG)?;
    Ok(val)
}

/// Decodes an event's content as `T`, and returns the bytes after `T`, where newer members write
/// an extension for fields older members don't know. Older members stop at the end of `T`, so
/// they never read the extension.
pub fn decode_bincode_with_rest<T: bincode::Decode<()>>(
    inner_event: &Event,
) -> Result<(T, Vec<u8>)> {
    let mut content_bytes = BASE64.decode(&inner_event.content)?;
    let (val, read) = bincode::decode_from_slice(&content_bytes, BINCODE_CONFIG)?;
    Ok((val, content_bytes.split_off(read)))
}

/// Decodes the extension in the bytes after a message. A missing or malformed extension comes
/// back as `None`. The decode runs under the same limit as the message's own.
pub fn decode_extension<X: bincode::Decode<()>>(rest: &[u8]) -> Option<X> {
    bincode::decode_from_slice(rest, BINCODE_CONFIG)
        .ok()
        .map(|(extension, _)| extension)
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
    match creation_lookup(client, channel_id_hex, conversation_key, creation).await {
        CreationLookup::Found(_, inner) => Ok(Some(inner)),
        CreationLookup::Absent => Ok(None),
        CreationLookup::Unknown => Err(anyhow!(
            "Frostsnap couldn't read the channel's whole history from the relays, so it can't tell whether the channel exists. Try again."
        )),
    }
}

/// How long a read of a channel's history may take.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a lookup for a channel's creation event may scan.
const CREATION_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The first wait before a creator looks for the creation event again.
const CREATION_RETRY_FIRST: Duration = Duration::from_secs(2);

/// The longest wait between a creator's creation lookups.
const CREATION_RETRY_MAX: Duration = Duration::from_secs(60);

/// How many lookups a creator makes before it publishes its creation event without a full
/// read. The waits add up to about two minutes.
const CREATION_ATTEMPTS: u32 = 6;

/// What a lookup learned about the channel's creation event.
// A short-lived return value, so boxing the large variant would buy nothing.
#[allow(clippy::large_enum_variant)]
enum CreationLookup {
    /// The oldest accepted creation event the lookup found, outer and inner.
    Found(Event, Event),
    /// The lookup read the whole history and found no accepted creation event.
    Absent,
    /// The lookup couldn't read the whole history, so a creation event may still exist.
    Unknown,
}

/// Scans the channel's whole history for the oldest creation event that `creation` accepts,
/// the one the oldest-first replay would keep.
async fn creation_lookup(
    client: &Client,
    channel_id_hex: &str,
    conversation_key: &ConversationKey,
    creation: &CreationRules,
) -> CreationLookup {
    let lookup = find_channel_events(
        client,
        channel_id_hex,
        conversation_key,
        CREATION_LOOKUP_TIMEOUT,
        |inner| creation.accepts(inner),
        |_| false,
    )
    .await;
    let complete = lookup.complete;
    // The replay takes events oldest first and, within one second, highest id first, so the
    // lookup keeps the creation event the replay would keep.
    match lookup
        .found
        .into_iter()
        .min_by_key(|(outer, _)| (outer.created_at, std::cmp::Reverse(outer.id)))
    {
        Some((outer, inner)) => CreationLookup::Found(outer, inner),
        None if complete => CreationLookup::Absent,
        None => CreationLookup::Unknown,
    }
}

/// The oldest creation event in the local database that `creation` accepts, kept the way the
/// replay would keep it.
async fn database_creation(
    client: &Client,
    channel_id_hex: &str,
    conversation_key: &ConversationKey,
    creation: &CreationRules,
) -> Option<Event> {
    let mut oldest: Option<Event> = None;
    walk::walk_database(client, channel_id_hex, |event| {
        let accepted = decrypt_inner_event(&event, conversation_key)
            .is_ok_and(|inner| creation.accepts(&inner));
        // The walk goes newest first, so a later one is at least as old.
        if accepted {
            oldest = Some(event);
        }
        std::ops::ControlFlow::Continue(())
    })
    .await;
    oldest
}

/// What the background catch-up hands the runner to replay.
#[derive(Default)]
struct CatchUp {
    /// Outer events that decrypt under the channel key.
    events: Events,
    /// This member's creation event, published because the channel had none.
    published_init: Option<(nostr_sdk::EventId, Event)>,
    /// The start-up read is over, so the runner sends `ReplayComplete` after these events.
    initial: bool,
}

/// How many times the start-up read tries the relays before it gives up on a full read.
const INITIAL_READ_ATTEMPTS: u32 = 4;

/// The first wait between start-up reads. Each later wait doubles.
const INITIAL_READ_RETRY: Duration = Duration::from_secs(1);

/// Reads the relays until one read is complete or the attempts run out, and hands every read's
/// events to the runner as it goes. Returns false when the runner is gone.
async fn initial_read(
    client: &Client,
    channel_keys: &ChannelKeys,
    creation: &CreationRules,
    mut creation_known: bool,
    catch_up_tx: &mpsc::Sender<CatchUp>,
) -> bool {
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let mut wait = INITIAL_READ_RETRY;
    for attempt in 1..=INITIAL_READ_ATTEMPTS {
        let (read, complete) = catch_up(client, channel_keys, creation, creation_known).await;
        creation_known |= find_creation_event(&read.events, &conversation_key, creation).is_some();
        if catch_up_tx.send(read).await.is_err() {
            return false;
        }
        if complete {
            return true;
        }
        if attempt < INITIAL_READ_ATTEMPTS {
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
    }
    tracing::warn!(
        "the relays never gave a full read of the channel, so the runner goes on with what it has"
    );
    true
}

/// Reads the channel's history from the relays for the runner to replay. When the read was
/// cut short and the runner knows no creation event, it looks for one on its own, since an old
/// creation event may sit beyond what the read kept.
async fn catch_up(
    client: &Client,
    channel_keys: &ChannelKeys,
    creation: &CreationRules,
    creation_known: bool,
) -> (CatchUp, bool) {
    let channel_id_hex = channel_keys.channel_id_hex();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let mut history =
        fetch_channel_history(client, &channel_id_hex, &conversation_key, HISTORY_TIMEOUT).await;
    if history.cut_short {
        tracing::warn!("the catch-up read may have missed channel events");
        if !creation_known
            && find_creation_event(&history.events, &conversation_key, creation).is_none()
        {
            if let CreationLookup::Found(outer, _) =
                creation_lookup(client, &channel_id_hex, &conversation_key, creation).await
            {
                history.events.insert(outer);
            }
        }
    }
    let complete = !history.cut_short;
    let read = CatchUp {
        events: history.events,
        ..CatchUp::default()
    };
    (read, complete)
}

/// Starts a catch-up read when the live queue overflowed, unless one is running already.
struct LagCatchUp {
    tx: mpsc::Sender<CatchUp>,
    running: Arc<std::sync::atomic::AtomicBool>,
    /// The queue overflowed again during a read, so the read runs once more.
    again: Arc<std::sync::atomic::AtomicBool>,
}

impl LagCatchUp {
    fn start(&self, client: &Client, channel_keys: &ChannelKeys, creation: &CreationRules) {
        use std::sync::atomic::Ordering;
        if self.running.swap(true, Ordering::SeqCst) {
            self.again.store(true, Ordering::SeqCst);
            return;
        }
        let (client, channel_keys, creation) =
            (client.clone(), channel_keys.clone(), creation.clone());
        let (tx, running, again) = (self.tx.clone(), self.running.clone(), self.again.clone());
        tokio::spawn(async move {
            loop {
                again.store(false, Ordering::SeqCst);
                // The runner already holds the creation event or will settle it, so the read
                // needn't look for one.
                let (read, _) = catch_up(&client, &channel_keys, &creation, true).await;
                if tx.send(read).await.is_err() {
                    return;
                }
                if again.load(Ordering::SeqCst) {
                    continue;
                }
                running.store(false, Ordering::SeqCst);
                // A lag between the check and the store above would find the read still
                // running, so look once more.
                if !again.load(Ordering::SeqCst) || running.swap(true, Ordering::SeqCst) {
                    return;
                }
            }
        });
    }
}

/// Publishes `init_event` as the channel's creation event. Returns the outer id and the
/// event when a relay accepted it.
async fn publish_init_event(
    client: &Client,
    channel_keys: &ChannelKeys,
    init_event: &Event,
    message_expiration: Option<Duration>,
) -> Option<(nostr_sdk::EventId, Event)> {
    match send_prepared_message(
        client,
        channel_keys,
        init_event.clone(),
        expiration_from(message_expiration),
    )
    .await
    {
        Ok(output) if !output.success.is_empty() => Some((output.val, init_event.clone())),
        Ok(output) => {
            tracing::warn!("no relay accepted channel init: {:?}", output.failed);
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to publish channel init");
            None
        }
    }
}

/// Looks for the creation event again, waiting longer each time, until a lookup finds one or
/// shows there is none, and in that case publishes `init_event`. A creator that published
/// whenever a lookup came back incomplete could add a second creation event to a channel that
/// already had one.
///
/// After `CREATION_ATTEMPTS` lookups that couldn't tell, the creator publishes anyway, so one
/// relay that never answers in full can't keep a channel from being created. That's safe. The
/// event is this creator's own init data, and members take the first creation event they
/// accept, so a second copy with the same content gives every member the same channel.
async fn settle_creation(
    client: &Client,
    channel_keys: &ChannelKeys,
    creation: &CreationRules,
    init_event: Event,
    message_expiration: Option<Duration>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<CatchUp> {
    let channel_id_hex = channel_keys.channel_id_hex();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let mut wait = CREATION_RETRY_FIRST;
    for attempt in 1..=CREATION_ATTEMPTS {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => return None,
        }
        wait = (wait * 2).min(CREATION_RETRY_MAX);
        let mut events = Events::new(&channel_filter(&channel_id_hex));
        let publish =
            match creation_lookup(client, &channel_id_hex, &conversation_key, creation).await {
                CreationLookup::Found(outer, _) => {
                    events.insert(outer);
                    return Some(CatchUp {
                        events,
                        ..CatchUp::default()
                    });
                }
                CreationLookup::Absent => true,
                CreationLookup::Unknown => attempt == CREATION_ATTEMPTS,
            };
        if publish {
            let published =
                publish_init_event(client, channel_keys, &init_event, message_expiration).await;
            if published.is_some() {
                return Some(CatchUp {
                    events,
                    published_init: published,
                    ..CatchUp::default()
                });
            }
        }
    }
    tracing::warn!("the creator couldn't publish its creation event");
    None
}

fn spawn_profile_fetch(
    pubkey: PublicKey,
    client: Client,
    tx: mpsc::Sender<(PublicKey, NostrProfile)>,
    external_profile_fetch: bool,
) {
    tokio::spawn(async move {
        if let Some(profile) = get_cached_profile(&client, pubkey).await {
            let _ = tx.send((pubkey, profile)).await;
            return;
        }
        if !external_profile_fetch {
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
        // A lookup marks every event of the channel seen in the default database, so the
        // subscription won't deliver them again.
        ChannelRunner::new(channel_keys.clone())
            .fetch_init_event(&bob_client)
            .await
            .unwrap()
            .unwrap();
        let bob_init = build_creation(&bob, "bob-init", 1_700_000_010).await;
        let (handle, mut rx) = ChannelRunner::new(channel_keys)
            .with_init_event(bob_init)
            .with_identity(test_identity(&bob, "bob"))
            .unwrap()
            .run(bob_client)
            .await
            .unwrap();
        // With the relay gone, only the events that `run` fetched before it returned can arrive,
        // so this checks that those events go into the replay.
        relay.shutdown();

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

    /// Refuses the first `refusals` paged queries, the kind a history read sends, and admits
    /// everything after. The relay gives other queries a larger default limit, so the live
    /// subscription always gets through.
    /// The limit a history read puts on each page.
    const PAGED_QUERY_LIMIT: usize = 500;

    #[derive(Debug)]
    struct RefuseFirstPages {
        refusals: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl RefuseFirstPages {
        /// Uses up one refusal, or returns false when none are left.
        fn take_refusal(&self) -> bool {
            let mut left = self.refusals.load(Ordering::SeqCst);
            while left > 0 {
                match self.refusals.compare_exchange(
                    left,
                    left - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return true,
                    Err(now) => left = now,
                }
            }
            false
        }
    }

    impl nostr_relay_builder::prelude::QueryPolicy for RefuseFirstPages {
        fn admit_query<'a>(
            &'a self,
            query: &'a Filter,
            _addr: &'a std::net::SocketAddr,
        ) -> nostr_relay_builder::prelude::BoxedFuture<'a, nostr_relay_builder::prelude::PolicyResult>
        {
            use nostr_relay_builder::prelude::PolicyResult;
            let refuse = query.limit == Some(PAGED_QUERY_LIMIT) && self.take_refusal();
            Box::pin(async move {
                if refuse {
                    PolicyResult::Reject("busy".into())
                } else {
                    PolicyResult::Accept
                }
            })
        }
    }

    #[tokio::test]
    async fn creator_publishes_only_once_a_lookup_shows_no_creation_event() {
        let refusals = Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let relay = LocalRelay::new(
            RelayBuilder::default()
                .default_filter_limit(PAGED_QUERY_LIMIT * 2)
                .query_policy(RefuseFirstPages {
                    refusals: refusals.clone(),
                }),
        );
        relay.run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x1a; 16]));
        let alice = Keys::generate();
        let init = build_creation(&alice, "alice-init", 1_700_000_000).await;
        let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_init_event(init.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(connected_client(&url).await)
            .await
            .unwrap();

        // The relay refused the history read and the creation lookup, so the creator can't
        // tell whether the channel has a creation event and doesn't publish one yet.
        let stored = |client: Client| {
            let channel_keys = channel_keys.clone();
            async move {
                let filter = fetch::channel_filter(&channel_keys.channel_id_hex());
                let key = ConversationKey::new(channel_keys.shared_secret);
                let events = client.fetch_events(filter, Duration::from_secs(2)).await;
                events
                    .unwrap()
                    .iter()
                    .filter_map(|outer| decrypt_inner_event(outer, &key).ok())
                    .filter(|inner| inner.kind == Kind::ChannelCreation)
                    .count()
            }
        };
        assert_eq!(refusals.load(Ordering::SeqCst), 0);
        assert_eq!(stored(connected_client(&url).await).await, 0);

        // The retry finds no creation event and publishes one.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                rx.recv().await,
                Some(ChannelRunnerEvent::CreationEventReceived)
            ) {}
        })
        .await
        .expect("the creator published its creation event after a retry");
        assert_eq!(stored(connected_client(&url).await).await, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn events_lost_to_a_lagging_queue_come_back() {
        use nostr_sdk::prelude::{ClientOptions, RelayPoolOptions};
        const MESSAGES: usize = 300;

        let relay = LocalRelay::new(RelayBuilder::default().rate_limit(
            nostr_relay_builder::prelude::RateLimit {
                max_reqs: 500,
                notes_per_minute: u32::MAX,
            },
        ));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x1c; 16]));
        let alice = Keys::generate();
        let alice_client = connected_client(&url).await;
        let init = build_creation(&alice, "alice-init", 1_700_000_000).await;
        send_prepared_message(&alice_client, &channel_keys, init, None)
            .await
            .unwrap();

        // A tiny live queue, so a burst overflows it.
        let bob = Keys::generate();
        let bob_client = Client::builder()
            .opts(ClientOptions::new().pool(RelayPoolOptions::new().notification_channel_size(8)))
            .build();
        bob_client.add_relay(&url).await.unwrap();
        bob_client.connect().await;
        let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_identity(test_identity(&bob, "bob"))
            .unwrap()
            .run(bob_client)
            .await
            .unwrap();

        // Let the start-up catch-up finish, so only the live path can deliver the burst.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                rx.recv().await,
                Some(ChannelRunnerEvent::CreationEventReceived)
            ) {}
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Bob's consumer doesn't drain while the burst lands, so the runner stalls on a full
        // event queue and its live receiver overflows.
        let mut sends = tokio::task::JoinSet::new();
        for i in 0..MESSAGES {
            let (client, channel_keys, alice) =
                (alice_client.clone(), channel_keys.clone(), alice.clone());
            sends.spawn(async move {
                let message = ChannelMessageDraft::text(format!("burst {i}"), vec![])
                    .prepare(&alice)
                    .await
                    .unwrap();
                send_prepared_message(&client, &channel_keys, message, None)
                    .await
                    .unwrap();
            });
        }
        while sends.join_next().await.is_some() {}
        tokio::time::sleep(Duration::from_millis(500)).await;

        let mut seen = HashSet::new();
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while seen.len() < MESSAGES {
                if let Some(ChannelRunnerEvent::ChatMessage { content, .. }) = rx.recv().await {
                    seen.insert(content);
                }
            }
        })
        .await;
        assert_eq!(seen.len(), MESSAGES);
    }

    #[tokio::test]
    async fn a_creation_publish_no_relay_took_is_tried_again() {
        let accept = Arc::new(AtomicBool::new(false));
        let relay = LocalRelay::new(RelayBuilder::default().write_policy(ToggleWritePolicy {
            accept: accept.clone(),
        }));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x1d; 16]));
        let alice = Keys::generate();
        let init = build_creation(&alice, "alice-init", 1_700_000_000).await;
        let (_handle, mut rx) = ChannelRunner::new(channel_keys)
            .with_init_event(init)
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(connected_client(&url).await)
            .await
            .unwrap();
        // The relay turned the first publish away and takes the retry.
        accept.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                rx.recv().await,
                Some(ChannelRunnerEvent::CreationEventReceived)
            ) {}
        })
        .await
        .expect("the creator published its creation event on a retry");
    }

    #[tokio::test]
    async fn a_creator_with_a_dead_relay_still_creates_the_channel() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let client = Client::builder().build();
        client.add_relay(&url).await.unwrap();
        // Nothing listens on port 1, so this relay never connects.
        client.add_relay("ws://127.0.0.1:1").await.unwrap();
        client.connect().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x1e; 16]));
        let alice = Keys::generate();
        let init = build_creation(&alice, "alice-init", 1_700_000_000).await;
        let (_handle, mut rx) = ChannelRunner::new(channel_keys)
            .with_init_event(init)
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(client)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                rx.recv().await,
                Some(ChannelRunnerEvent::CreationEventReceived)
            ) {}
        })
        .await
        .expect("the live relay alone is enough to create the channel");
    }

    #[tokio::test]
    async fn the_database_scan_finds_an_old_creation_event() {
        use nostr_sdk::prelude::{MemoryDatabase, MemoryDatabaseOptions};
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x20; 16]));
        let key = ConversationKey::new(channel_keys.shared_secret);
        let client = Client::builder()
            .database(MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: None,
            }))
            .build();
        let alice = Keys::generate();
        let creation = build_creation(&alice, "alice-init", 1_000).await;
        let wrap = |inner: &Event, at: u64| {
            EventBuilder::new(
                Kind::Custom(4),
                encrypt_inner_event(inner, &channel_keys).unwrap(),
            )
            .custom_created_at(Timestamp::from_secs(at))
            .tag(Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
                [channel_keys.channel_id_hex()],
            ))
            .sign_with_keys(&Keys::generate())
            .unwrap()
        };
        let creation_outer = wrap(&creation, 1_000);
        client.database().save_event(&creation_outer).await.unwrap();
        for i in 0..5u64 {
            let chat = ChannelMessageDraft::text(format!("m{i}"), vec![])
                .prepare(&alice)
                .await
                .unwrap();
            client
                .database()
                .save_event(&wrap(&chat, 2_000 + i))
                .await
                .unwrap();
        }
        let found = database_creation(
            &client,
            &channel_keys.channel_id_hex(),
            &key,
            &CreationRules::default(),
        )
        .await;
        assert_eq!(found.map(|event| event.id), Some(creation_outer.id));
    }

    #[tokio::test]
    async fn replay_complete_waits_for_a_full_first_read() {
        let refusals = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let relay = LocalRelay::new(
            RelayBuilder::default()
                .default_filter_limit(PAGED_QUERY_LIMIT * 2)
                .query_policy(RefuseFirstPages { refusals }),
        );
        relay.run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x1f; 16]));
        let started = tokio::time::Instant::now();
        let (_handle, mut rx) = ChannelRunner::new(channel_keys)
            .with_identity(test_identity(&Keys::generate(), "bob"))
            .unwrap()
            .run(connected_client(&url).await)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(rx.recv().await, Some(ChannelRunnerEvent::ReplayComplete)) {}
        })
        .await
        .expect("a later read completes");
        // The first read was refused, so the replay ends only after the retry a second later.
        assert!(started.elapsed() >= INITIAL_READ_RETRY);
    }

    #[tokio::test]
    async fn fetch_init_event_with_no_relay_to_read_is_an_error() {
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x1b; 16]));
        let result = ChannelRunner::new(channel_keys)
            .fetch_init_event(&Client::builder().build())
            .await;
        assert!(result.is_err(), "an unread history isn't an empty one");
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

        // The relay rejects the first publish, so the runner must not mark the inner id seen.
        // nostr-sdk's own database already drops a repeat of the rejected outer event, so the
        // case that matters is a retry that wraps the same inner event in a new outer event.
        let outcome = handle.publish_prepared(inner.clone()).await.unwrap();
        assert!(!outcome.any_relay_success());

        // Now relay accepts writes and the same inner event lands in a new outer event.
        accept.store(true, Ordering::SeqCst);
        let peer_client = connected_client(&url).await;
        let out = send_prepared_message(&peer_client, &channel_keys, inner.clone(), None)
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

        // Once an accepted publish succeeds, a peer re-wrapping that inner event IS suppressed.
        let accepted_inner = ChannelMessageDraft::text("accepted now", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let accepted_id: EventId = accepted_inner.id.into();
        let accepted_outcome = handle
            .publish_prepared(accepted_inner.clone())
            .await
            .unwrap();
        assert!(accepted_outcome.any_relay_success());
        send_prepared_message(&peer_client, &channel_keys, accepted_inner, None)
            .await
            .unwrap();
        let sentinel = ChannelMessageDraft::text("sentinel", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let sentinel_id: EventId = sentinel.id.into();
        send_prepared_message(&peer_client, &channel_keys, sentinel, None)
            .await
            .unwrap();

        let mut saw_accepted_rewrap = false;
        let mut saw_sentinel = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_sentinel {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ChannelRunnerEvent::ChatMessage { message_id, .. }))
                    if message_id == accepted_id =>
                {
                    saw_accepted_rewrap = true;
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
        assert!(saw_sentinel);
        assert!(
            !saw_accepted_rewrap,
            "accepted publish must still suppress subsequent re-wrapped copies"
        );
    }

    #[test]
    fn extract_e_tag_rejects_malformed_first_tag_and_strict_e_tags_enforces_bounds() {
        let keys = Keys::generate();
        let valid_hex = nostr_sdk::EventId::all_zeros().to_hex();

        let malformed_first = EventBuilder::new(Kind::Custom(9002), "")
            .tag(Tag::custom(TagKind::e(), vec!["not-hex".to_string()]))
            .tag(Tag::custom(TagKind::e(), vec![valid_hex.clone()]))
            .build(keys.public_key())
            .sign_with_keys(&keys)
            .unwrap();
        assert_eq!(
            extract_e_tag(&malformed_first),
            None,
            "extract_e_tag must inspect the first e-tag instead of skipping malformed ones"
        );
        assert!(
            extract_strict_e_tags(&malformed_first, 64).is_err(),
            "extract_strict_e_tags must reject any malformed e-tag"
        );

        let mut builder = EventBuilder::new(Kind::Custom(9002), "");
        for _ in 0..3 {
            builder = builder.tag(Tag::custom(TagKind::e(), vec![valid_hex.clone()]));
        }
        let three_tags = builder
            .build(keys.public_key())
            .sign_with_keys(&keys)
            .unwrap();
        assert_eq!(extract_strict_e_tags(&three_tags, 3).unwrap().len(), 3);
        assert!(extract_strict_e_tags(&three_tags, 2).is_err());

        let no_tags = EventBuilder::new(Kind::Custom(9002), "")
            .build(keys.public_key())
            .sign_with_keys(&keys)
            .unwrap();
        assert!(extract_strict_e_tags(&no_tags, 64).is_err());
    }

    #[test]
    fn decrypt_inner_event_rejects_oversized_outer_content_before_decoding() {
        let keys = Keys::generate();
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x16; 16]));
        let conversation_key = ConversationKey::new(channel_keys.shared_secret);
        let oversized = "A".repeat(87_473);
        let outer = EventBuilder::new(Kind::Custom(4), oversized)
            .build(keys.public_key())
            .sign_with_keys(&keys)
            .unwrap();
        let err = decrypt_inner_event(&outer, &conversation_key).unwrap_err();
        assert!(
            err.to_string().contains("NIP-44 max size"),
            "expected pre-decode NIP-44 max-size rejection, got: {err}"
        );
    }

    #[test]
    fn decrypt_inner_event_hides_decrypted_plaintext_on_json_error() {
        let keys = Keys::generate();
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x18; 16]));
        let conversation_key = ConversationKey::new(channel_keys.shared_secret);
        let secret_marker = "super-secret-plaintext-marker";
        // Wrong type for numeric `created_at` causes raw serde_json::Error to echo the
        // string value verbatim; our sanitized error must not leak it.
        let plaintext = format!("{{\"created_at\": \"{secret_marker}\"}}");
        let ciphertext = v2::encrypt_to_bytes(&conversation_key, plaintext.as_bytes()).unwrap();
        let outer = EventBuilder::new(Kind::Custom(4), BASE64.encode(ciphertext))
            .build(keys.public_key())
            .sign_with_keys(&keys)
            .unwrap();
        let err = decrypt_inner_event(&outer, &conversation_key).unwrap_err();
        assert!(
            !err.to_string().contains(secret_marker),
            "JSON parse error must not echo decrypted plaintext, got: {err}"
        );
    }

    #[tokio::test]
    async fn memory_database_with_events_delivers_preexisting_relay_events() {
        use nostr_sdk::prelude::{MemoryDatabase, MemoryDatabaseOptions};

        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x19; 16]));

        let alice = Keys::generate();
        let bob = Keys::generate();
        let alice_client = connected_client(&url).await;

        let init = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"ev-db"}"#)
            .build(alice.public_key())
            .sign_with_keys(&alice)
            .unwrap();
        let msg = ChannelMessageDraft::text("stored-db-preexisting", vec![])
            .prepare(&alice)
            .await
            .unwrap();
        let msg_id: EventId = msg.id.into();
        send_prepared_message(&alice_client, &channel_keys, init, None)
            .await
            .unwrap();
        send_prepared_message(&alice_client, &channel_keys, msg, None)
            .await
            .unwrap();

        let db = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        });
        let bob_client = Client::builder().database(db).build();
        bob_client.add_relay(&url).await.unwrap();
        bob_client.connect().await;

        let bob_fallback_init = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"bob"}"#)
            .build(bob.public_key())
            .sign_with_keys(&bob)
            .unwrap();
        let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_identity(test_identity(&bob, "bob"))
            .unwrap()
            .with_init_event(bob_fallback_init)
            .run(bob_client)
            .await
            .unwrap();

        let mut saw_creation = false;
        let mut msg_deliveries = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining.min(Duration::from_millis(300)), rx.recv()).await {
                Ok(Some(ChannelRunnerEvent::CreationEventReceived)) => saw_creation = true,
                Ok(Some(ChannelRunnerEvent::ChatMessage { message_id, .. }))
                    if message_id == msg_id =>
                {
                    msg_deliveries += 1;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    if saw_creation && msg_deliveries > 0 {
                        break;
                    }
                }
            }
        }

        assert!(saw_creation, "expected CreationEventReceived");
        assert_eq!(
            msg_deliveries, 1,
            "pre-existing relay event must be delivered exactly once on event-storing DB"
        );
    }

    #[tokio::test]
    async fn shared_client_isolates_concurrent_channels() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let chan_a = ChannelKeys::from_channel_secret(&ChannelSecret([0x2A; 16]));
        let chan_b = ChannelKeys::from_channel_secret(&ChannelSecret([0x2B; 16]));

        let alice = Keys::generate();
        let bob = Keys::generate();
        let shared_client = connected_client(&url).await;
        let peer_client = connected_client(&url).await;

        let (_handle_a, rx_a) = ChannelRunner::new(chan_a.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(shared_client.clone())
            .await
            .unwrap();
        let (_handle_b, rx_b) = ChannelRunner::new(chan_b.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(shared_client.clone())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        let msg_a = ChannelMessageDraft::text("only-for-a", vec![])
            .prepare(&bob)
            .await
            .unwrap();
        let msg_b = ChannelMessageDraft::text("only-for-b", vec![])
            .prepare(&bob)
            .await
            .unwrap();
        let id_a: EventId = msg_a.id.into();
        let id_b: EventId = msg_b.id.into();

        send_prepared_message(&peer_client, &chan_a, msg_a, None)
            .await
            .unwrap();
        send_prepared_message(&peer_client, &chan_b, msg_b, None)
            .await
            .unwrap();

        let collect_ids = |mut rx: mpsc::Receiver<ChannelRunnerEvent>, target: EventId| async move {
            let mut ids = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem.min(Duration::from_millis(250)), rx.recv()).await {
                    Ok(Some(ChannelRunnerEvent::ChatMessage { message_id, .. })) => {
                        ids.push(message_id);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => {
                        if ids.contains(&target) {
                            break;
                        }
                    }
                }
            }
            ids
        };

        let (ids_a, ids_b) = tokio::join!(collect_ids(rx_a, id_a), collect_ids(rx_b, id_b));
        assert_eq!(
            ids_a,
            vec![id_a],
            "channel A must only receive channel A messages"
        );
        assert_eq!(
            ids_b,
            vec![id_b],
            "channel B must only receive channel B messages"
        );
    }

    #[tokio::test]
    async fn concurrent_fetch_on_a_shared_client_does_not_steal_live_events() {
        use nostr_sdk::prelude::{ReqExitPolicy, StreamExt};

        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x2C; 16]));
        let alice = Keys::generate();
        let bob = Keys::generate();
        let shared_client = connected_client(&url).await;
        let peer_client = connected_client(&url).await;

        // A fetch on the same client, the way a backfill or a lobby lookup runs one, is open
        // when a live event arrives. nostr-sdk tags each event with only one subscription, and
        // the relay usually serves the older fetch subscription first, so a runner that
        // matched on its own subscription id would usually miss the event.
        let mut fetch = shared_client
            .pool()
            .stream_events(
                fetch::channel_filter(&channel_keys.channel_id_hex()),
                Duration::from_secs(5),
                ReqExitPolicy::WaitDurationAfterEOSE(Duration::from_secs(2)),
            )
            .await
            .unwrap();
        let live_seen_by_fetch = tokio::spawn(async move {
            let mut ids = Vec::new();
            while let Some(event) = fetch.next().await {
                ids.push(event.id);
            }
            ids
        });

        let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(shared_client.clone())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        let live = ChannelMessageDraft::text("live during fetch", vec![])
            .prepare(&bob)
            .await
            .unwrap();
        let live_id: EventId = live.id.into();
        let live_outer = send_prepared_message(&peer_client, &channel_keys, live, None)
            .await
            .unwrap()
            .val;

        let delivered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(ChannelRunnerEvent::ChatMessage { message_id, .. })
                        if message_id == live_id =>
                    {
                        break true
                    }
                    Some(_) => {}
                    None => break false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            live_seen_by_fetch.await.unwrap().contains(&live_outer),
            "the fetch must see the live event"
        );
        assert!(
            delivered,
            "the runner must deliver an event a concurrent fetch also saw"
        );
    }

    #[tokio::test]
    async fn rejected_dispatch_is_purged_from_event_storing_database() {
        use nostr_sdk::prelude::{MemoryDatabase, MemoryDatabaseOptions};

        let accept = Arc::new(AtomicBool::new(true));
        let relay = LocalRelay::new(RelayBuilder::default().write_policy(ToggleWritePolicy {
            accept: accept.clone(),
        }));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x17; 16]));
        let conversation_key = ConversationKey::new(channel_keys.shared_secret);

        let alice = Keys::generate();
        let db = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        });
        let client = Client::builder().database(db).build();
        client.add_relay(&url).await.unwrap();
        client.connect().await;

        let (handle, _rx) = ChannelRunner::new(channel_keys.clone())
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(client.clone())
            .await
            .unwrap();
        let stored_inner_ids = || async {
            let filter = fetch::channel_filter(&channel_keys.channel_id_hex());
            let stored = client.database().query(filter).await.unwrap();
            stored
                .iter()
                .filter_map(|outer| decrypt_inner_event(outer, &conversation_key).ok())
                .map(|inner| EventId::from(inner.id))
                .collect::<Vec<_>>()
        };

        // An accepted dispatch shows the client is connected and keeps what it sends.
        let accepted = handle
            .dispatch_signed(ChannelMessageDraft::text("accepted dispatch", vec![]))
            .await
            .unwrap();
        assert!(stored_inner_ids().await.contains(&accepted.inner_event_id));

        accept.store(false, Ordering::SeqCst);
        let rejected = ChannelMessageDraft::text("rejected dispatch", vec![])
            .prepare(handle.signing_keys())
            .await
            .unwrap();
        let rejected_id: EventId = rejected.id.into();
        let res = handle.dispatch_prepared(rejected).await;
        assert!(res.is_err(), "dispatch must fail when relay rejects");

        let stored = stored_inner_ids().await;
        assert!(stored.contains(&accepted.inner_event_id));
        assert!(
            !stored.contains(&rejected_id),
            "rejected outer event must be purged from local DB so restart/sync cannot replay it"
        );
    }

    #[derive(Debug)]
    struct CountingKindZeroPolicy {
        kind_zero_queries: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl nostr_relay_builder::prelude::QueryPolicy for CountingKindZeroPolicy {
        fn admit_query<'a>(
            &'a self,
            query: &'a Filter,
            _addr: &'a std::net::SocketAddr,
        ) -> BoxedFuture<'a, PolicyResult> {
            if query
                .kinds
                .as_ref()
                .is_some_and(|kinds| kinds.contains(&Kind::Metadata))
            {
                self.kind_zero_queries.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async { PolicyResult::Accept })
        }
    }

    #[tokio::test]
    async fn external_profile_fetch_disabled_never_queries_relay_for_kind_zero() {
        let kind_zero_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let relay = LocalRelay::new(
            RelayBuilder::default().query_policy(CountingKindZeroPolicy {
                kind_zero_queries: kind_zero_queries.clone(),
            }),
        );
        relay.run().await.unwrap();
        let url = relay.url().await;

        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x18; 16]));
        let alice = Keys::generate();
        let bob = Keys::generate();

        // Bob publishes a public kind-0 profile on the relay so an external fetch
        // would succeed if attempted.
        let bob_client = connected_client(&url).await;
        let bob_meta = Metadata::new().name("bob-public");
        let bob_kind0 = EventBuilder::metadata(&bob_meta)
            .build(bob.public_key())
            .sign(&bob)
            .await
            .unwrap();
        bob_client.send_event(&bob_kind0).await.unwrap();

        let alice_client = connected_client(&url).await;
        let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
            .with_external_profile_fetch(false)
            .with_identity(test_identity(&alice, "alice"))
            .unwrap()
            .run(alice_client)
            .await
            .unwrap();

        // Bob posts an encrypted message in the channel (cache miss for Bob's profile).
        let bob_msg = ChannelMessageDraft::text("hi from bob", vec![])
            .prepare(&bob)
            .await
            .unwrap();
        send_outer_with_created_at(&bob_client, &channel_keys, bob_msg, 1_700_000_010).await;

        let saw_bob_msg = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if let ChannelRunnerEvent::ChatMessage { author, .. } = ev {
                    if author == bob.public_key().into() {
                        return true;
                    }
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(saw_bob_msg, "expected bob's channel message");

        // Give any spawned background profile task time to run.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            kind_zero_queries.load(Ordering::SeqCst),
            0,
            "with_external_profile_fetch(false) must never send kind-0 REQ queries to relays"
        );
    }
}
