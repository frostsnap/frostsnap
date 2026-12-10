use crate::persist::{Persist, Persisted, ToStringWrapper};
use crate::{Completion, DeviceMode, Sink, UiProtocol};
use bdk_chain::rusqlite_impl;
use frostsnap_comms::CoordinatorSendMessage;
use frostsnap_core::{
    coordinator::{
        healthcheck::HealthCheckOutcome, CoordinatorSend, CoordinatorToUserMessage,
        FrostCoordinator,
    },
    AccessStructureId, AccessStructureRef, DeviceId, Gist, KeyId, SignSessionId, SymmetricKey,
};
use rusqlite::params;
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use tracing::{event, Level};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthCheckState {
    WaitingForDevice,
    Healthy,
    InvalidSignature,
    Cancelled,
}

/// What a health check's owner can ask of its protocol. The owner keeps the `Sender`; dropping it
/// cancels the check too.
pub enum HealthCheckCommand {
    /// Ends the check and has the device told to cancel.
    Cancel,
}

enum Stage {
    AwaitingReply {
        request: Box<CoordinatorSendMessage>,
        should_send: bool,
    },
    Finished,
    Aborted,
}

pub struct HealthCheckProtocol {
    device_id: DeviceId,
    session_id: SignSessionId,
    stage: Stage,
    sink: Box<dyn Sink<HealthCheckState> + Send>,
    commands: Receiver<HealthCheckCommand>,
}

impl HealthCheckProtocol {
    /// Starts a health check on `device_id`, whose firmware must support health checks.
    ///
    /// The nonce the check uses is persisted as consumed before this returns, and the request only
    /// leaves through [`UiProtocol::poll`] afterwards, so a request can never reach the device
    /// ahead of its consumption hitting disk.
    pub fn start(
        coordinator: &mut Persisted<FrostCoordinator>,
        db: &mut rusqlite::Connection,
        device_id: DeviceId,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
        sink: impl Sink<HealthCheckState>,
    ) -> anyhow::Result<(Self, Sender<HealthCheckCommand>)> {
        let request = coordinator.staged_mutate(db, |coordinator| {
            Ok(coordinator.request_health_check(
                device_id,
                access_structure_ref,
                encryption_key,
                &mut rand::thread_rng(),
            )?)
        })?;
        let session_id = request.request.session_id();

        Ok(Self::awaiting_reply(
            device_id,
            session_id,
            CoordinatorSend::from(request)
                .try_into()
                .expect("a health check goes to a device"),
            sink,
        ))
    }

    fn awaiting_reply(
        device_id: DeviceId,
        session_id: SignSessionId,
        request: CoordinatorSendMessage,
        sink: impl Sink<HealthCheckState>,
    ) -> (Self, Sender<HealthCheckCommand>) {
        let (sender, commands) = mpsc::channel();
        sink.send(HealthCheckState::WaitingForDevice);
        let protocol = Self {
            device_id,
            session_id,
            stage: Stage::AwaitingReply {
                request: Box::new(request),
                should_send: true,
            },
            sink: Box::new(sink),
            commands,
        };
        (protocol, sender)
    }

    /// Names this check to the core coordinator.
    pub fn session_id(&self) -> SignSessionId {
        self.session_id
    }
}

impl UiProtocol for HealthCheckProtocol {
    /// A check that already has its outcome keeps it.
    fn cancel(&mut self) {
        if let Stage::AwaitingReply { .. } = self.stage {
            self.stage = Stage::Aborted;
            self.sink.send(HealthCheckState::Cancelled);
        }
    }

    fn is_complete(&self) -> Option<Completion> {
        match self.stage {
            Stage::AwaitingReply { .. } => None,
            Stage::Finished => Some(Completion::Success),
            Stage::Aborted => Some(Completion::Abort {
                send_cancel_to_all_devices: true,
            }),
        }
    }

    fn connected(&mut self, id: DeviceId, _state: DeviceMode) {
        if let Stage::AwaitingReply { should_send, .. } = &mut self.stage {
            if id == self.device_id {
                *should_send = true;
            }
        }
    }

    fn disconnected(&mut self, id: DeviceId) {
        if id == self.device_id {
            self.cancel();
        }
    }

    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        match (&self.stage, message) {
            (
                Stage::AwaitingReply { .. },
                CoordinatorToUserMessage::HealthCheck {
                    session_id,
                    outcome,
                },
            ) if session_id == self.session_id => {
                self.stage = Stage::Finished;
                self.sink.send(match outcome {
                    HealthCheckOutcome::Healthy => HealthCheckState::Healthy,
                    HealthCheckOutcome::InvalidSignatureShare => HealthCheckState::InvalidSignature,
                });
                true
            }
            _ => false,
        }
    }

    fn poll(&mut self) -> Vec<CoordinatorSendMessage> {
        match self.commands.try_recv() {
            Ok(HealthCheckCommand::Cancel) | Err(TryRecvError::Disconnected) => self.cancel(),
            Err(TryRecvError::Empty) => {}
        }
        let Stage::AwaitingReply {
            request,
            should_send,
        } = &mut self.stage
        else {
            return vec![];
        };
        if !*should_send {
            return vec![];
        }
        *should_send = false;
        vec![(**request).clone()]
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// When each device of each access structure last passed a health check, as the app recorded it.
/// Starting a check forgets the device's last pass, so a check that is never answered can't leave
/// an old pass showing. App state, kept out of the core mutation log: it describes what the user
/// has seen, not anything the protocol needs.
#[derive(Default, Debug)]
pub struct HealthCheckResults {
    /// Unix time in seconds of the last successful check.
    last_passed: BTreeMap<AccessStructureRef, BTreeMap<DeviceId, u64>>,
}

#[derive(Debug, Clone)]
pub enum Mutation {
    Forget {
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
    },
    Passed {
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
        checked_at: u64,
    },
}

impl Gist for Mutation {
    fn gist(&self) -> String {
        match self {
            Mutation::Forget { .. } => "HealthCheckForget",
            Mutation::Passed { .. } => "HealthCheckDone",
        }
        .to_string()
    }
}

impl HealthCheckResults {
    fn apply_mutation(&mut self, mutation: &Mutation) -> bool {
        match *mutation {
            Mutation::Forget {
                access_structure_ref,
                device_id,
            } => self
                .last_passed
                .get_mut(&access_structure_ref)
                .is_some_and(|passed| passed.remove(&device_id).is_some()),
            Mutation::Passed {
                access_structure_ref,
                device_id,
                checked_at,
            } => {
                self.last_passed
                    .entry(access_structure_ref)
                    .or_default()
                    .insert(device_id, checked_at)
                    != Some(checked_at)
            }
        }
    }

    fn mutate(&mut self, mutation: Mutation, mutations: &mut Vec<Mutation>) {
        if self.apply_mutation(&mutation) {
            event!(Level::DEBUG, gist = mutation.gist(), "mutating");
            mutations.push(mutation);
        }
    }

    pub fn health_check_started(
        &mut self,
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
        mutations: &mut Vec<Mutation>,
    ) {
        self.mutate(
            Mutation::Forget {
                access_structure_ref,
                device_id,
            },
            mutations,
        );
    }

    /// Forgets every pass recorded for `key_id`, for when its wallet is deleted.
    pub fn clear_key(&mut self, key_id: KeyId, mutations: &mut Vec<Mutation>) {
        let passed: Vec<_> = self
            .last_passed
            .iter()
            .filter(|(access_structure_ref, _)| access_structure_ref.key_id == key_id)
            .flat_map(|(access_structure_ref, devices)| {
                devices
                    .keys()
                    .map(|device_id| (*access_structure_ref, *device_id))
            })
            .collect();
        for (access_structure_ref, device_id) in passed {
            self.mutate(
                Mutation::Forget {
                    access_structure_ref,
                    device_id,
                },
                mutations,
            );
        }
    }

    pub fn health_check_done(
        &mut self,
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
        checked_at: u64,
        mutations: &mut Vec<Mutation>,
    ) {
        self.mutate(
            Mutation::Passed {
                access_structure_ref,
                device_id,
                checked_at,
            },
            mutations,
        );
    }

    pub fn last_passed(&self, access_structure_ref: AccessStructureRef) -> BTreeMap<DeviceId, u64> {
        self.last_passed
            .get(&access_structure_ref)
            .cloned()
            .unwrap_or_default()
    }
}

const SCHEMA_NAME: &str = "frostsnap_health_check_results";
const MIGRATIONS: &[&str] = &[
    // Version 0
    "CREATE TABLE IF NOT EXISTS health_check_results ( \
                key_id TEXT NOT NULL, \
                access_structure_id TEXT NOT NULL, \
                device_id TEXT NOT NULL, \
                checked_at INTEGER NOT NULL, \
                PRIMARY KEY (key_id, access_structure_id, device_id) \
            )",
];

impl Persist<rusqlite::Connection> for HealthCheckResults {
    type Update = Vec<Mutation>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
        let db_tx = conn.transaction()?;
        rusqlite_impl::migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _: ()) -> anyhow::Result<Self> {
        let mut stmt = conn.prepare(
            "SELECT key_id, access_structure_id, device_id, checked_at FROM health_check_results",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Mutation::Passed {
                access_structure_ref: AccessStructureRef {
                    key_id: row.get::<_, ToStringWrapper<KeyId>>(0)?.0,
                    access_structure_id: row.get::<_, ToStringWrapper<AccessStructureId>>(1)?.0,
                },
                device_id: row.get::<_, ToStringWrapper<DeviceId>>(2)?.0,
                checked_at: row.get(3)?,
            })
        })?;

        let mut state = HealthCheckResults::default();
        for row in rows {
            state.apply_mutation(&row?);
        }
        Ok(state)
    }

    fn persist_update(
        &self,
        conn: &mut rusqlite::Connection,
        update: Vec<Mutation>,
    ) -> anyhow::Result<()> {
        let tx = conn.transaction()?;
        for mutation in update {
            match mutation {
                Mutation::Forget {
                    access_structure_ref,
                    device_id,
                } => tx.execute(
                    "DELETE FROM health_check_results \
                     WHERE key_id = ?1 AND access_structure_id = ?2 AND device_id = ?3",
                    params![
                        ToStringWrapper(access_structure_ref.key_id),
                        ToStringWrapper(access_structure_ref.access_structure_id),
                        ToStringWrapper(device_id),
                    ],
                )?,
                Mutation::Passed {
                    access_structure_ref,
                    device_id,
                    checked_at,
                } => tx.execute(
                    "INSERT OR REPLACE INTO health_check_results \
                     (key_id, access_structure_id, device_id, checked_at) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        ToStringWrapper(access_structure_ref.key_id),
                        ToStringWrapper(access_structure_ref.access_structure_id),
                        ToStringWrapper(device_id),
                        checked_at,
                    ],
                )?,
            };
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UiStack;
    use frostsnap_comms::CoordinatorSendBody;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Recorded(Arc<Mutex<Vec<HealthCheckState>>>);

    impl Sink<HealthCheckState> for Recorded {
        fn send(&self, state: HealthCheckState) {
            self.0.lock().unwrap().push(state);
        }
    }

    impl Recorded {
        fn states(&self) -> Vec<HealthCheckState> {
            self.0.lock().unwrap().clone()
        }
    }

    fn check() -> (HealthCheckProtocol, Sender<HealthCheckCommand>, Recorded) {
        let recorded = Recorded::default();
        let (protocol, commands) = HealthCheckProtocol::awaiting_reply(
            device_id(1),
            SESSION_ID,
            CoordinatorSendMessage::to(device_id(1), CoordinatorSendBody::AnnounceAck),
            recorded.clone(),
        );
        (protocol, commands, recorded)
    }

    #[test]
    fn a_cancel_or_a_dropped_sender_ends_the_check_and_cancels_the_device() {
        for drop_sender in [false, true] {
            let (protocol, commands, states) = check();
            let mut stack = UiStack::default();
            stack.push(protocol);

            let _kept = if drop_sender {
                drop(commands);
                None
            } else {
                commands.send(HealthCheckCommand::Cancel).unwrap();
                Some(commands)
            };
            let sent = stack.poll();

            assert!(sent.is_empty(), "an ended check sends no request");
            assert!(stack.clean_finished(), "the device is told to cancel");
            assert!(stack.get_mut::<HealthCheckProtocol>().is_none());
            assert_eq!(
                states.states(),
                vec![
                    HealthCheckState::WaitingForDevice,
                    HealthCheckState::Cancelled
                ]
            );
        }
    }

    #[test]
    fn a_cancel_after_the_outcome_keeps_it() {
        let (mut protocol, commands, states) = check();
        protocol.process_to_user_message(CoordinatorToUserMessage::HealthCheck {
            session_id: SESSION_ID,
            outcome: HealthCheckOutcome::Healthy,
        });

        commands.send(HealthCheckCommand::Cancel).unwrap();
        protocol.poll();

        assert!(matches!(protocol.is_complete(), Some(Completion::Success)));
        assert_eq!(
            states.states(),
            vec![
                HealthCheckState::WaitingForDevice,
                HealthCheckState::Healthy
            ]
        );
    }

    #[test]
    fn the_outcome_of_another_check_is_ignored() {
        let (mut protocol, _commands, states) = check();

        let taken = protocol.process_to_user_message(CoordinatorToUserMessage::HealthCheck {
            session_id: SignSessionId([6; 32]),
            outcome: HealthCheckOutcome::Healthy,
        });

        assert!(!taken);
        assert_eq!(states.states(), vec![HealthCheckState::WaitingForDevice]);
    }

    const SESSION_ID: SignSessionId = SignSessionId([5; 32]);

    fn access_structure_ref() -> AccessStructureRef {
        AccessStructureRef {
            key_id: KeyId([3u8; 32]),
            access_structure_id: AccessStructureId([4u8; 32]),
        }
    }

    fn device_id(byte: u8) -> DeviceId {
        let mut bytes = [byte; 33];
        bytes[0] = 0x02;
        DeviceId(bytes)
    }

    #[test]
    fn a_recorded_check_survives_a_restart() {
        let db_file = tempfile::NamedTempFile::new().unwrap();
        {
            let mut db = rusqlite::Connection::open(db_file.path()).unwrap();
            let mut results = Persisted::<HealthCheckResults>::new(&mut db, ()).unwrap();
            results
                .mutate2(&mut db, |results, mutations| {
                    results.health_check_done(access_structure_ref(), device_id(1), 100, mutations);
                    results.health_check_done(access_structure_ref(), device_id(2), 200, mutations);
                    results.health_check_done(access_structure_ref(), device_id(1), 300, mutations);
                    results.health_check_done(access_structure_ref(), device_id(3), 400, mutations);
                    results.health_check_started(access_structure_ref(), device_id(3), mutations);
                    Ok(())
                })
                .unwrap();
        }

        let mut db = rusqlite::Connection::open(db_file.path()).unwrap();
        let results = Persisted::<HealthCheckResults>::new(&mut db, ()).unwrap();
        assert_eq!(
            results.last_passed(access_structure_ref()),
            BTreeMap::from([(device_id(1), 300), (device_id(2), 200)])
        );
    }
}
