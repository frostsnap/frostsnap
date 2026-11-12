use std::sync::{Arc, Mutex};
use tokio::sync::watch;

use super::chain_sync::{
    ChainStatus, ChainStatusDetail, ChainStatusState, Desired, ElectrumStatus,
};
use super::conn_loop;
use crate::Sink;

/// The connection's observable lifecycle phase — the single source of truth for status.
/// `ChainStatus` is a pure projection of this plus the config; `state` and `on_backup` are
/// never maintained independently, so they cannot disagree.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum ConnPhase {
    Idle,
    Connecting {
        on_backup: bool,
    },
    /// `url` is the server the session is live on, which the config may have moved past.
    Connected {
        on_backup: bool,
        url: String,
    },
    Disconnected {
        on_backup: bool,
    },
}

impl ConnPhase {
    fn on_backup(&self) -> bool {
        matches!(
            self,
            ConnPhase::Connecting { on_backup: true }
                | ConnPhase::Connected {
                    on_backup: true,
                    ..
                }
                | ConnPhase::Disconnected { on_backup: true }
        )
    }

    fn state(&self) -> ChainStatusState {
        match self {
            ConnPhase::Idle => ChainStatusState::Idle,
            ConnPhase::Connecting { .. } => ChainStatusState::Connecting,
            ConnPhase::Connected { .. } => ChainStatusState::Connected,
            ConnPhase::Disconnected { .. } => ChainStatusState::Disconnected,
        }
    }
}

/// Projects the connection phase + config into `ChainStatus` and emits it to the UI sink.
/// Holds no status replica beyond the current phase — `state`, `on_backup` and the urls are
/// all derived. Emission is deduped: an identical successive status is not re-sent.
pub(super) struct StatusTracker {
    phase: ConnPhase,
    last_emitted: Option<ChainStatus>,
    config_rx: watch::Receiver<Desired>,
    sink: Box<dyn Sink<ChainStatus>>,
}

impl StatusTracker {
    pub(super) fn new(config_rx: watch::Receiver<Desired>) -> Self {
        Self {
            phase: ConnPhase::Idle,
            last_emitted: None,
            config_rx,
            sink: Box::new(()),
        }
    }

    pub(super) fn set_sink(&mut self, new_sink: Box<dyn Sink<ChainStatus>>) {
        self.sink = new_sink;
        // A fresh subscriber must see the current status even if it equals the last one we
        // emitted to the previous sink, so bypass the dedupe here.
        let status = self.project();
        self.last_emitted = Some(status.clone());
        self.sink.send(status);
    }

    fn project(&self) -> ChainStatus {
        let desired = self.config_rx.borrow();
        let config = &desired.config;
        ChainStatus {
            state: self.phase.state(),
            detail: ChainStatusDetail::Electrum(ElectrumStatus {
                primary_url: config.primary.clone(),
                backup_url: config.backup.clone(),
                on_backup: self.phase.on_backup(),
            }),
        }
    }

    fn emit(&mut self) {
        let status = self.project();
        if self.last_emitted.as_ref() == Some(&status) {
            return;
        }
        self.last_emitted = Some(status.clone());
        self.sink.send(status);
    }

    /// Set the connection phase and emit the projected status (deduped). The sole status
    /// mutator: status changes only by moving the connection through its phases.
    pub(super) fn set_phase(&mut self, phase: ConnPhase) {
        self.phase = phase;
        self.emit();
    }

    /// Move the current server into Disconnected without forgetting whether it was the backup.
    pub(super) fn set_disconnected(&mut self) {
        self.set_phase(ConnPhase::Disconnected {
            on_backup: self.phase.on_backup(),
        });
    }

    fn connected_url(&self) -> Option<String> {
        let ConnPhase::Connected { on_backup, url } = &self.phase else {
            return None;
        };
        let desired = self.config_rx.borrow();
        let still_wanted = desired.should_connect()
            && !conn_loop::reconnect_needed(*on_backup, url, &desired.config);
        still_wanted.then(|| url.clone())
    }

    /// Re-project and emit after a config-url change (phase unchanged); deduped, so a config
    /// change that doesn't alter the displayed status is silent.
    pub(super) fn refresh(&mut self) {
        self.emit();
    }
}

/// The status, shared between the connection loop (which moves the phase) and the client (which
/// installs the sink and changes the urls the status shows).
#[derive(Clone)]
pub(super) struct SharedStatus(Arc<Mutex<StatusTracker>>);

impl SharedStatus {
    pub(super) fn new(config_rx: watch::Receiver<Desired>) -> Self {
        Self(Arc::new(Mutex::new(StatusTracker::new(config_rx))))
    }

    pub(super) fn set_sink(&self, sink: Box<dyn Sink<ChainStatus>>) {
        self.0.lock().unwrap().set_sink(sink);
    }

    pub(super) fn set_phase(&self, phase: ConnPhase) {
        self.0.lock().unwrap().set_phase(phase);
    }

    pub(super) fn set_disconnected(&self) {
        self.0.lock().unwrap().set_disconnected();
    }

    pub(super) fn refresh(&self) {
        self.0.lock().unwrap().refresh();
    }

    /// The url of the server a session is live on, unless the settings no longer want it.
    pub(super) fn connected_url(&self) -> Option<String> {
        self.0.lock().unwrap().connected_url()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn electrum(status: &ChainStatus) -> &ElectrumStatus {
        match &status.detail {
            ChainStatusDetail::Electrum(electrum) => electrum,
            #[allow(unreachable_patterns)]
            other => panic!("the Electrum tracker projected {other:?}"),
        }
    }
    use crate::bitcoin::chain_sync::ElectrumConfig;
    use crate::settings::ElectrumEnabled;

    struct Recorder(Arc<Mutex<Vec<ChainStatus>>>);
    impl Sink<ChainStatus> for Recorder {
        fn send(&self, status: ChainStatus) {
            self.0.lock().unwrap().push(status);
        }
    }

    fn tracker(log: Arc<Mutex<Vec<ChainStatus>>>) -> (StatusTracker, watch::Sender<Desired>) {
        let (tx, rx) = watch::channel(Desired::new(ElectrumConfig {
            enabled: ElectrumEnabled::All,
            primary: "tcp://p:1".into(),
            backup: "tcp://b:1".into(),
        }));
        let mut tracker = StatusTracker::new(rx);
        tracker.set_sink(Box::new(Recorder(log))); // emits the initial Idle
        (tracker, tx)
    }

    fn connected(on_backup: bool) -> ConnPhase {
        ConnPhase::Connected {
            on_backup,
            url: if on_backup { "tcp://b:1" } else { "tcp://p:1" }.into(),
        }
    }

    #[test]
    fn the_live_server_is_offered_only_while_the_settings_still_want_it() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (mut t, tx) = tracker(log);
        tx.send_modify(|d| d.started = true);
        assert_eq!(t.connected_url(), None);

        t.set_phase(connected(false));
        assert_eq!(t.connected_url().as_deref(), Some("tcp://p:1"));

        tx.send_modify(|d| d.config.backup = "tcp://b:2".into());
        assert_eq!(t.connected_url().as_deref(), Some("tcp://p:1"));

        tx.send_modify(|d| d.config.primary = "tcp://p:2".into());
        assert_eq!(
            t.connected_url(),
            None,
            "offered a server the settings moved past"
        );

        tx.send_modify(|d| d.config.primary = "tcp://p:1".into());
        tx.send_modify(|d| d.config.enabled = ElectrumEnabled::None);
        assert_eq!(t.connected_url(), None, "offered a server after disabling");

        tx.send_modify(|d| d.config.enabled = ElectrumEnabled::All);
        t.set_disconnected();
        assert_eq!(t.connected_url(), None);
    }

    /// `ChainStatus` is a total projection of the phase (+ config urls): every phase maps to
    /// the right `state` + `on_backup`, and the urls always come from the config.
    #[test]
    fn projects_phase_to_status() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (mut t, _tx) = tracker(log.clone());

        t.set_phase(ConnPhase::Connecting { on_backup: true });
        t.set_phase(connected(false));
        t.set_phase(ConnPhase::Disconnected { on_backup: true });
        t.set_phase(ConnPhase::Idle);

        let log = log.lock().unwrap();
        let observed: Vec<_> = log
            .iter()
            .map(|s| (s.state, electrum(s).on_backup))
            .collect();
        assert_eq!(
            observed,
            vec![
                (ChainStatusState::Idle, false), // initial, from set_sink
                (ChainStatusState::Connecting, true),
                (ChainStatusState::Connected, false),
                (ChainStatusState::Disconnected, true),
                (ChainStatusState::Idle, false),
            ]
        );
        assert_eq!(electrum(&log[1]).primary_url, "tcp://p:1");
        assert_eq!(electrum(&log[1]).backup_url, "tcp://b:1");
    }

    #[test]
    fn disconnect_keeps_the_current_server_identity() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (mut t, _tx) = tracker(log.clone());

        for on_backup in [false, true] {
            t.set_phase(connected(on_backup));
            t.set_disconnected();
            let status = log.lock().unwrap().last().unwrap().clone();
            assert_eq!(status.state, ChainStatusState::Disconnected);
            assert_eq!(electrum(&status).on_backup, on_backup);
        }
    }

    /// Identical successive statuses are not re-emitted; a config-url change re-emits.
    #[test]
    fn dedupes_identical_status() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (mut t, tx) = tracker(log.clone());
        let base = log.lock().unwrap().len(); // 1: the initial Idle

        t.set_phase(connected(false));
        t.set_phase(connected(false)); // identical → no emit
        assert_eq!(log.lock().unwrap().len(), base + 1);

        t.refresh(); // no url change → no emit
        assert_eq!(log.lock().unwrap().len(), base + 1);

        tx.send_modify(|d| d.config.primary = "tcp://p:2".into());
        t.refresh(); // urls changed → emit
        assert_eq!(log.lock().unwrap().len(), base + 2);
        assert_eq!(
            electrum(log.lock().unwrap().last().unwrap()).primary_url,
            "tcp://p:2"
        );
    }
}
