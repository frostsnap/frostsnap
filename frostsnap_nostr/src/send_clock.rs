//! A strictly rising `created_at` for the lobby messages one member sends.

use nostr_sdk::Timestamp;
use std::sync::Mutex;
use tokio::sync::watch;

/// Hands out a strictly rising `created_at` for each lobby message this member sends.
///
/// The keygen and recovery lobbies order each author's messages by `created_at`, which counts
/// whole seconds, and a Leave wins a tie with a message in the same second. Without the clock a
/// quick re-register, or a leave and rejoin within one second, would tie, and the tie would
/// decide against the order the user chose. A lobby feeds the clock this member's own replayed
/// and live messages, so a new handle after a burst still stamps past the burst. The clock
/// hands out no stamp until the lobby has replayed the history the runner loaded at start.
pub(crate) struct SendClock {
    last: Mutex<Option<Timestamp>>,
    caught_up: watch::Sender<bool>,
}

impl Default for SendClock {
    fn default() -> Self {
        Self {
            last: Mutex::default(),
            caught_up: watch::channel(false).0,
        }
    }
}

impl SendClock {
    /// The next stamp, once the clock has seen this member's replayed messages.
    pub(crate) async fn next(&self) -> Timestamp {
        self.wait_caught_up().await;
        self.stamp()
    }

    /// Waits until the lobby has fed the clock everything the runner replayed.
    pub(crate) async fn wait_caught_up(&self) {
        let mut caught_up = self.caught_up.subscribe();
        // The sender lives as long as the clock, so the wait can't fail.
        let _ = caught_up.wait_for(|caught_up| *caught_up).await;
    }

    /// Marks the replay as fed to the clock. A lobby whose runner stopped marks it too, so a
    /// waiting send fails at the runner instead of waiting for good.
    pub(crate) fn caught_up(&self) {
        self.caught_up.send_replace(true);
    }

    fn stamp(&self) -> Timestamp {
        let mut last = self.last.lock().unwrap();
        let now = Timestamp::now().as_secs();
        let next = match *last {
            Some(prev) => now.max(prev.as_secs() + 1),
            None => now,
        };
        let next = Timestamp::from_secs(next);
        *last = Some(next);
        next
    }

    /// Moves the clock past a message this member sent earlier, from this handle or an
    /// earlier one, so the next message still sorts after that message.
    pub(crate) fn observe(&self, sent_at: Timestamp) {
        let mut last = self.last.lock().unwrap();
        if last.is_none_or(|prev| sent_at > prev) {
            *last = Some(sent_at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caught_up_clock() -> SendClock {
        let clock = SendClock::default();
        clock.caught_up();
        clock
    }

    #[tokio::test]
    async fn each_message_gets_a_later_second() {
        let clock = caught_up_clock();
        let before = Timestamp::now();
        let mut stamps = Vec::new();
        for _ in 0..4 {
            stamps.push(clock.next().await);
        }
        assert!(stamps[0] >= before);
        assert!(stamps.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[tokio::test]
    async fn an_observed_message_moves_the_clock_past_it() {
        let clock = caught_up_clock();
        let ahead = Timestamp::from_secs(Timestamp::now().as_secs() + 100);
        clock.observe(ahead);
        assert!(clock.next().await > ahead);
    }

    #[tokio::test]
    async fn no_stamp_before_the_replay_is_in() {
        let clock = std::sync::Arc::new(SendClock::default());
        let waiting = tokio::spawn({
            let clock = clock.clone();
            async move { clock.next().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        // The replay brings a message this member sent from an earlier handle.
        let ahead = Timestamp::from_secs(Timestamp::now().as_secs() + 100);
        clock.observe(ahead);
        clock.caught_up();
        assert!(waiting.await.unwrap() > ahead);
    }
}
