//! Walks a channel's history newest first, a page at a time. Relays cap each query, commonly
//! at 500 events, so one query can't read a long history. Every relay gets its own cursor,
//! because relays hold different events and an old event on one relay says nothing about the
//! gaps on another. A walk calls itself complete only when every relay that answered showed its
//! oldest event, and the walk could show that it read every second in full.

use super::matches_channel;
use nostr_sdk::prelude::{
    FlagCheck, MachineReadablePrefix, Relay, RelayServiceFlags, ReqExitPolicy, StreamExt,
};
use nostr_sdk::{Alphabet, Client, Event, EventId, Filter, Kind, SingleLetterTag, Timestamp};
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::time::Duration;
use tokio::time::Instant;

/// Events asked for per page. Relays commonly cap a query at 500 events.
const PAGE_SIZE: usize = 500;

/// Most pages one walk reads from one relay or from the database.
const MAX_PAGES: usize = 200;

/// How long a relay subscription stays open past the walk's deadline. The walk's own timer
/// ends a slow page first, so the walk can tell a timeout from the relay's end of stored events.
const SUBSCRIPTION_SLACK: Duration = Duration::from_secs(1);

/// How long a walk waits for a relay that hasn't connected. A relay that still hasn't
/// connected is left out, as long as another relay answers in full.
const CONNECT_WAIT: Duration = Duration::from_secs(2);

/// How long the walk waits for a relay to count the events in one second.
const COUNT_TIMEOUT: Duration = Duration::from_secs(2);

/// The relay filter for every outer event of a channel.
pub(crate) fn channel_filter(channel_id_hex: &str) -> Filter {
    Filter::new()
        .custom_tag(
            SingleLetterTag::lowercase(Alphabet::H),
            channel_id_hex.to_string(),
        )
        .kind(Kind::Custom(4))
}

/// How a walk ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Walked {
    /// Every relay that answered showed its oldest event, at least one relay answered, and the
    /// walk read every second in full.
    Complete,
    /// The caller stopped the walk.
    Stopped,
    /// A relay failed, timed out, sent events it shouldn't, or held a second the walk couldn't
    /// read in full, so the history may hold events the walk never saw.
    Partial,
}

/// How one source's walk ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceEnd {
    Complete,
    Stopped,
    Partial,
    /// The relay never connected or refused to serve reads, so it holds nothing this client
    /// can read.
    Unreachable,
}

#[derive(Debug, PartialEq)]
enum Turn {
    More,
    Exhausted,
    /// The source sent events newer than the page asked for.
    Broken,
    /// A page sat wholly in this second and brought nothing new. The source may have cut the
    /// second short, so the walk has to check before it steps below.
    Stalled(Timestamp),
}

/// One source's place in a walk.
#[derive(Default)]
struct Cursor {
    /// The newest second the next page may hold, or `None` before the first page.
    until: Option<Timestamp>,
    /// Ids already handed out at second `until`. A page that repeats only these brings
    /// nothing new.
    at_until: HashSet<EventId>,
    /// The longest page the source returned, which its page limit is at least.
    max_len: usize,
    /// The walk passed a second that it couldn't show it read in full.
    cut: bool,
}

impl Cursor {
    fn filter(&self, base: &Filter) -> Filter {
        let filter = base.clone().limit(PAGE_SIZE);
        match self.until {
            Some(until) => filter.until(until),
            None => filter,
        }
    }

    /// Takes one page, newest first, and returns the events it hasn't handed out before.
    ///
    /// A page that reaches below second `until` holds every event above its oldest second, so
    /// the cursor moves to that oldest second and asks again, since the page may have cut that
    /// second short. A page that sits wholly in second `until` and brings nothing new has given
    /// everything the source will give for that second. When the source once returned a longer
    /// page, this page wasn't cut, and the cursor steps one second down. Otherwise the walk
    /// has to count the second first.
    fn take(&mut self, page: Vec<Event>) -> (Vec<Event>, Turn) {
        let len = page.len();
        let longer_seen = self.max_len > len;
        self.max_len = self.max_len.max(len);
        if page
            .iter()
            .any(|event| self.until.is_some_and(|until| event.created_at > until))
        {
            return (Vec::new(), Turn::Broken);
        }
        let Some(oldest) = page.iter().map(|event| event.created_at).min() else {
            return (Vec::new(), Turn::Exhausted);
        };
        let fresh: Vec<Event> = page
            .into_iter()
            .filter(|event| {
                Some(event.created_at) != self.until || !self.at_until.contains(&event.id)
            })
            .collect();
        match self.until {
            Some(until) if oldest == until => {
                if !fresh.is_empty() {
                    self.at_until.extend(fresh.iter().map(|event| event.id));
                    return (fresh, Turn::More);
                }
                if longer_seen {
                    return (fresh, self.step_down(until));
                }
                (fresh, Turn::Stalled(until))
            }
            _ => {
                self.until = Some(oldest);
                self.at_until = fresh
                    .iter()
                    .filter(|event| event.created_at == oldest)
                    .map(|event| event.id)
                    .collect();
                (fresh, Turn::More)
            }
        }
    }

    /// Settles a stalled second once a count shows whether the walk saw every event in it.
    fn settle(&mut self, second: Timestamp, count: Option<usize>) -> Turn {
        if count.is_none_or(|count| count > self.at_until.len()) {
            self.cut = true;
        }
        self.step_down(second)
    }

    fn step_down(&mut self, until: Timestamp) -> Turn {
        self.at_until.clear();
        match until.as_secs().checked_sub(1) {
            Some(earlier) => {
                self.until = Some(Timestamp::from_secs(earlier));
                Turn::More
            }
            None => Turn::Exhausted,
        }
    }

    /// The outcome of a source that ended with `turn`.
    fn outcome(&self, turn: Turn) -> SourceEnd {
        match turn {
            Turn::Exhausted if !self.cut => SourceEnd::Complete,
            _ => SourceEnd::Partial,
        }
    }
}

/// Walks every read relay's copy of the channel from newest to oldest and hands each outer
/// event to `visit`, once per relay that holds it. The relays run side by side, each with its
/// own cursor, and the walk stops at `timeout`.
pub(crate) async fn walk_relays(
    client: &Client,
    channel_id_hex: &str,
    timeout: Duration,
    mut visit: impl FnMut(Event) -> ControlFlow<()>,
) -> Walked {
    let deadline = Instant::now() + timeout;
    let relays = client
        .pool()
        .relays_with_flag(RelayServiceFlags::READ, FlagCheck::All)
        .await;
    if relays.is_empty() {
        tracing::warn!("no relay to read the channel's history from");
        return Walked::Partial;
    }
    // One page in flight per relay keeps memory at a few pages.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<Event>>(relays.len());
    let mut walkers = tokio::task::JoinSet::new();
    for relay in relays.into_values() {
        let tx = tx.clone();
        let channel_id_hex = channel_id_hex.to_string();
        walkers.spawn(async move { walk_relay(&relay, &channel_id_hex, deadline, tx).await });
    }
    drop(tx);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(events)) => {
                for event in events {
                    if visit(event).is_break() {
                        return Walked::Stopped;
                    }
                }
            }
            Ok(None) => break,
            // Dropping `walkers` stops the relays that are still paging.
            Err(_) => return Walked::Partial,
        }
    }
    let mut ends = Vec::new();
    while let Some(end) = walkers.join_next().await {
        ends.push(end.unwrap_or(SourceEnd::Partial));
    }
    combine(&ends)
}

/// A walk is complete when at least one relay read in full and every other relay either read
/// in full or couldn't be reached. An unreachable relay holds nothing this client can read,
/// and another relay holds what members published.
fn combine(ends: &[SourceEnd]) -> Walked {
    let complete = ends.contains(&SourceEnd::Complete)
        && ends
            .iter()
            .all(|end| matches!(end, SourceEnd::Complete | SourceEnd::Unreachable));
    if complete {
        Walked::Complete
    } else {
        Walked::Partial
    }
}

async fn walk_relay(
    relay: &Relay,
    channel_id_hex: &str,
    deadline: Instant,
    tx: tokio::sync::mpsc::Sender<Vec<Event>>,
) -> SourceEnd {
    let connect_by = deadline.min(Instant::now() + CONNECT_WAIT);
    relay
        .wait_for_connection(connect_by.saturating_duration_since(Instant::now()))
        .await;
    if !relay.is_connected() {
        tracing::warn!(relay = %relay.url(), "relay didn't connect, so the walk leaves it out");
        return SourceEnd::Unreachable;
    }
    let base = channel_filter(channel_id_hex);
    let mut cursor = Cursor::default();
    for _ in 0..MAX_PAGES {
        let page = match relay_page(relay, cursor.filter(&base), channel_id_hex, deadline).await {
            Ok(page) => page,
            Err(end) => return end,
        };
        let (fresh, mut turn) = cursor.take(page);
        if !fresh.is_empty() && tx.send(fresh).await.is_err() {
            return SourceEnd::Stopped;
        }
        if let Turn::Stalled(second) = turn {
            let count = relay_count(relay, &base, second, cursor.at_until.len(), deadline).await;
            turn = cursor.settle(second, count);
        }
        if turn != Turn::More {
            return cursor.outcome(turn);
        }
    }
    tracing::warn!(relay = %relay.url(), "channel history is longer than a walk reads");
    SourceEnd::Partial
}

/// One page from `relay`. A relay that refuses reads, for example because it wants
/// authentication, is unreachable. A relay that failed, closed the query for another reason or
/// didn't finish it by `deadline` leaves the read partial.
async fn relay_page(
    relay: &Relay,
    filter: Filter,
    channel_id_hex: &str,
    deadline: Instant,
) -> Result<Vec<Event>, SourceEnd> {
    let wait = deadline
        .checked_duration_since(Instant::now())
        .ok_or(SourceEnd::Partial)?;
    let mut stream = relay
        .stream_events(
            vec![filter],
            wait + SUBSCRIPTION_SLACK,
            ReqExitPolicy::ExitOnEOSE,
        )
        .await
        .map_err(|_| SourceEnd::Partial)?;
    let mut page = Vec::new();
    // A relay that ignores the limit still can't make a page longer than this.
    for _ in 0..PAGE_SIZE {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(event))) => {
                // An honest relay sends only what the filter asks for. A relay that sends
                // other events could hide the channel's behind them, so the read is partial.
                if !matches_channel(&event, channel_id_hex) {
                    return Err(SourceEnd::Partial);
                }
                page.push(event);
            }
            // The stream also ends when the connection drops, which isn't the end of the
            // relay's stored events.
            Ok(None) if relay.is_connected() => return Ok(page),
            Ok(Some(Err(nostr_sdk::pool::relay::Error::RelayMessage(message))))
                if refuses_reads(&message) =>
            {
                tracing::warn!(relay = %relay.url(), %message, "relay refuses reads, so the walk leaves it out");
                return Err(SourceEnd::Unreachable);
            }
            Ok(Some(Err(nostr_sdk::pool::relay::Error::AuthenticationFailed))) => {
                return Err(SourceEnd::Unreachable)
            }
            Ok(_) | Err(_) => return Err(SourceEnd::Partial),
        }
    }
    Ok(page)
}

/// Whether a relay's CLOSED message says it won't serve this client's reads at all.
fn refuses_reads(message: &str) -> bool {
    matches!(
        MachineReadablePrefix::parse(message),
        Some(
            MachineReadablePrefix::AuthRequired
                | MachineReadablePrefix::Restricted
                | MachineReadablePrefix::Blocked
        )
    )
}

/// How many channel events `relay` holds at `second`, when the relay can say. Asking for one
/// event more than the walk saw, with no filter, shows the relay serves pages longer than the
/// stalled page. If that doesn't settle it, the walk asks the relay to count the second.
async fn relay_count(
    relay: &Relay,
    base: &Filter,
    second: Timestamp,
    seen: usize,
    deadline: Instant,
) -> Option<usize> {
    let wait = deadline
        .checked_duration_since(Instant::now())?
        .min(COUNT_TIMEOUT);
    if seen < PAGE_SIZE {
        let probe = relay
            .fetch_events(
                Filter::new().limit(seen + 1),
                wait,
                ReqExitPolicy::ExitOnEOSE,
            )
            .await;
        if probe.is_ok_and(|events| events.len() > seen) {
            return Some(seen);
        }
    }
    let wait = deadline
        .checked_duration_since(Instant::now())?
        .min(COUNT_TIMEOUT);
    relay
        .count_events(base.clone().since(second).until(second), wait)
        .await
        .ok()
}

/// Walks the local database's copy of the channel from newest to oldest and hands each outer
/// event to `visit`.
pub(crate) async fn walk_database(
    client: &Client,
    channel_id_hex: &str,
    mut visit: impl FnMut(Event) -> ControlFlow<()>,
) -> Walked {
    let database = client.database();
    let base = channel_filter(channel_id_hex);
    let mut cursor = Cursor::default();
    for _ in 0..MAX_PAGES {
        let page = match database.query(cursor.filter(&base)).await {
            Ok(events) => events.to_vec(),
            Err(e) => {
                tracing::warn!(error = %e, "failed to read the channel from the local database");
                return Walked::Partial;
            }
        };
        let (fresh, mut turn) = cursor.take(page);
        for event in fresh {
            if visit(event).is_break() {
                return Walked::Stopped;
            }
        }
        if let Turn::Stalled(second) = turn {
            let count = database
                .count(base.clone().since(second).until(second))
                .await
                .ok();
            turn = cursor.settle(second, count);
        }
        if turn != Turn::More {
            return combine(&[cursor.outcome(turn)]);
        }
    }
    tracing::warn!("the local database holds more of the channel than a walk reads");
    Walked::Partial
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::{EventBuilder, Keys};

    fn event_at(created_at: u64) -> Event {
        EventBuilder::text_note("x")
            .custom_created_at(Timestamp::from_secs(created_at))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    /// The page a relay with `limit` returns for `cursor`, newest first and lower ids first
    /// within a second.
    fn serve(history: &[Event], cursor: &Cursor, limit: usize) -> Vec<Event> {
        let mut page: Vec<Event> = history
            .iter()
            .filter(|event| cursor.until.is_none_or(|until| event.created_at <= until))
            .cloned()
            .collect();
        page.sort();
        page.truncate(limit.min(PAGE_SIZE));
        page
    }

    /// Walks `history` on a relay with `limit`, which counts a second when `counts` is set, and
    /// returns what the walk handed out.
    fn walk(history: &[Event], limit: usize, counts: bool) -> (HashSet<EventId>, SourceEnd) {
        let mut cursor = Cursor::default();
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGES {
            let (fresh, mut turn) = cursor.take(serve(history, &cursor, limit));
            for event in fresh {
                assert!(seen.insert(event.id), "an event came out twice");
            }
            if let Turn::Stalled(second) = turn {
                let count = counts.then(|| {
                    history
                        .iter()
                        .filter(|event| event.created_at == second)
                        .count()
                });
                turn = cursor.settle(second, count);
            }
            if turn != Turn::More {
                return (seen, cursor.outcome(turn));
            }
        }
        (seen, SourceEnd::Partial)
    }

    fn ids(events: &[Event]) -> HashSet<EventId> {
        events.iter().map(|event| event.id).collect()
    }

    #[test]
    fn a_long_history_comes_out_whole_under_any_page_limit() {
        let history: Vec<Event> = (0..1_300).map(|i| event_at(1_000 + i / 3)).collect();
        for limit in [20, 150, 500] {
            assert_eq!(
                walk(&history, limit, false),
                (ids(&history), SourceEnd::Complete)
            );
        }
    }

    #[test]
    fn an_empty_history_is_complete() {
        assert_eq!(walk(&[], 500, false), (HashSet::new(), SourceEnd::Complete));
    }

    #[test]
    fn a_second_the_walk_can_count_is_read_in_full() {
        // 150 events in one second is all the relay holds, and a count shows it.
        let history: Vec<Event> = (0..150).map(|_| event_at(1_000)).collect();
        assert_eq!(
            walk(&history, 500, true),
            (ids(&history), SourceEnd::Complete)
        );
        // A relay that can't count leaves the walk unable to vouch for that second.
        assert_eq!(walk(&history, 500, false).1, SourceEnd::Partial);
    }

    #[test]
    fn a_second_past_the_relays_limit_is_never_called_complete() {
        // 60 events in one second, and nothing else, on a relay with a limit of 50.
        let history: Vec<Event> = (0..60).map(|_| event_at(2_000)).collect();
        for counts in [true, false] {
            let (seen, end) = walk(&history, 50, counts);
            assert_eq!(end, SourceEnd::Partial);
            assert_eq!(seen.len(), 50);
        }

        // 510 events in one second, with a real event older still.
        let mut history: Vec<Event> = (0..510).map(|_| event_at(2_000)).collect();
        history.push(event_at(1_000));
        let (seen, end) = walk(&history, 500, true);
        assert_eq!(end, SourceEnd::Partial);
        assert_eq!(seen.len(), 501, "the walk still reads below the cut second");
    }

    #[test]
    fn a_page_newer_than_asked_for_breaks_the_walk() {
        let mut cursor = Cursor::default();
        cursor.take(vec![event_at(2_000), event_at(1_000)]);
        assert_eq!(cursor.take(vec![event_at(3_000)]).1, Turn::Broken);
    }

    #[test]
    fn an_unreachable_relay_is_left_out_when_another_reads_in_full() {
        use SourceEnd::*;
        assert_eq!(combine(&[Complete, Unreachable]), Walked::Complete);
        assert_eq!(combine(&[Unreachable]), Walked::Partial);
        assert_eq!(combine(&[Complete, Partial]), Walked::Partial);
        assert_eq!(combine(&[]), Walked::Partial);
    }

    #[test]
    fn only_a_refusal_to_serve_reads_counts_as_unreachable() {
        assert!(refuses_reads("auth-required: sign in first"));
        assert!(refuses_reads("restricted: members only"));
        assert!(!refuses_reads("rate-limited: slow down"));
        assert!(!refuses_reads("error: something broke"));
    }
}
