//! Bounded reads of a channel's history. Anyone who knows a channel's public `h` tag can post
//! outer events to it. Only events that decrypt under the channel key count against a read's
//! budget or enter its result, so junk from outsiders can't push real events out. The walk in
//! [`super::walk`] bounds the pages, and the timeout bounds the time spent skipping junk.

use super::walk::{walk_database, walk_relays, Walked};
use super::{decrypt_inner_event, matches_channel, MAX_OUTER_CONTENT_BASE64_LEN};
use nostr_sdk::nips::nip44::v2::ConversationKey;
use nostr_sdk::prelude::Events;
use nostr_sdk::{Client, Event};
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::time::Duration;

pub(crate) use super::walk::channel_filter;

/// Most outer events one read keeps.
const MAX_FETCHED_EVENTS: usize = 10_000;

/// Most outer event bytes one read keeps.
const MAX_FETCHED_BYTES: usize = 32 * 1024 * 1024;

/// Bytes an outer event takes beyond its content and tags: id, pubkey, signature, kind and
/// timestamp.
const EVENT_OVERHEAD_BYTES: usize = 256;

/// Most tag bytes an outer event may carry. A member's outer event holds an `h` tag and at
/// most an expiration tag.
const MAX_TAG_BYTES: usize = 4 * 1024;

/// The largest outer event a read looks at. A larger one can't come from a member, so the
/// read passes it over before decrypting anything.
const MAX_EVENT_BYTES: usize = EVENT_OVERHEAD_BYTES + MAX_OUTER_CONTENT_BASE64_LEN + MAX_TAG_BYTES;

/// The newest part of a channel's history that fits the budget.
pub(crate) struct History {
    /// Outer events that decrypt under the channel key.
    pub events: Events,
    /// The read may have missed events, because the budget ran out, a source failed or timed
    /// out, or junk crowded a second.
    pub cut_short: bool,
}

/// Keeps the outer events that decrypt under the channel key until the budget runs out.
struct Keeper<'a> {
    channel_id_hex: &'a str,
    key: &'a ConversationKey,
    budget: FetchBudget,
    events: Events,
    dropped: bool,
}

impl<'a> Keeper<'a> {
    fn new(channel_id_hex: &'a str, key: &'a ConversationKey) -> Self {
        Self {
            channel_id_hex,
            key,
            budget: FetchBudget::new(MAX_FETCHED_EVENTS, MAX_FETCHED_BYTES),
            events: Events::new(&channel_filter(channel_id_hex)),
            dropped: false,
        }
    }

    fn visit(&mut self, event: Event) -> ControlFlow<()> {
        let size = event_size(&event);
        if size > MAX_EVENT_BYTES || !belongs_to_channel(&event, self.channel_id_hex, self.key) {
            return ControlFlow::Continue(());
        }
        if self.events.contains(&event) {
            return ControlFlow::Continue(());
        }
        match self.budget.admit(size) {
            Admit::Keep => {
                self.events.insert(event);
            }
            // Smaller events may still fit, so the read carries on.
            Admit::TooBig => self.dropped = true,
            Admit::Full => {
                tracing::warn!(
                    kept = self.events.len(),
                    "channel history is over the read budget, so the read keeps the newest part"
                );
                self.dropped = true;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    fn finish(self, walked: Walked) -> History {
        History {
            events: self.events,
            cut_short: self.dropped || walked != Walked::Complete,
        }
    }
}

/// Reads the channel's history from every relay, newest first, and keeps the events that
/// decrypt under the channel key until the budget runs out.
pub(crate) async fn fetch_channel_history(
    client: &Client,
    channel_id_hex: &str,
    conversation_key: &ConversationKey,
    timeout: Duration,
) -> History {
    let mut keeper = Keeper::new(channel_id_hex, conversation_key);
    let walked = walk_relays(client, channel_id_hex, timeout, |event| keeper.visit(event)).await;
    keeper.finish(walked)
}

/// Reads the channel's history from the local database a page at a time, newest first, and
/// keeps the events that decrypt under the channel key until the budget runs out.
pub(crate) async fn read_local_history(
    client: &Client,
    channel_id_hex: &str,
    conversation_key: &ConversationKey,
) -> History {
    let mut keeper = Keeper::new(channel_id_hex, conversation_key);
    let walked = walk_database(client, channel_id_hex, |event| keeper.visit(event)).await;
    keeper.finish(walked)
}

/// The events a lookup was after.
pub(crate) struct Lookup {
    /// Each matching outer event with its decrypted inner event.
    pub found: Vec<(Event, Event)>,
    /// `done` returned true, or the lookup read every relay to its oldest event and kept
    /// every match.
    pub complete: bool,
}

/// Walks the channel's whole history on every relay, newest first, and keeps the events whose
/// inner event `wanted` accepts, one per inner event. It stops once `done` returns true. A relay that caps each
/// query, a long honest history and junk from outsiders can't hide an older event this way.
pub(crate) async fn find_channel_events(
    client: &Client,
    channel_id_hex: &str,
    conversation_key: &ConversationKey,
    timeout: Duration,
    mut wanted: impl FnMut(&Event) -> bool,
    mut done: impl FnMut(&[(Event, Event)]) -> bool,
) -> Lookup {
    let mut found: Vec<(Event, Event)> = Vec::new();
    let mut found_ids = HashSet::new();
    let mut found_inner_ids = HashSet::new();
    let mut budget = FetchBudget::new(MAX_FETCHED_EVENTS, MAX_FETCHED_BYTES);
    let mut dropped = false;
    let walked = walk_relays(client, channel_id_hex, timeout, |event| {
        let size = event_size(&event);
        if size > MAX_EVENT_BYTES || found_ids.contains(&event.id) {
            return ControlFlow::Continue(());
        }
        let Ok(inner) = decrypt_inner_event(&event, conversation_key) else {
            return ControlFlow::Continue(());
        };
        // Anyone with the channel key can wrap one inner event many times, so each inner
        // event counts once.
        if !wanted(&inner) || found_inner_ids.contains(&inner.id) {
            return ControlFlow::Continue(());
        }
        // The outer event's size bounds the inner event's too.
        match budget.admit(size) {
            Admit::Keep => {
                found_ids.insert(event.id);
                found_inner_ids.insert(inner.id);
                found.push((event, inner));
            }
            Admit::TooBig => dropped = true,
            Admit::Full => {
                dropped = true;
                return ControlFlow::Break(());
            }
        }
        if done(&found) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await;
    let complete = walked != Walked::Partial && !dropped;
    if !complete {
        tracing::warn!(
            found = found.len(),
            "channel lookup couldn't vouch that it read the whole history"
        );
    }
    Lookup { found, complete }
}

/// Whether an outer event carries the channel's `h` tag and decrypts under its key. Anything
/// else could come from anyone, so it never counts against a budget.
fn belongs_to_channel(event: &Event, channel_id_hex: &str, key: &ConversationKey) -> bool {
    matches_channel(event, channel_id_hex) && decrypt_inner_event(event, key).is_ok()
}

/// The bytes an outer event holds in memory, counted from its field lengths.
fn event_size(event: &Event) -> usize {
    let tag_bytes: usize = event
        .tags
        .iter()
        .map(|tag| tag.as_slice().iter().map(String::len).sum::<usize>())
        .sum();
    EVENT_OVERHEAD_BYTES + event.content.len() + tag_bytes
}

#[derive(Debug, PartialEq)]
enum Admit {
    Keep,
    /// The event is larger than the bytes left, but a smaller one may still fit.
    TooBig,
    /// No event fits anymore.
    Full,
}

struct FetchBudget {
    events_left: usize,
    bytes_left: usize,
}

impl FetchBudget {
    fn new(max_events: usize, max_bytes: usize) -> Self {
        Self {
            events_left: max_events,
            bytes_left: max_bytes,
        }
    }

    /// Takes an event of `size` bytes out of the budget when it fits.
    fn admit(&mut self, size: usize) -> Admit {
        if self.events_left == 0 || self.bytes_left == 0 {
            return Admit::Full;
        }
        if size > self.bytes_left {
            return Admit::TooBig;
        }
        self.events_left -= 1;
        self.bytes_left -= size;
        Admit::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::super::encrypt_inner_event;
    use super::*;
    use crate::channel::{ChannelKeys, ChannelSecret};
    use nostr_relay_builder::prelude::{LocalRelay, RateLimit, RelayBuilder};
    use nostr_sdk::{
        Alphabet, EventBuilder, Keys, Kind, RelayUrl, SingleLetterTag, Tag, TagKind, Timestamp,
    };

    /// A relay that takes floods: no rate limit and room for many queries.
    async fn flood_relay() -> LocalRelay {
        let relay = LocalRelay::new(RelayBuilder::default().rate_limit(RateLimit {
            max_reqs: 500,
            notes_per_minute: u32::MAX,
        }));
        relay.run().await.unwrap();
        relay
    }

    async fn client_for(urls: &[RelayUrl]) -> Client {
        let client = Client::builder().build();
        for url in urls {
            client.add_relay(url).await.unwrap();
        }
        client.connect().await;
        client
    }

    /// Stores `events` on the relay at `url`, a few hundred at a time.
    async fn store(client: &Client, url: &RelayUrl, events: Vec<Event>) {
        let mut events = events.into_iter().peekable();
        while events.peek().is_some() {
            let mut sends = tokio::task::JoinSet::new();
            for event in events.by_ref().take(500) {
                let client = client.clone();
                let url = url.clone();
                sends.spawn(async move { client.send_event_to([url], &event).await });
            }
            while let Some(out) = sends.join_next().await {
                assert!(!out.unwrap().unwrap().success.is_empty());
            }
        }
    }

    struct Channel {
        keys: ChannelKeys,
        id: String,
        key: ConversationKey,
    }

    fn channel(byte: u8) -> Channel {
        let keys = ChannelKeys::from_channel_secret(&ChannelSecret([byte; 16]));
        Channel {
            id: keys.channel_id_hex(),
            key: ConversationKey::new(keys.shared_secret),
            keys,
        }
    }

    fn note(content: &str, created_at: u64) -> Event {
        EventBuilder::text_note(content)
            .custom_created_at(Timestamp::from_secs(created_at))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    fn junk(channel: &Channel, created_at: u64) -> Event {
        outer(&channel.id, "x".repeat(64), created_at)
    }

    async fn lookup(client: &Client, channel: &Channel, wanted: &Event) -> Lookup {
        find_channel_events(
            client,
            &channel.id,
            &channel.key,
            Duration::from_secs(30),
            |inner| inner.id == wanted.id,
            |found| !found.is_empty(),
        )
        .await
    }

    fn outer(channel_id_hex: &str, content: String, created_at: u64) -> Event {
        EventBuilder::new(Kind::Custom(4), content)
            .custom_created_at(Timestamp::from_secs(created_at))
            .tag(Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
                [channel_id_hex],
            ))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    fn wrapped(channel_keys: &ChannelKeys, inner: &Event, created_at: u64) -> Event {
        let content = encrypt_inner_event(inner, channel_keys).unwrap();
        outer(&channel_keys.channel_id_hex(), content, created_at)
    }

    #[test]
    fn budget_stops_at_the_event_count() {
        let mut budget = FetchBudget::new(2, usize::MAX);
        assert_eq!(budget.admit(10), Admit::Keep);
        assert_eq!(budget.admit(10), Admit::Keep);
        assert_eq!(budget.admit(10), Admit::Full);
    }

    #[test]
    fn budget_passes_over_an_event_too_big_for_the_bytes_left() {
        let mut budget = FetchBudget::new(usize::MAX, 250);
        assert_eq!(budget.admit(100), Admit::Keep);
        assert_eq!(budget.admit(200), Admit::TooBig);
        assert_eq!(budget.admit(100), Admit::Keep);
        assert_eq!(budget.admit(50), Admit::Keep);
        assert_eq!(budget.admit(1), Admit::Full);
    }

    #[test]
    fn event_size_counts_content_and_tags() {
        let small = outer("aa", "x".into(), 1);
        let large = outer("aa", "x".repeat(1_001), 1);
        assert_eq!(event_size(&large) - event_size(&small), 1_000);
    }

    #[test]
    fn only_events_that_decrypt_belong_to_the_channel() {
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x31; 16]));
        let id = channel_keys.channel_id_hex();
        let key = ConversationKey::new(channel_keys.shared_secret);
        let inner = EventBuilder::text_note("hi")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert!(belongs_to_channel(
            &wrapped(&channel_keys, &inner, 1),
            &id,
            &key
        ));
        assert!(!belongs_to_channel(
            &outer(&id, "x".repeat(8), 1),
            &id,
            &key
        ));
        let other = ChannelKeys::from_channel_secret(&ChannelSecret([0x32; 16]));
        assert!(!belongs_to_channel(&wrapped(&other, &inner, 1), &id, &key));
    }

    #[tokio::test]
    async fn history_fetch_passes_over_an_event_with_oversized_tags() {
        let relay = LocalRelay::new(RelayBuilder::default());
        relay.run().await.unwrap();
        let url = relay.url().await;
        let client = client_for(std::slice::from_ref(&url)).await;
        let channel = channel(0x34);
        let real = wrapped(&channel.keys, &note("real", 1_000), 1_000);
        // Tiny content and almost 2 MB of tags, sent after the real event.
        let bloated = EventBuilder::new(Kind::Custom(4), "x")
            .custom_created_at(Timestamp::from_secs(2_000))
            .tag(Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
                [channel.id.as_str()],
            ))
            .tags(
                (0..1_900)
                    .map(|i| Tag::custom(TagKind::custom(format!("t{i}")), ["y".repeat(1_000)])),
            )
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert!(event_size(&bloated) > MAX_EVENT_BYTES);
        store(&client, &url, vec![real.clone(), bloated]).await;

        let history =
            fetch_channel_history(&client, &channel.id, &channel.key, Duration::from_secs(10))
                .await;
        let kept: Vec<_> = history.events.iter().map(|event| event.id).collect();
        assert_eq!(kept, [real.id]);
        assert!(!history.cut_short);
    }

    /// 10,000 small junk events and 383 junk events of the largest size a member decrypts
    /// come back ahead of everything older, since relays send newest first and cap each query
    /// at 500 events.
    #[tokio::test(flavor = "multi_thread")]
    async fn junk_newer_than_real_events_never_hides_them() {
        const SMALL_JUNK: u64 = 10_000;
        const LARGE_JUNK: u64 = 383;

        let relay = flood_relay().await;
        let url = relay.url().await;
        let client = client_for(std::slice::from_ref(&url)).await;
        let channel = channel(0x33);
        let creation = EventBuilder::new(Kind::ChannelCreation, "real")
            .custom_created_at(Timestamp::from_secs(1_000))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let register = note("register", 1_001);
        let real = [
            wrapped(&channel.keys, &creation, 1_000),
            wrapped(&channel.keys, &register, 1_001),
        ];
        let mut events = real.to_vec();
        // Junk from many throwaway keys, as anyone who sees the `h` tag can post.
        events.extend((0..SMALL_JUNK).map(|i| junk(&channel, 2_000 + i)));
        events.extend((0..LARGE_JUNK).map(|i| {
            outer(
                &channel.id,
                "x".repeat(MAX_OUTER_CONTENT_BASE64_LEN),
                20_000 + i,
            )
        }));
        store(&client, &url, events).await;

        let creation_lookup = find_channel_events(
            &client,
            &channel.id,
            &channel.key,
            Duration::from_secs(30),
            |inner| inner.kind == Kind::ChannelCreation,
            |_| false,
        )
        .await;
        assert!(creation_lookup.complete);
        assert_eq!(creation_lookup.found.len(), 1);
        assert_eq!(creation_lookup.found[0].1.id, creation.id);

        // `ChannelRunner::fetch_init_event` runs the same lookup.
        let probed = super::super::ChannelRunner::new(channel.keys.clone())
            .fetch_init_event(&client)
            .await
            .unwrap()
            .expect("the creation event is still found");
        assert_eq!(probed.id, creation.id);

        let register_lookup = lookup(&client, &channel, &register).await;
        assert!(register_lookup.complete);
        assert_eq!(register_lookup.found[0].1.id, register.id);

        // A history read skips the junk and keeps exactly the two real events.
        let history =
            fetch_channel_history(&client, &channel.id, &channel.key, Duration::from_secs(30))
                .await;
        let kept: HashSet<_> = history.events.iter().map(|event| event.id).collect();
        assert_eq!(kept, real.iter().map(|event| event.id).collect());
        assert!(!history.cut_short);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_crowded_second_makes_a_read_incomplete() {
        let relay = flood_relay().await;
        let url = relay.url().await;
        let client = client_for(std::slice::from_ref(&url)).await;
        let channel = channel(0x35);
        let register = note("register", 1_000);
        let mut events = vec![wrapped(&channel.keys, &register, 1_000)];
        // 510 junk events share the real event's second, so a page of 500 can't hold them all.
        events.extend((0..510).map(|_| junk(&channel, 1_000)));
        store(&client, &url, events).await;

        assert!(!lookup(&client, &channel, &note("absent", 1)).await.complete);
        let history =
            fetch_channel_history(&client, &channel.id, &channel.key, Duration::from_secs(30))
                .await;
        assert!(history.cut_short);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_with_a_small_limit_cant_hide_a_crowded_second() {
        // The relay serves 50 events a query, and 60 sit in one second with nothing older.
        let relay = LocalRelay::new(RelayBuilder::default().max_filter_limit(50).rate_limit(
            RateLimit {
                max_reqs: 500,
                notes_per_minute: u32::MAX,
            },
        ));
        relay.run().await.unwrap();
        let url = relay.url().await;
        let client = client_for(std::slice::from_ref(&url)).await;
        let channel = channel(0x38);
        store(
            &client,
            &url,
            (0..60).map(|_| junk(&channel, 1_000)).collect(),
        )
        .await;

        assert!(!lookup(&client, &channel, &note("absent", 1)).await.complete);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn outsider_junk_in_one_second_doesnt_block_a_read() {
        let relay = flood_relay().await;
        let url = relay.url().await;
        let client = client_for(std::slice::from_ref(&url)).await;
        let channel = channel(0x39);
        let real = wrapped(&channel.keys, &note("real", 2_000), 2_000);
        let mut events = vec![real.clone()];
        events.extend((0..150).map(|_| junk(&channel, 1)));
        store(&client, &url, events).await;

        let history =
            fetch_channel_history(&client, &channel.id, &channel.key, Duration::from_secs(10))
                .await;
        assert!(!history.cut_short);
        assert_eq!(
            history
                .events
                .iter()
                .map(|event| event.id)
                .collect::<Vec<_>>(),
            [real.id]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dead_relay_doesnt_block_a_read_another_relay_completes() {
        let live = flood_relay().await;
        let live_url = live.url().await;
        // Nothing listens on port 1, so this relay never connects.
        let dead: RelayUrl = "ws://127.0.0.1:1".parse().unwrap();
        let client = client_for(&[live_url.clone(), dead]).await;
        let channel = channel(0x3a);
        let real = note("real", 1_000);
        store(
            &client,
            &live_url,
            vec![wrapped(&channel.keys, &real, 1_000)],
        )
        .await;

        let found = lookup(&client, &channel, &real).await;
        assert!(found.complete);
        assert!(lookup(&client, &channel, &note("absent", 1)).await.complete);
    }

    #[tokio::test]
    async fn a_lookup_keeps_each_inner_event_once() {
        let relay = flood_relay().await;
        let url = relay.url().await;
        let client = client_for(std::slice::from_ref(&url)).await;
        let channel = channel(0x3b);
        let wanted = note("register", 1_000);
        // Anyone with the channel key can wrap one inner event again and again.
        let copies = (0..20)
            .map(|i| wrapped(&channel.keys, &wanted, 1_000 + i))
            .collect();
        store(&client, &url, copies).await;

        let found = find_channel_events(
            &client,
            &channel.id,
            &channel.key,
            Duration::from_secs(10),
            |inner| inner.id == wanted.id,
            |_| false,
        )
        .await;
        assert!(found.complete);
        assert_eq!(found.found.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_relay_pages_on_its_own_cursor() {
        let dense = flood_relay().await;
        let sparse = flood_relay().await;
        let urls = [dense.url().await, sparse.url().await];
        let client = client_for(&urls).await;
        let channel = channel(0x36);
        let register = note("register", 1_500);
        let mut on_dense = vec![wrapped(&channel.keys, &register, 1_500)];
        on_dense.extend((0..600).map(|i| junk(&channel, 2_001 + i)));
        store(&client, &urls[0], on_dense).await;
        // One old event on the sparse relay once moved the shared cursor past the register.
        store(&client, &urls[1], vec![junk(&channel, 1)]).await;

        let found = lookup(&client, &channel, &register).await;
        assert!(found.complete);
        assert_eq!(found.found.len(), 1);
        assert!(lookup(&client, &channel, &note("absent", 1)).await.complete);
    }

    #[tokio::test]
    async fn a_read_with_no_answer_is_incomplete() {
        let channel = channel(0x37);
        let nobody = Client::builder().build();
        assert!(!lookup(&nobody, &channel, &note("absent", 1)).await.complete);

        // Nothing listens on port 1, so the relay never answers.
        let silent: RelayUrl = "ws://127.0.0.1:1".parse().unwrap();
        let client = client_for(&[silent]).await;
        let found = find_channel_events(
            &client,
            &channel.id,
            &channel.key,
            Duration::from_secs(1),
            |_| true,
            |_| false,
        )
        .await;
        assert!(!found.complete);
        let history =
            fetch_channel_history(&client, &channel.id, &channel.key, Duration::from_secs(1)).await;
        assert!(history.cut_short && history.events.is_empty());
    }
}
