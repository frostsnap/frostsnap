use common::{TEST_ENCRYPTION_KEY, TEST_FINGERPRINT};
use frost_backup::ShareBackup;
use frostsnap_core::coordinator::restoration::{
    PhysicalBackupPhase, RecoverShare, RestorationError, RestorationMutation,
    RestorePhysicalBackupError, RestoreRecoverShareError,
};
use frostsnap_core::coordinator::{KeyLocationState, Mutation, ShareLocation};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::message::{
    DeviceRestoration, DeviceToCoordinatorMessage, EnteredPhysicalBackup, HeldShare2,
};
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
    start_as(run, restoration_id);
    restoration_id
}

fn start_as(run: &mut Run, restoration_id: RestorationId) {
    run.coordinator.start_restoring_key(
        "Savings".into(),
        Some(2),
        KeyPurpose::Test,
        restoration_id,
    );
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

fn backup_belongs_elsewhere(error: &RestorePhysicalBackupError) -> Option<&ShareLocation> {
    match error {
        RestorePhysicalBackupError::ShareBelongsElsewhere { location } => Some(location),
        _ => None,
    }
}

fn share_belongs_elsewhere(error: &RestoreRecoverShareError) -> Option<&ShareLocation> {
    match error {
        RestoreRecoverShareError::ShareBelongsElsewhere { location } => Some(location),
        _ => None,
    }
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
        backup_belongs_elsewhere,
        first,
    );
    expect_held_by_restoration(
        run.coordinator
            .check_recover_share_compatible_with_restoration(
                second,
                &held_after_save(entered),
                TEST_ENCRYPTION_KEY,
            ),
        share_belongs_elsewhere,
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

/// Restoration ids are random, and `find_share` goes through restorations in id order. These put
/// the restoration a share is in after the other one, which knows the share's wallet but doesn't
/// hold the share.
const SHARE_IS_IN: RestorationId = RestorationId([0xff; 16]);
const OTHER: RestorationId = RestorationId([0; 16]);

/// A 2-of-3 wallet's backups, and `SHARE_IS_IN` started to restore it.
fn wallet_being_restored(seed: u8) -> (Run, ChaCha20Rng, Vec<ShareBackup>, AccessStructureRef) {
    let mut rng = ChaCha20Rng::from_seed([seed; 32]);
    let mut run = Run::generate(0, &mut rng);
    let (backups, key) =
        ShareBackup::generate_shares(Scalar::random(&mut rng), 2, 3, TEST_FINGERPRINT, &mut rng);
    start_as(&mut run, SHARE_IS_IN);
    (
        run,
        rng,
        backups,
        AccessStructureRef::from_root_shared_key(&key),
    )
}

fn typed(backup: &ShareBackup, device: u8, rng: &mut ChaCha20Rng) -> PhysicalBackupPhase {
    PhysicalBackupPhase {
        backup: EnteredPhysicalBackup {
            enter_physical_id: EnterPhysicalId::new(rng),
            share_image: backup.share_image().non_zero().unwrap(),
        },
        from: DeviceId([device; 33]),
    }
}

fn hold(
    run: &mut Run,
    restoration_id: RestorationId,
    device: u8,
    held_share: HeldShare2,
) -> Result<(), RestoreRecoverShareError> {
    let recover_share = RecoverShare {
        held_by: DeviceId([device; 33]),
        held_share,
    };
    run.coordinator.add_recovery_share_to_restoration(
        restoration_id,
        &recover_share,
        TEST_ENCRYPTION_KEY,
    )
}

/// A save of the wallet's first backup to `SHARE_IS_IN` that the device hasn't confirmed yet.
fn save_first_share(
    run: &mut Run,
    rng: &mut ChaCha20Rng,
    backups: &[ShareBackup],
) -> PhysicalBackupPhase {
    let saved = typed(&backups[0], 90, rng);
    let _ = run
        .coordinator
        .tell_device_to_save_physical_backup(saved, SHARE_IS_IN);
    saved
}

/// A save of the wallet's first backup to `SHARE_IS_IN` that the device never confirmed.
fn keep_first_share(
    run: &mut Run,
    rng: &mut ChaCha20Rng,
    backups: &[ShareBackup],
) -> PhysicalBackupPhase {
    let saved = save_first_share(run, rng, backups);
    run.coordinator
        .stop_waiting_for_save(saved.from, saved.backup.share_image);
    saved
}

/// `OTHER` recovers the wallet's key from its other two backups.
fn recover_the_key_in_other(run: &mut Run, backups: &[ShareBackup]) {
    start_as(run, OTHER);
    hold(run, OTHER, 91, held_share(&backups[1], None)).unwrap();
    hold(run, OTHER, 92, held_share(&backups[2], None)).unwrap();
    assert!(run
        .coordinator
        .get_restoration_state(OTHER)
        .unwrap()
        .is_restorable());
}

fn check_typed(
    run: &Run,
    restoration_id: RestorationId,
    phase: PhysicalBackupPhase,
) -> Result<(), RestorePhysicalBackupError> {
    run.coordinator
        .check_physical_backup_compatible_with_restoration(
            restoration_id,
            phase,
            TEST_ENCRYPTION_KEY,
        )
}

fn check_held(
    run: &Run,
    restoration_id: RestorationId,
    recover_share: &RecoverShare,
) -> Result<(), RestoreRecoverShareError> {
    run.coordinator
        .check_recover_share_compatible_with_restoration(
            restoration_id,
            recover_share,
            TEST_ENCRYPTION_KEY,
        )
}

/// Neither a typed backup of the kept share nor the device that may hold the share can go into
/// another restoration once that one recovers the wallet's key. The device can still join the
/// restoration the save went to.
#[test]
fn a_restoration_with_the_key_cannot_take_a_kept_share() {
    let (mut run, mut rng, backups, _) = wallet_being_restored(47);
    let saved = keep_first_share(&mut run, &mut rng, &backups);
    recover_the_key_in_other(&mut run, &backups);

    expect_held_by_restoration(
        check_typed(&run, OTHER, typed(&backups[0], 93, &mut rng)),
        backup_belongs_elsewhere,
        SHARE_IS_IN,
    );
    expect_held_by_restoration(
        check_held(&run, OTHER, &held_after_save(saved)),
        share_belongs_elsewhere,
        SHARE_IS_IN,
    );
    let joins = check_held(&run, SHARE_IS_IN, &held_after_save(saved));
    assert!(joins.is_ok(), "{joins:?}");
}

/// A device of the wallet that holds the kept share names the wallet's access structure, and so
/// does `OTHER`, from another such device.
#[test]
fn a_restoration_naming_the_wallet_cannot_take_a_kept_share() {
    let (mut run, mut rng, backups, wallet) = wallet_being_restored(48);
    keep_first_share(&mut run, &mut rng, &backups);
    start_as(&mut run, OTHER);
    hold(&mut run, OTHER, 91, held_share(&backups[1], Some(wallet))).unwrap();

    expect_held_by_restoration(
        hold(&mut run, OTHER, 93, held_share(&backups[0], Some(wallet))),
        share_belongs_elsewhere,
        SHARE_IS_IN,
    );
}

#[test]
fn a_restoration_with_the_key_cannot_take_a_share_being_saved() {
    let (mut run, mut rng, backups, _) = wallet_being_restored(50);
    save_first_share(&mut run, &mut rng, &backups);
    recover_the_key_in_other(&mut run, &backups);

    expect_held_by_restoration(
        check_typed(&run, OTHER, typed(&backups[0], 93, &mut rng)),
        backup_belongs_elsewhere,
        SHARE_IS_IN,
    );
}

/// A share a device in `SHARE_IS_IN` holds can't go into `OTHER`, though another device with the
/// same share can still go into `SHARE_IS_IN`.
#[test]
fn a_restoration_with_the_key_cannot_take_a_held_share() {
    let (mut run, mut rng, backups, _) = wallet_being_restored(49);
    hold(&mut run, SHARE_IS_IN, 90, held_share(&backups[0], None)).unwrap();
    recover_the_key_in_other(&mut run, &backups);

    expect_held_by_restoration(
        check_typed(&run, OTHER, typed(&backups[0], 93, &mut rng)),
        backup_belongs_elsewhere,
        SHARE_IS_IN,
    );
    let redundant = check_typed(&run, SHARE_IS_IN, typed(&backups[0], 94, &mut rng));
    assert!(redundant.is_ok(), "{redundant:?}");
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
