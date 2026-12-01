use common::{TEST_ENCRYPTION_KEY, TEST_FINGERPRINT};
use frost_backup::ShareBackup;
use frostsnap_core::coordinator::restoration::{
    PhysicalBackupPhase, RecoverShare, RestorationError, RestorationMutation,
    RestorePhysicalBackupError, RestoreRecoverShareError,
};
use frostsnap_core::coordinator::{KeyLocationState, Mutation, ShareLocation};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::message::{DeviceRestoration, DeviceToCoordinatorMessage, HeldShare2};
use frostsnap_core::{AccessStructureRef, DeviceId, EnterPhysicalId, RestorationId};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use schnorr_fun::fun::Scalar;

mod common;
mod env;
use crate::common::Run;
use crate::env::TestEnv;

fn held_share(
    backup: &ShareBackup,
    claimed_access_structure: Option<AccessStructureRef>,
) -> HeldShare2 {
    HeldShare2 {
        access_structure_ref: claimed_access_structure,
        share_image: backup.share_image().non_zero().unwrap(),
        threshold: Some(2),
        key_name: Some("Savings".into()),
        purpose: Some(KeyPurpose::Test),
        needs_consolidation: claimed_access_structure.is_none(),
    }
}

fn start(run: &mut Run, rng: &mut ChaCha20Rng) -> RestorationId {
    let restoration_id = RestorationId::new(rng);
    run.coordinator.start_restoring_key(
        "Savings".into(),
        Some(2),
        KeyPurpose::Test,
        restoration_id,
    );
    restoration_id
}

#[test]
fn a_backup_being_saved_counts_as_held() {
    let mut rng = ChaCha20Rng::from_seed([41u8; 32]);
    let mut env = TestEnv::default();
    let mut run = Run::generate(0, &mut rng);
    let (backups, _) =
        ShareBackup::generate_shares(Scalar::random(&mut rng), 2, 2, TEST_FINGERPRINT, &mut rng);
    let mut entered = vec![];
    for _ in 0..2 {
        let device_id = run.new_device(&mut rng);
        env.backup_to_enter.insert(device_id, backups[0].clone());
        let enter = run
            .coordinator
            .tell_device_to_load_physical_backup(EnterPhysicalId::new(&mut rng), device_id);
        run.extend(enter);
        run.run_until_finished(&mut env, &mut rng).unwrap();
        entered.push(*env.physical_backups_entered.last().unwrap());
    }
    let first = start(&mut run, &mut rng);
    let second = start(&mut run, &mut rng);

    // The device never confirms, so the save stays pending.
    let _ = run
        .coordinator
        .tell_device_to_save_physical_backup(entered[0], first);

    match run
        .coordinator
        .check_physical_backup_compatible_with_restoration(second, entered[1], TEST_ENCRYPTION_KEY)
    {
        Err(RestorePhysicalBackupError::ShareBelongsElsewhere { location }) => {
            assert_eq!(
                location.key_state,
                KeyLocationState::Restoring {
                    restoration_id: first
                }
            );
            assert_eq!(location.device_ids, vec![entered[0].from]);
        }
        other => panic!("expected ShareBelongsElsewhere, got {other:?}"),
    }
}

/// The same backup entered on two devices, and a save of it to a new restoration from the first
/// that the app stopped waiting for: the device went before confirming it (#661).
fn unconfirmed_save(seed: u8) -> (Run, ChaCha20Rng, [PhysicalBackupPhase; 2], RestorationId) {
    let mut rng = ChaCha20Rng::from_seed([seed; 32]);
    let mut env = TestEnv::default();
    let mut run = Run::generate(0, &mut rng);
    let (backups, _) =
        ShareBackup::generate_shares(Scalar::random(&mut rng), 2, 2, TEST_FINGERPRINT, &mut rng);
    let mut entered = vec![];
    for _ in 0..2 {
        let device_id = run.new_device(&mut rng);
        env.backup_to_enter.insert(device_id, backups[0].clone());
        let enter = run
            .coordinator
            .tell_device_to_load_physical_backup(EnterPhysicalId::new(&mut rng), device_id);
        run.extend(enter);
        run.run_until_finished(&mut env, &mut rng).unwrap();
        entered.push(*env.physical_backups_entered.last().unwrap());
    }
    let restoration_id = start(&mut run, &mut rng);
    let _ = run
        .coordinator
        .tell_device_to_save_physical_backup(entered[0], restoration_id);
    run.coordinator
        .stop_waiting_for_save(entered[0].from, entered[0].backup.share_image);
    (run, rng, [entered[0], entered[1]], restoration_id)
}

/// What the device would say it holds, had it saved the backup.
fn held_after_save(phase: PhysicalBackupPhase) -> RecoverShare {
    RecoverShare {
        held_by: phase.from,
        held_share: HeldShare2 {
            access_structure_ref: None,
            share_image: phase.backup.share_image,
            threshold: Some(2),
            key_name: Some("Savings".into()),
            purpose: Some(KeyPurpose::Test),
            needs_consolidation: true,
        },
    }
}

fn expect_held_by_restoration<T: std::fmt::Debug>(
    result: Result<(), T>,
    location: impl Fn(&T) -> Option<&ShareLocation>,
    restoration_id: RestorationId,
) {
    let error = result.expect_err("the share was let into another restoration");
    let location = location(&error).unwrap_or_else(|| panic!("got {error:?}"));
    assert_eq!(
        location.key_state,
        KeyLocationState::Restoring { restoration_id }
    );
}

/// The device may or may not have saved the backup, so the share isn't counted as on it: the
/// backup can be entered on it again, or the share it holds enrolled.
#[test]
fn a_save_no_longer_waited_for_does_not_count_as_held() {
    let (run, _, [entered, _], restoration_id) = unconfirmed_save(44);

    assert!(run
        .coordinator
        .check_physical_backup_compatible_with_restoration(
            restoration_id,
            entered,
            TEST_ENCRYPTION_KEY
        )
        .is_ok());
    assert!(run
        .coordinator
        .check_recover_share_compatible_with_restoration(
            restoration_id,
            &held_after_save(entered),
            TEST_ENCRYPTION_KEY
        )
        .is_ok());
}

/// The share may be in the restoration the save went to, so no other restoration can take it,
/// even once a late confirmation has been refused.
#[test]
fn a_save_no_longer_waited_for_keeps_the_share_for_its_restoration() {
    let (mut run, mut rng, [entered, elsewhere], first) = unconfirmed_save(45);
    let second = start(&mut run, &mut rng);

    let late = DeviceToCoordinatorMessage::Restoration(DeviceRestoration::PhysicalSaved(
        entered.backup.share_image,
    ));
    assert!(run
        .coordinator
        .recv_device_message(entered.from, late)
        .is_err());

    expect_held_by_restoration(
        run.coordinator
            .check_physical_backup_compatible_with_restoration(
                second,
                elsewhere,
                TEST_ENCRYPTION_KEY,
            ),
        |error| match error {
            RestorePhysicalBackupError::ShareBelongsElsewhere { location } => Some(location),
            _ => None,
        },
        first,
    );
    expect_held_by_restoration(
        run.coordinator
            .check_recover_share_compatible_with_restoration(
                second,
                &held_after_save(entered),
                TEST_ENCRYPTION_KEY,
            ),
        |error| match error {
            RestoreRecoverShareError::ShareBelongsElsewhere { location } => Some(location),
            _ => None,
        },
        first,
    );
}

#[test]
fn cancelling_a_restoration_frees_the_shares_it_kept() {
    let (mut run, mut rng, [_, elsewhere], first) = unconfirmed_save(46);
    let second = start(&mut run, &mut rng);

    run.coordinator.cancel_restoration(first);

    assert!(run
        .coordinator
        .check_physical_backup_compatible_with_restoration(second, elsewhere, TEST_ENCRYPTION_KEY)
        .is_ok());
}

#[test]
fn a_share_naming_a_wallet_being_restored_is_found_there() {
    let mut rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut env = TestEnv::default();
    let mut run = Run::start_after_keygen(3, 2, &mut env, &mut rng, KeyPurpose::Test);
    let claimed_access_structure = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let (backups, _) =
        ShareBackup::generate_shares(Scalar::random(&mut rng), 2, 2, TEST_FINGERPRINT, &mut rng);
    run.clear_coordinator();
    let first = RestorationId::new(&mut rng);
    run.coordinator
        .start_restoring_key_from_recover_share(
            &RecoverShare {
                held_by: DeviceId([90; 33]),
                held_share: held_share(&backups[0], Some(claimed_access_structure)),
            },
            first,
        )
        .unwrap();

    let location = run
        .coordinator
        .find_share(
            backups[1].share_image().non_zero().unwrap(),
            Some(claimed_access_structure),
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();
    assert_eq!(
        location.key_state,
        KeyLocationState::Restoring {
            restoration_id: first
        }
    );
    assert!(run
        .coordinator
        .find_share(
            backups[1].share_image().non_zero().unwrap(),
            None,
            TEST_ENCRYPTION_KEY,
        )
        .is_none());
}

/// Restorations from before the duplicate checks, written straight to state, each restoring the
/// same key under a different access structure.
#[test]
fn a_restoration_of_a_key_the_app_has_is_blocked_and_cannot_finish() {
    let mut rng = ChaCha20Rng::from_seed([43u8; 32]);
    let mut run = Run::generate(0, &mut rng);
    let secret = Scalar::random(&mut rng);
    let mut legacy = vec![];
    for device in [90u8, 92] {
        let (backups, _) = ShareBackup::generate_shares(secret, 2, 2, TEST_FINGERPRINT, &mut rng);
        let restoration_id = start(&mut run, &mut rng);
        for (i, backup) in backups.iter().enumerate() {
            run.coordinator.mutate(Mutation::Restoration(
                RestorationMutation::RestorationProgress2 {
                    restoration_id,
                    device_id: DeviceId([device + i as u8; 33]),
                    held_share: held_share(backup, None),
                },
            ));
        }
        legacy.push(restoration_id);
    }
    assert_eq!(
        run.coordinator.restored_wallet_already_exists(legacy[1]),
        None
    );

    let restored = run
        .coordinator
        .finish_restoring(legacy[0], TEST_ENCRYPTION_KEY, &mut rng)
        .unwrap();
    assert_eq!(
        run.coordinator.restored_wallet_already_exists(legacy[1]),
        Some("Savings".into())
    );
    let err = run
        .coordinator
        .finish_restoring(legacy[1], TEST_ENCRYPTION_KEY, &mut rng)
        .unwrap_err();
    assert!(matches!(err, RestorationError::AlreadyExists { .. }));
    assert!(run.coordinator.get_restoration_state(legacy[1]).is_some());
    let key = run.coordinator.get_frost_key(restored.key_id).unwrap();
    assert_eq!(key.access_structures().count(), 1);
}
