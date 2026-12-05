use crate::{
    frostsnap_core::{
        self,
        coordinator::{ActiveSignSession, FrostCoordinator},
    },
    persist::{BincodeWrapper, Persist, TakeStaged},
};
use anyhow::Context;
use bdk_chain::rusqlite_impl::migrate_schema;
use frostsnap_core::{
    coordinator::{self, restoration::RestorationMutation},
    DeviceId,
};
use rusqlite::params;
use std::collections::{HashMap, VecDeque};
use tracing::{event, Level};

impl Persist<rusqlite::Connection> for FrostCoordinator {
    type Update = VecDeque<coordinator::StagedMutation>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
        const SCHEMA_NAME: &str = "frostsnap_coordinator";
        const MIGRATIONS: &[&str] = &[
            // Version 0
            "CREATE TABLE IF NOT EXISTS fs_coordinator_mutations (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               mutation BLOB NOT NULL,
               tied_to_key TEXT,
               tied_to_restoration TEXT,
               version INTEGER NOT NULL
             )",
        ];

        let db_tx = conn.transaction()?;
        migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _: Self::LoadParams) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        let mut coordinator = FrostCoordinator::new();
        let mut stmt =
            conn.prepare("SELECT mutation, version FROM fs_coordinator_mutations ORDER BY id")?;

        let row_iter = stmt.query_map([], |row| {
            let version = row.get::<_, usize>(1)?;
            if version != 0 {
                event!(
                    Level::ERROR,
                    "Version of database is newer than the app. Upgrade the app"
                )
            }

            let mutation = row.get::<_, BincodeWrapper<coordinator::Mutation>>(0)?.0;

            Ok(mutation)
        })?;

        for mutation in row_iter {
            let mutation = mutation.context("failed to decode an fs_coordinator_mutation")?;
            let _ = coordinator.apply_mutation(mutation);
        }

        Ok(coordinator)
    }

    fn persist_update(
        &self,
        conn: &mut rusqlite::Connection,
        update: Self::Update,
    ) -> anyhow::Result<()> {
        // One transaction per batch, so a crash or a failed write never keeps half of it.
        // Remote signing relies on this to write `ConsumeNonces` and `UseRemoteSignSession`
        // together.
        let db_tx = conn.transaction()?;
        for coordinator::StagedMutation {
            mutation,
            tied_to_key,
        } in update
        {
            match mutation {
                coordinator::Mutation::Keygen(coordinator::keys::KeyMutation::DeleteKey(
                    key_id,
                )) => {
                    db_tx.execute(
                        "DELETE FROM fs_coordinator_mutations WHERE tied_to_key=?1",
                        params![key_id],
                    )?;
                }
                coordinator::Mutation::Restoration(RestorationMutation::DeleteRestoration {
                    restoration_id,
                }) => {
                    db_tx.execute(
                        "DELETE FROM fs_coordinator_mutations WHERE tied_to_restoration=?1",
                        params![restoration_id],
                    )?;
                }
                mutation => {
                    db_tx.execute(
                        "INSERT INTO fs_coordinator_mutations (tied_to_key, tied_to_restoration, mutation, version) VALUES (?1, ?2, ?3, 0)",
                        params![tied_to_key, mutation.tied_to_restoration(), BincodeWrapper(mutation)],
                    )?;
                }
            }
        }
        db_tx.commit()?;
        Ok(())
    }
}

impl TakeStaged<VecDeque<coordinator::StagedMutation>> for FrostCoordinator {
    fn take_staged_update(&mut self) -> Option<VecDeque<coordinator::StagedMutation>> {
        let mutations = self.take_staged_mutations();
        if mutations.is_empty() {
            None
        } else {
            Some(mutations)
        }
    }
}

impl Persist<rusqlite::Connection> for Option<ActiveSignSession> {
    type Update = Self;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
        const SCHEMA_NAME: &str = "frostsnap_active_sign_session";
        const MIGRATIONS: &[&str] = &[
            // Version 0
            "CREATE TABLE IF NOT EXISTS fs_signing_session_state ( state BLOB )",
        ];

        let db_tx = conn.transaction()?;
        migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _params: Self::LoadParams) -> anyhow::Result<Self> {
        let signing_session_state =
            conn.query_row("SELECT state FROM fs_signing_session_state", [], |row| {
                Ok(row.get::<_, BincodeWrapper<ActiveSignSession>>(0)?.0)
            });

        let state = match signing_session_state {
            Ok(signing_session_state) => Some(signing_session_state),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        Ok(state)
    }

    fn persist_update(
        &self,
        conn: &mut rusqlite::Connection,
        update: Self::Update,
    ) -> anyhow::Result<()> {
        match update {
            Some(signing_session_state) => {
                conn.execute(
                    "INSERT INTO fs_signing_session_state (state) VALUES (?1)",
                    params![BincodeWrapper(signing_session_state)],
                )?;
            }
            None => {
                conn.execute("DELETE FROM fs_signing_session_state", [])?;
            }
        }

        Ok(())
    }
}

impl TakeStaged<Option<ActiveSignSession>> for Option<ActiveSignSession> {
    fn take_staged_update(&mut self) -> Option<Option<ActiveSignSession>> {
        Some(self.clone())
    }
}

#[derive(Default)]
pub struct DeviceNames {
    names: HashMap<DeviceId, String>,
    mutations: VecDeque<(DeviceId, String)>,
}

impl DeviceNames {
    pub fn insert(&mut self, device_id: DeviceId, name: String) {
        if self.names.insert(device_id, name.clone()).as_ref() != Some(&name) {
            self.mutations.push_back((device_id, name));
        }
    }

    pub fn get(&self, device_id: DeviceId) -> Option<String> {
        self.names.get(&device_id).cloned()
    }
}

impl TakeStaged<VecDeque<(DeviceId, String)>> for DeviceNames {
    fn take_staged_update(&mut self) -> Option<VecDeque<(DeviceId, String)>> {
        if self.mutations.is_empty() {
            None
        } else {
            Some(core::mem::take(&mut self.mutations))
        }
    }
}

impl Persist<rusqlite::Connection> for DeviceNames {
    type Update = VecDeque<(DeviceId, String)>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
        const SCHEMA_NAME: &str = "frostsnap_device_names";
        const MIGRATIONS: &[&str] = &[
            // Version 0
            "CREATE TABLE IF NOT EXISTS fs_devices ( \
                id BLOB PRIMARY KEY, \
                name TEXT NOT NULL \
            )",
        ];

        let db_tx = conn.transaction()?;
        migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _params: Self::LoadParams) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        let mut stmt = conn.prepare("SELECT id, name FROM fs_devices")?;
        let mut device_names = DeviceNames::default();

        let row_iter = stmt.query_map([], |row| {
            let device_id = row.get::<_, DeviceId>(0)?;
            let name = row.get::<_, String>(1)?;
            Ok((device_id, name))
        })?;

        for row in row_iter {
            let (device_id, name) = row?;
            device_names.names.insert(device_id, name);
        }

        Ok(device_names)
    }

    fn persist_update(
        &self,
        conn: &mut rusqlite::Connection,
        update: Self::Update,
    ) -> anyhow::Result<()> {
        // One transaction, so a failed write keeps none of the batch.
        let db_tx = conn.transaction()?;
        for (id, name) in update {
            db_tx.execute(
                "INSERT OR REPLACE INTO fs_devices (id, name) VALUES (?1, ?2)",
                params![id, name],
            )?;
        }

        db_tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::Persisted;
    use frostsnap_core::coordinator::remote_signing::{RemoteSignSessionId, RemoteSignStatus};
    use frostsnap_core::coordinator::signing::RemoteSignRandomness;
    use frostsnap_core::coordinator::{signing::SigningMutation, Mutation};
    use frostsnap_core::device::KeyPurpose;
    use frostsnap_core::nonce_stream::{NonceStreamId, NonceStreamSegment};
    use frostsnap_core::schnorr_fun::{
        binonce::Nonce,
        fun::{g, marker::*, Point, Scalar, G},
    };
    use frostsnap_core::test::{RunSingleCoordinator, TestEnv, TEST_ENCRYPTION_KEY};
    use frostsnap_core::WireSignTask;
    use rand::SeedableRng;

    fn point(seed: u32) -> Point {
        let scalar = Scalar::<Secret, NonZero>::from(core::num::NonZeroU32::new(seed).unwrap());
        g!(scalar * G).normalize()
    }

    fn device(seed: u8) -> DeviceId {
        DeviceId::new(point(u32::from(seed) * 3 + 1))
    }

    fn new_nonces(seed: u8) -> Mutation {
        let seed32 = u32::from(seed) * 3;
        Mutation::Signing(SigningMutation::NewNonces {
            device_id: device(seed),
            nonce_segment: NonceStreamSegment {
                stream_id: NonceStreamId([seed; 16]),
                nonces: [Nonce([point(seed32 + 2), point(seed32 + 3)])].into(),
                index: 0,
            },
        })
    }

    fn mutation_rows(conn: &rusqlite::Connection) -> usize {
        conn.query_row("SELECT COUNT(*) FROM fs_coordinator_mutations", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    /// Makes every insert fail, the way a full disk would.
    const FAIL_INSERTS: &str =
        "CREATE TRIGGER fail_inserts BEFORE INSERT ON fs_coordinator_mutations
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;";

    #[test]
    fn failed_write_rolls_back_and_a_later_flush_writes_none_of_it() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();
        // Fail the second insert of a batch, so a write that kept half the batch would show.
        conn.execute_batch(
            "CREATE TRIGGER fail_second_insert BEFORE INSERT ON fs_coordinator_mutations
             WHEN (SELECT COUNT(*) FROM fs_coordinator_mutations) >= 1
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();

        let result = coordinator.staged_mutate(&mut conn, |coordinator| {
            coordinator.mutate(new_nonces(1));
            coordinator.mutate(new_nonces(2));
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(mutation_rows(&conn), 0, "half a batch must never persist");
        assert_eq!(
            &*coordinator,
            &FrostCoordinator::load(&mut conn, ()).unwrap()
        );

        // An unrelated flush later writes its own mutation and nothing of the failed batch.
        conn.execute_batch("DROP TRIGGER fail_second_insert")
            .unwrap();
        coordinator
            .staged_mutate(&mut conn, |coordinator| {
                coordinator.mutate(new_nonces(3));
                Ok(())
            })
            .unwrap();
        assert_eq!(mutation_rows(&conn), 1);
        assert!(coordinator.nonces_available(device(1)).is_empty());
        assert!(!coordinator.nonces_available(device(3)).is_empty());
        assert_eq!(
            &*coordinator,
            &FrostCoordinator::load(&mut conn, ()).unwrap()
        );
    }

    #[test]
    fn failed_write_without_a_reload_refuses_later_mutations() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();
        // With the table gone, both the write and the reload fail.
        conn.execute_batch("ALTER TABLE fs_coordinator_mutations RENAME TO moved")
            .unwrap();
        let result = coordinator.staged_mutate(&mut conn, |coordinator| {
            coordinator.mutate(new_nonces(1));
            Ok(())
        });
        assert!(result.is_err());

        conn.execute_batch("ALTER TABLE moved RENAME TO fs_coordinator_mutations")
            .unwrap();
        let refused = coordinator
            .staged_mutate(&mut conn, |_| Ok(()))
            .unwrap_err();
        assert!(refused.to_string().contains("restart the app"), "{refused}");
    }

    #[test]
    fn sign_request_retried_after_a_failed_write_persists_before_it_returns() {
        let mut env = TestEnv::default();
        let mut rng = rand::rngs::StdRng::seed_from_u64(64);
        let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
            3,
            2,
            &mut env,
            &mut rng,
            2,
            KeyPurpose::Test,
        );
        run.restart_coordinator();

        // Give the database everything the run's coordinator logged, then load it from there.
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();
        FrostCoordinator::new()
            .persist_update(&mut conn, run.coordinator_log.iter().cloned().collect())
            .unwrap();
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();

        let devices: Vec<_> = run.devices.keys().copied().collect();
        let access_structure_ref = coordinator
            .iter_access_structures()
            .next()
            .unwrap()
            .access_structure_ref();
        let id = RemoteSignSessionId::new([0x64; 32]);
        let offers = coordinator
            .staged_mutate(&mut conn, |coordinator| {
                Ok(devices[..2]
                    .iter()
                    .map(|&d| {
                        coordinator
                            .offer_to_sign(
                                id,
                                access_structure_ref,
                                WireSignTask::Test {
                                    message: "retry".into(),
                                },
                                d,
                            )
                            .unwrap()
                            .participant_binonces
                    })
                    .collect::<Vec<_>>())
            })
            .unwrap();
        let randomness = RemoteSignRandomness([0x65; 32]);
        let sign = |coordinator: &mut FrostCoordinator| {
            Ok(coordinator.sign_with_nonce_reservation(
                id,
                devices[0],
                &offers,
                &randomness,
                TEST_ENCRYPTION_KEY,
            )?)
        };

        conn.execute_batch(FAIL_INSERTS).unwrap();
        assert!(coordinator.staged_mutate(&mut conn, sign).is_err());
        // Memory is back at the committed state, so the reservation is open and unspent.
        assert!(matches!(
            coordinator
                .get_remote_sign_session(id, devices[0])
                .unwrap()
                .status,
            RemoteSignStatus::Open
        ));
        assert!(coordinator.can_sign_with_nonce_reservation(&offers, &randomness, id, devices[0]));

        conn.execute_batch("DROP TRIGGER fail_inserts").unwrap();
        coordinator.staged_mutate(&mut conn, sign).unwrap();
        // The request only came back after the nonce use reached the database.
        let committed = FrostCoordinator::load(&mut conn, ()).unwrap();
        assert!(matches!(
            committed
                .get_remote_sign_session(id, devices[0])
                .unwrap()
                .status,
            RemoteSignStatus::Used { .. }
        ));
        assert!(!committed.can_sign_with_nonce_reservation(
            &[offers[0].clone(), offers[1].clone()],
            &RemoteSignRandomness([0x66; 32]),
            id,
            devices[0]
        ));
    }

    /// Approves each device's keygen but never finalizes the keygen.
    #[derive(Default)]
    struct HoldFinalize {
        ready: Option<frostsnap_core::KeygenId>,
    }

    impl frostsnap_core::test::Env for HoldFinalize {
        fn user_react_to_coordinator(
            &mut self,
            _run: &mut frostsnap_core::test::Run,
            _coordinator_index: usize,
            message: frostsnap_core::coordinator::CoordinatorToUserMessage,
            _rng: &mut impl rand_core::RngCore,
        ) {
            use frostsnap_core::coordinator::{
                CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
            };
            if let CoordinatorToUserMessage::KeyGen {
                keygen_id,
                inner:
                    CoordinatorToUserKeyGenMessage::KeyGenAck {
                        all_acks_received: true,
                        ..
                    },
            } = message
            {
                self.ready = Some(keygen_id);
            }
        }
    }

    #[test]
    fn failed_write_ends_a_keygen_in_progress() {
        use frostsnap_core::coordinator::BeginKeygen;

        let mut rng = rand::rngs::StdRng::seed_from_u64(65);
        let mut env = HoldFinalize::default();
        let mut run = RunSingleCoordinator::generate(2, &mut rng);
        let devices: Vec<_> = run.devices.keys().copied().collect();
        let begin = run
            .coordinator
            .begin_keygen(
                BeginKeygen::new(devices, 2, "wallet".into(), KeyPurpose::Test, &mut rng),
                &mut rng,
            )
            .unwrap();
        run.extend(begin);
        run.run_until_finished(&mut env, &mut rng).unwrap();
        let keygen_id = env.ready.expect("every device acked");
        run.check_mutations();

        // The database holds what the coordinator logged, and memory also holds the keygen.
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();
        FrostCoordinator::new()
            .persist_update(&mut conn, run.coordinator_log.iter().cloned().collect())
            .unwrap();
        let mut coordinator = Persisted::from_value(run.coordinator.clone());

        conn.execute_batch(FAIL_INSERTS).unwrap();
        let finalize = |coordinator: &mut FrostCoordinator| {
            Ok(coordinator.finalize_keygen(
                keygen_id,
                TEST_ENCRYPTION_KEY,
                &mut rand::rngs::StdRng::seed_from_u64(66),
            )?)
        };
        assert!(coordinator.staged_mutate(&mut conn, finalize).is_err());
        assert_eq!(coordinator.iter_keys().count(), 0);
        assert_eq!(
            &*coordinator,
            &FrostCoordinator::load(&mut conn, ()).unwrap()
        );

        // The keygen is gone, so the user starts it again.
        conn.execute_batch("DROP TRIGGER fail_inserts").unwrap();
        assert!(coordinator.staged_mutate(&mut conn, finalize).is_err());
        assert_eq!(coordinator.iter_keys().count(), 0);
    }

    #[test]
    fn a_mutator_that_fails_after_staging_leaves_nothing_behind() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();
        let failed = coordinator.staged_mutate(&mut conn, |coordinator| {
            coordinator.mutate(new_nonces(1));
            Err::<(), _>(anyhow::anyhow!("stopped part way"))
        });
        assert!(failed.is_err());
        assert!(coordinator.nonces_available(device(1)).is_empty());

        coordinator.staged_mutate(&mut conn, |_| Ok(())).unwrap();
        assert_eq!(mutation_rows(&conn), 0);
    }

    #[test]
    fn device_names_write_keeps_no_partial_batch() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut names = Persisted::<DeviceNames>::new(&mut conn, ()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_second_name BEFORE INSERT ON fs_devices
             WHEN (SELECT COUNT(*) FROM fs_devices) >= 1
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        let failed = names.staged_mutate(&mut conn, |names| {
            names.insert(device(1), "one".into());
            names.insert(device(2), "two".into());
            Ok(())
        });
        assert!(failed.is_err());
        let rows: usize = conn
            .query_row("SELECT COUNT(*) FROM fs_devices", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "half a batch must never persist");
        assert_eq!(names.get(device(1)), None);
    }

    /// A local sign request whose write fails rolls the coordinator back to what's on disk, and
    /// the retried request only comes back once the nonces it uses are recorded as used there.
    /// Otherwise a restart could offer those nonces to another session.
    #[test]
    fn failed_local_sign_request_write_is_retried_before_the_request_goes_out() {
        let mut rng = rand::thread_rng();
        let mut env = TestEnv::default();
        let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
            2,
            2,
            &mut env,
            &mut rng,
            1,
            KeyPurpose::Test,
        );
        run.check_mutations();
        let log = VecDeque::from(run.coordinator_log.clone());

        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        FrostCoordinator::migrate(&mut conn).unwrap();
        FrostCoordinator::new()
            .persist_update(&mut conn, log)
            .unwrap();
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();

        let access_structure_ref = coordinator
            .iter_access_structures()
            .next()
            .unwrap()
            .access_structure_ref();
        let devices = run.device_set();
        let device_id = *devices.iter().next().unwrap();
        let session_id = coordinator
            .staged_mutate(&mut conn, |c| {
                Ok(c.start_sign(
                    access_structure_ref,
                    WireSignTask::Test {
                        message: "retry".into(),
                    },
                    &devices,
                    &mut rand::thread_rng(),
                )?)
            })
            .unwrap();

        let nonces_before = coordinator.nonces_available(device_id);
        conn.execute_batch(FAIL_INSERTS).unwrap();
        let failed = coordinator.staged_mutate(&mut conn, |c| {
            Ok(c.request_device_sign(session_id, device_id, TEST_ENCRYPTION_KEY))
        });
        assert!(failed.is_err());
        assert!(coordinator.staged_mutations().is_empty());
        assert_eq!(
            &*coordinator,
            &FrostCoordinator::load(&mut conn, ()).unwrap(),
            "memory must be back at what's on disk"
        );
        assert_eq!(coordinator.nonces_available(device_id), nonces_before);

        conn.execute_batch("DROP TRIGGER fail_inserts").unwrap();
        coordinator
            .staged_mutate(&mut conn, |c| {
                Ok(c.request_device_sign(session_id, device_id, TEST_ENCRYPTION_KEY))
            })
            .unwrap();
        assert!(coordinator.staged_mutations().is_empty());

        let reloaded = FrostCoordinator::load(&mut conn, ()).unwrap();
        assert_eq!(
            reloaded.nonces_available(device_id),
            coordinator.nonces_available(device_id),
            "the nonces the request uses must be recorded as used on disk"
        );
    }

    /// Writes that succeed behave as before: each batch is written once and nothing stays staged.
    #[test]
    fn successful_writes_leave_nothing_staged() {
        use frostsnap_core::RestorationId;

        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut conn, ()).unwrap();
        let restoration_id = RestorationId::new(&mut rand::thread_rng());
        coordinator
            .staged_mutate(&mut conn, |c| {
                c.start_restoring_key("w".into(), Some(2), KeyPurpose::Test, restoration_id);
                Ok(())
            })
            .unwrap();
        assert!(coordinator.staged_mutations().is_empty());
        coordinator.staged_mutate(&mut conn, |_| Ok(())).unwrap();

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM fs_coordinator_mutations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1, "a written batch must not be written again");
        let reloaded = FrostCoordinator::load(&mut conn, ()).unwrap();
        assert_eq!(reloaded, *coordinator);
    }
}
