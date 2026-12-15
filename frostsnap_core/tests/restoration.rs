use common::TEST_ENCRYPTION_KEY;
use frostsnap_core::coordinator::restoration::{
    ConsolidateError, PendingConsolidation, RecoverShare, RestorationError, RestorationMutation,
};
use frostsnap_core::coordinator::{BeginKeygen, Mutation};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::{
    AccessStructureId, AccessStructureRef, DeviceId, EnterPhysicalId, KeyId, SymmetricKey,
    WireSignTask,
};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use schnorr_fun::fun::prelude::*;
use schnorr_fun::Schnorr;
use std::collections::BTreeSet;

mod common;
mod env;
use crate::common::Run;
use crate::env::TestEnv;

#[test]
fn restore_2_of_3_with_physical_backups_propagates_threshold() {
    let mut test_rng = ChaCha20Rng::from_seed([99u8; 32]);
    let mut env = TestEnv::default();

    // Create a 2-of-3 key
    let mut run =
        Run::start_after_keygen_and_nonces(3, 2, &mut env, &mut test_rng, 2, KeyPurpose::Test);

    let device_set = run.device_set();
    let _devices: Vec<_> = device_set.iter().cloned().collect();

    let key_data = run.coordinator.iter_keys().next().unwrap();
    let access_structure_ref = key_data
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    // Display backups for all devices
    for &device_id in &device_set {
        let display_backup = run
            .coordinator
            .request_device_display_backup(device_id, access_structure_ref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(display_backup);
    }
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    assert_eq!(env.backups.len(), 3);

    // Get the backups
    let backups: Vec<_> = env
        .backups
        .values()
        .map(|(_, backup)| backup.clone())
        .collect();

    // Clear the coordinator and create fresh devices to simulate starting fresh restoration
    run.clear_coordinator();
    let devices: Vec<_> = (0..3).map(|_| run.new_device(&mut test_rng)).collect();

    // Assign backups to devices before they enter them
    for (i, &device_id) in devices.iter().enumerate() {
        env.backup_to_enter.insert(device_id, backups[i].clone());
    }

    // Start restoration WITHOUT specifying threshold
    let restoration_id = frostsnap_core::RestorationId::new(&mut test_rng);
    run.coordinator.start_restoring_key(
        "Restored Wallet".to_string(),
        None, // No threshold specified
        KeyPurpose::Test,
        restoration_id,
    );

    // First device enters its backup - coordinator doesn't know threshold yet
    let enter_physical_id_1 = EnterPhysicalId::new(&mut test_rng);
    let enter_backup_1 = run
        .coordinator
        .tell_device_to_load_physical_backup(enter_physical_id_1, devices[0]);
    run.extend(enter_backup_1);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    let physical_backup_phase_1 = *env
        .physical_backups_entered
        .last()
        .expect("Should have a physical backup phase");

    // Check and save the first backup
    let check_result = run
        .coordinator
        .check_physical_backup_compatible_with_restoration(
            restoration_id,
            physical_backup_phase_1,
            TEST_ENCRYPTION_KEY,
        );
    assert!(check_result.is_ok(), "First backup should be compatible");

    let save_messages_1 = run
        .coordinator
        .tell_device_to_save_physical_backup(physical_backup_phase_1, restoration_id);
    run.extend(save_messages_1);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Second device enters its backup
    let enter_physical_id_2 = EnterPhysicalId::new(&mut test_rng);
    let enter_backup_2 = run
        .coordinator
        .tell_device_to_load_physical_backup(enter_physical_id_2, devices[1]);
    run.extend(enter_backup_2);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    let physical_backup_phase_2 = *env
        .physical_backups_entered
        .last()
        .expect("Should have a physical backup phase");

    let save_messages_2 = run
        .coordinator
        .tell_device_to_save_physical_backup(physical_backup_phase_2, restoration_id);
    run.extend(save_messages_2);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Third device enters its backup
    let enter_physical_id_3 = EnterPhysicalId::new(&mut test_rng);
    let enter_backup_3 = run
        .coordinator
        .tell_device_to_load_physical_backup(enter_physical_id_3, devices[2]);
    run.extend(enter_backup_3);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    let physical_backup_phase_3 = *env
        .physical_backups_entered
        .last()
        .expect("Should have a physical backup phase");

    let save_messages_3 = run
        .coordinator
        .tell_device_to_save_physical_backup(physical_backup_phase_3, restoration_id);
    run.extend(save_messages_3);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Check that the second device has the threshold in its saved backup
    let device_2 = run.device(devices[1]);
    let saved_backups_2 = device_2.saved_backups();

    let saved_backup_2 = saved_backups_2
        .get(&physical_backup_phase_2.backup.share_image)
        .expect("Second device should have saved the backup");

    assert_eq!(
        saved_backup_2.threshold,
        Some(2),
        "Second device should know the threshold is 2 (discovered through fuzzy recovery when it entered its share)"
    );

    // Check that the third device has the threshold in its saved backup
    let device_3 = run.device(devices[2]);
    let saved_backups_3 = device_3.saved_backups();

    let saved_backup_3 = saved_backups_3
        .get(&physical_backup_phase_3.backup.share_image)
        .expect("Third device should have saved the backup");

    assert_eq!(
        saved_backup_3.threshold,
        Some(2),
        "Third device should know the threshold is 2 (discovered through fuzzy recovery of first two shares)"
    );

    // Now finish the restoration
    let restoration_state = run
        .coordinator
        .get_restoration_state(restoration_id)
        .expect("Restoration should exist");

    assert!(
        restoration_state.is_restorable(),
        "Should be restorable with 2 out of 3 shares"
    );

    let restored_access_structure_ref = run
        .coordinator
        .finish_restoring(restoration_id, TEST_ENCRYPTION_KEY, &mut test_rng)
        .expect("Should finish restoring");

    // Verify the key was restored with the correct threshold
    let _restored_key = run
        .coordinator
        .get_frost_key(restored_access_structure_ref.key_id)
        .expect("Restored key should exist");

    let restored_access_structure = run
        .coordinator
        .get_access_structure(restored_access_structure_ref)
        .expect("Restored access structure should exist");

    assert_eq!(
        restored_access_structure.threshold(),
        2,
        "Restored key should have threshold of 2"
    );

    // Now consolidate the physical backups on all devices
    for &device_id in &devices {
        for as_ref in run.coordinator.pending_physical_consolidations(device_id) {
            let consolidate_messages = run
                .coordinator
                .consolidate_pending_physical_backups(device_id, as_ref, TEST_ENCRYPTION_KEY)
                .unwrap();
            run.extend(consolidate_messages);
        }
    }

    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Verify all devices now have properly encrypted shares
    for (i, &device_id) in devices.iter().enumerate() {
        assert!(
            run.coordinator
                .pending_physical_consolidations(device_id)
                .is_empty(),
            "Device {:?} should have all backups consolidated",
            device_id
        );

        // Verify the device actually has the encrypted share
        let device = run.device(device_id);
        let share_index = backups[i].index().non_zero().unwrap();
        let _encrypted_share = device
            .get_encrypted_share(restored_access_structure_ref, share_index)
            .unwrap_or_else(|| {
                panic!(
                    "Device {:?} should have consolidated share at index {:?}",
                    device_id, share_index
                )
            });
    }

    // Verify the restored access structure matches the original
    assert_eq!(
        restored_access_structure_ref, access_structure_ref,
        "Restored access structure should match original"
    );
}

#[test]
fn deleting_restoration_shares_reverts_state() {
    let mut test_rng = ChaCha20Rng::from_seed([100u8; 32]);
    let mut env = TestEnv::default();

    // Create a 2-of-3 key
    let mut run =
        Run::start_after_keygen_and_nonces(3, 2, &mut env, &mut test_rng, 2, KeyPurpose::Test);

    let device_set = run.device_set();
    let key_data = run.coordinator.iter_keys().next().unwrap();
    let access_structure_ref = key_data
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    // Display backups for all devices
    for &device_id in &device_set {
        let display_backup = run
            .coordinator
            .request_device_display_backup(device_id, access_structure_ref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(display_backup);
    }
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    let backups: Vec<_> = env
        .backups
        .values()
        .map(|(_, backup)| backup.clone())
        .collect();

    // Clear the coordinator and create fresh devices
    run.clear_coordinator();
    let devices: Vec<_> = (0..3).map(|_| run.new_device(&mut test_rng)).collect();

    for (i, &device_id) in devices.iter().enumerate() {
        env.backup_to_enter.insert(device_id, backups[i].clone());
    }

    // Start restoration
    let restoration_id = frostsnap_core::RestorationId::new(&mut test_rng);
    run.coordinator.start_restoring_key(
        "Test Wallet".to_string(),
        None,
        KeyPurpose::Test,
        restoration_id,
    );

    // Add all three shares
    for &device_id in &devices {
        let enter_physical_id = EnterPhysicalId::new(&mut test_rng);
        let enter_backup = run
            .coordinator
            .tell_device_to_load_physical_backup(enter_physical_id, device_id);
        run.extend(enter_backup);
        run.run_until_finished(&mut env, &mut test_rng).unwrap();

        let physical_backup_phase = *env
            .physical_backups_entered
            .last()
            .expect("Should have a physical backup phase");

        let save_messages = run
            .coordinator
            .tell_device_to_save_physical_backup(physical_backup_phase, restoration_id);
        run.extend(save_messages);
        run.run_until_finished(&mut env, &mut test_rng).unwrap();
    }

    // Before removal: we have 3 shares and the key is recovered
    let restoration_state_before = run
        .coordinator
        .get_restoration_state(restoration_id)
        .expect("Restoration should exist");

    assert!(
        restoration_state_before.is_restorable(),
        "Should be restorable with 3 shares"
    );
    assert_eq!(
        restoration_state_before.status().shares.len(),
        3,
        "Should have 3 shares"
    );
    assert!(
        restoration_state_before.status().shared_key.is_some(),
        "Shared key should be recovered"
    );

    // Remove the third share
    run.coordinator
        .delete_restoration_share(restoration_id, devices[2]);

    // After removal: we should still have 2 shares and key still recovered (2-of-3 only needs 2)
    let restoration_state_after_one_removal = run
        .coordinator
        .get_restoration_state(restoration_id)
        .expect("Restoration should exist");

    assert!(
        restoration_state_after_one_removal.is_restorable(),
        "Should still be restorable with 2 shares"
    );
    assert_eq!(
        restoration_state_after_one_removal.status().shares.len(),
        2,
        "Should have 2 shares after removal"
    );
    assert!(
        restoration_state_after_one_removal
            .status()
            .shared_key
            .is_some(),
        "Shared key should still be recovered with 2 shares"
    );

    // Remove another share - now we should lose the shared_key
    run.coordinator
        .delete_restoration_share(restoration_id, devices[1]);

    let restoration_state_after_two_removals = run
        .coordinator
        .get_restoration_state(restoration_id)
        .expect("Restoration should exist");

    assert!(
        !restoration_state_after_two_removals.is_restorable(),
        "Should NOT be restorable with only 1 share (need 2 for 2-of-3)"
    );
    assert_eq!(
        restoration_state_after_two_removals.status().shares.len(),
        1,
        "Should have 1 share after second removal"
    );
    assert!(
        restoration_state_after_two_removals
            .status()
            .shared_key
            .is_none(),
        "Shared key should be None with only 1 share"
    );
}

#[test]
fn consolidate_backup_with_polynomial_checksum_validation() {
    let mut test_rng = ChaCha20Rng::from_seed([43u8; 32]);
    let mut env = TestEnv::default();

    // Do a 2-of-2 keygen to get valid keys
    let mut run =
        Run::start_after_keygen_and_nonces(2, 2, &mut env, &mut test_rng, 2, KeyPurpose::Test);

    let device_set = run.device_set();
    let key_data = run.coordinator.iter_keys().next().unwrap();
    let access_structure_ref = key_data
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    // Display backups for all devices
    for &device_id in &device_set {
        let display_backup = run
            .coordinator
            .request_device_display_backup(device_id, access_structure_ref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(display_backup);
    }
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Now we have backups in env.backups
    assert_eq!(env.backups.len(), 2);

    // Pick the first device
    let device_id = *env.backups.keys().next().unwrap();
    let (_, backup) = env.backups.get(&device_id).unwrap().clone();

    // Assign the backup for this device to enter
    env.backup_to_enter.insert(device_id, backup);

    // Tell the device to enter backup mode
    let enter_physical_id = frostsnap_core::EnterPhysicalId::new(&mut test_rng);
    let enter_backup = run
        .coordinator
        .tell_device_to_load_physical_backup(enter_physical_id, device_id);
    run.extend(enter_backup);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // The env should have received an EnterBackup message and we simulate entering it
    // The TestEnv will handle entering the backup we already have for this device

    // Get the PhysicalBackupPhase from the env that was populated when the device responded
    let physical_backup_phase = *env
        .physical_backups_entered
        .last()
        .expect("Should have a physical backup phase");

    let consolidate = run
        .coordinator
        .tell_device_to_consolidate_physical_backup(
            physical_backup_phase,
            access_structure_ref,
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();
    run.extend(consolidate);

    // This should succeed because the polynomial checksum is valid
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Verify that the device now has the consolidated share
    let device = run.device(device_id);
    let _encrypted_share = device
        .get_encrypted_share(
            access_structure_ref,
            physical_backup_phase.backup.share_image.index,
        )
        .expect("Device should have the consolidated share");

    // Verify the coordinator also knows about this share
    assert!(
        run.coordinator.knows_about_share(
            device_id,
            access_structure_ref,
            physical_backup_phase.backup.share_image.index
        ),
        "Coordinator should know about the consolidated share"
    );
}

#[test]
fn delete_share_and_recover_then_sign() {
    let schnorr = Schnorr::<sha2::Sha256>::verify_only();
    let mut test_rng = ChaCha20Rng::from_seed([101u8; 32]);
    let mut env = TestEnv::default();

    // Create a 2-of-3 key with nonces ready for signing
    let mut run =
        Run::start_after_keygen_and_nonces(3, 2, &mut env, &mut test_rng, 2, KeyPurpose::Test);

    let device_list: Vec<_> = run.device_set().into_iter().collect();
    let key_data = run.coordinator.iter_keys().next().unwrap().clone();
    let access_structure_ref = key_data
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    // Delete share from device 2
    let device_to_delete = device_list[2];
    run.coordinator
        .delete_share(access_structure_ref, device_to_delete)
        .expect("Should delete share");

    // Verify device 2 is no longer in the access structure
    let access_structure = run
        .coordinator
        .get_access_structure(access_structure_ref)
        .unwrap();
    assert!(
        !access_structure.devices().any(|d| d == device_to_delete),
        "Device should no longer be in access structure"
    );

    // Ask the device what shares it has - the test env will auto-recover via recover_share()
    let messages = run.coordinator.request_held_shares(device_to_delete);
    run.extend(messages);
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    // Verify device 2 is back in the access structure
    let access_structure = run
        .coordinator
        .get_access_structure(access_structure_ref)
        .unwrap();
    assert!(
        access_structure.devices().any(|d| d == device_to_delete),
        "Device should be back in access structure"
    );

    // Sign with devices [1, 2] to prove the restored share works
    env.signatures.clear();
    let task2 = WireSignTask::Test {
        message: "after restoration".into(),
    };
    let checked_task2 = task2
        .clone()
        .check(key_data.complete_key.master_appkey, KeyPurpose::Test)
        .unwrap();
    let signing_set2 = BTreeSet::from_iter([device_list[1], device_list[2]]);
    let session_id2 = run
        .coordinator
        .start_sign(access_structure_ref, task2, &signing_set2, &mut test_rng)
        .unwrap();

    for &device_id in &signing_set2 {
        let sign_req =
            run.coordinator
                .request_device_sign(session_id2, device_id, TEST_ENCRYPTION_KEY);
        run.extend(sign_req);
    }
    run.run_until_finished(&mut env, &mut test_rng).unwrap();
    assert!(
        checked_task2.verify_final_signatures(&schnorr, env.signatures.get(&session_id2).unwrap())
    );
}

fn queue_consolidation(
    run: &mut Run,
    device_id: frostsnap_core::DeviceId,
    asr: AccessStructureRef,
) {
    run.coordinator.mutate(Mutation::Restoration(
        RestorationMutation::DeviceNeedsConsolidation(PendingConsolidation {
            device_id,
            access_structure_ref: asr,
            share_index: s!(1).public(),
        }),
    ));
}

#[test]
fn consolidate_reports_missing_wallet_without_blaming_the_key() {
    let mut test_rng = ChaCha20Rng::from_seed([7u8; 32]);
    let mut env = TestEnv::default();
    let mut run =
        Run::start_after_keygen_and_nonces(2, 2, &mut env, &mut test_rng, 1, KeyPurpose::Test);
    let device_id = *run.device_set().iter().next().unwrap();

    let missing = AccessStructureRef {
        key_id: KeyId([0u8; 32]),
        access_structure_id: AccessStructureId([0u8; 32]),
    };
    queue_consolidation(&mut run, device_id, missing);

    let err = run
        .coordinator
        .consolidate_pending_physical_backups(device_id, missing, TEST_ENCRYPTION_KEY)
        .unwrap_err();
    assert!(
        matches!(err, ConsolidateError::WalletNotFound { access_structure_ref } if access_structure_ref == missing),
        "a wallet the coordinator has never seen must be WalletNotFound, got {err:?}"
    );
}

#[test]
fn consolidate_reports_wrong_key() {
    let mut test_rng = ChaCha20Rng::from_seed([8u8; 32]);
    let mut env = TestEnv::default();
    let mut run =
        Run::start_after_keygen_and_nonces(2, 2, &mut env, &mut test_rng, 1, KeyPurpose::Test);
    let device_id = *run.device_set().iter().next().unwrap();

    let asr = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    queue_consolidation(&mut run, device_id, asr);

    let wrong_key = SymmetricKey([0xAA; 32]);
    let err = run
        .coordinator
        .consolidate_pending_physical_backups(device_id, asr, wrong_key)
        .unwrap_err();
    assert!(
        matches!(err, ConsolidateError::CannotDecrypt { access_structure_ref } if access_structure_ref == asr),
        "an existing wallet that won't decrypt must be CannotDecrypt, got {err:?}"
    );
}

#[test]
fn per_ref_consolidation_uses_each_wallets_own_key() {
    // A device can hold pending consolidations for several wallets under different
    // keys (e.g. one from before the app key was invalidated and recreated).
    // Consolidation must use each wallet's own key: the right key opens its wallet
    // while a wrong key for another wallet on the same device returns CannotDecrypt
    // for that wallet alone, not a batch failure.
    let mut test_rng = ChaCha20Rng::from_seed([9u8; 32]);
    let mut env = TestEnv::default();

    // Wallet A under the default key.
    let mut run = Run::start_after_keygen(2, 2, &mut env, &mut test_rng, KeyPurpose::Test);
    let device_id = *run.device_set().iter().next().unwrap();
    let ref_a = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    // Wallet B, same devices, under a different key. A fresh env keeps the keygen
    // bookkeeping (which asserts each share arrives once) clean for the 2nd round.
    let key_b = SymmetricKey([0xBB; 32]);
    let mut env_b = TestEnv {
        keygen_encryption_key: Some(key_b),
        ..Default::default()
    };
    let begin_b = BeginKeygen::new(
        run.device_set().into_iter().collect(),
        2,
        "wallet B".to_string(),
        KeyPurpose::Test,
        &mut test_rng,
    );
    let keygen_init = run
        .coordinator
        .begin_keygen(begin_b, &mut test_rng)
        .unwrap();
    run.extend(keygen_init);
    run.run_until_finished(&mut env_b, &mut test_rng).unwrap();
    let ref_b = run
        .coordinator
        .iter_keys()
        .map(|k| k.access_structures().next().unwrap().access_structure_ref())
        .find(|r| *r != ref_a)
        .unwrap();

    queue_consolidation(&mut run, device_id, ref_a);
    queue_consolidation(&mut run, device_id, ref_b);
    assert_eq!(
        run.coordinator
            .pending_physical_consolidations(device_id)
            .len(),
        2
    );

    // A's key opens A; the same key does NOT open B on the same device...
    assert!(run
        .coordinator
        .consolidate_pending_physical_backups(device_id, ref_a, TEST_ENCRYPTION_KEY)
        .is_ok());
    assert!(matches!(
        run.coordinator
            .consolidate_pending_physical_backups(device_id, ref_b, TEST_ENCRYPTION_KEY)
            .unwrap_err(),
        ConsolidateError::CannotDecrypt { access_structure_ref } if access_structure_ref == ref_b
    ));
    // ...and B consolidates with its own key.
    assert!(run
        .coordinator
        .consolidate_pending_physical_backups(device_id, ref_b, key_b)
        .is_ok());
}

/// Makes a 2-of-3 wallet, then starts restoring it on a fresh coordinator from the first `entered`
/// of its paper backups typed into fresh devices.
fn restore_from_paper(
    entered: usize,
    env: &mut TestEnv,
    rng: &mut ChaCha20Rng,
) -> (
    Run,
    AccessStructureRef,
    frostsnap_core::RestorationId,
    Vec<DeviceId>,
) {
    let mut run = Run::start_after_keygen_and_nonces(3, 2, env, rng, 2, KeyPurpose::Test);
    let access_structure_ref = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    for device_id in run.device_set() {
        let display_backup = run
            .coordinator
            .request_device_display_backup(device_id, access_structure_ref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(display_backup);
    }
    run.run_until_finished(env, rng).unwrap();
    let backups: Vec<_> = env.backups.values().map(|(_, b)| b.clone()).collect();

    run.clear_coordinator();
    let restoration_id = frostsnap_core::RestorationId::new(rng);
    run.coordinator.start_restoring_key(
        "Restored".to_string(),
        None,
        KeyPurpose::Test,
        restoration_id,
    );
    let mut devices = vec![];
    for backup in backups.into_iter().take(entered) {
        let device_id = run.new_device(rng);
        env.backup_to_enter.insert(device_id, backup);
        let enter = run
            .coordinator
            .tell_device_to_load_physical_backup(EnterPhysicalId::new(rng), device_id);
        run.extend(enter);
        run.run_until_finished(env, rng).unwrap();
        let phase = *env.physical_backups_entered.last().unwrap();
        let save = run
            .coordinator
            .tell_device_to_save_physical_backup(phase, restoration_id);
        run.extend(save);
        run.run_until_finished(env, rng).unwrap();
        devices.push(device_id);
    }
    (run, access_structure_ref, restoration_id, devices)
}

#[test]
fn a_paper_device_confirms_a_restore_before_it_is_saved() {
    let mut rng = ChaCha20Rng::from_seed([44u8; 32]);
    let mut env = TestEnv::default();
    let (mut run, access_structure_ref, restoration_id, devices) =
        restore_from_paper(2, &mut env, &mut rng);

    let state = run
        .coordinator
        .get_restoration_state(restoration_id)
        .unwrap();
    assert_eq!(state.devices_to_confirm(), devices);
    let confirm = run
        .coordinator
        .tell_device_to_confirm_recovery(restoration_id, devices[0]);
    run.extend(confirm);
    run.run_until_finished(&mut env, &mut rng).unwrap();

    let share_index = state.access_structure.held_shares[0]
        .held_share
        .share_image
        .index;
    assert!(run
        .device(devices[0])
        .get_encrypted_share(access_structure_ref, share_index)
        .is_some());

    let restored = run
        .coordinator
        .finish_restoring(restoration_id, TEST_ENCRYPTION_KEY, &mut rng)
        .unwrap();
    assert_eq!(restored, access_structure_ref);

    // The save still queues the confirmed device, and it answers that it's already done.
    for &device_id in &devices {
        let consolidate = run
            .coordinator
            .consolidate_pending_physical_backups(device_id, restored, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(consolidate);
    }
    run.run_until_finished(&mut env, &mut rng).unwrap();
    for &device_id in &devices {
        assert!(run
            .coordinator
            .pending_physical_consolidations(device_id)
            .is_empty());
    }
}

#[test]
fn a_device_that_held_its_share_vouches_for_a_restore() {
    let mut rng = ChaCha20Rng::from_seed([45u8; 32]);
    let mut env = TestEnv::default();
    let (mut run, _, restoration_id, devices) = restore_from_paper(1, &mut env, &mut rng);
    let typed_index = run
        .coordinator
        .get_restoration_state(restoration_id)
        .unwrap()
        .access_structure
        .held_shares[0]
        .held_share
        .share_image
        .index;
    let (holder, held_share) = run
        .device_set()
        .into_iter()
        .filter(|device_id| !devices.contains(device_id))
        .find_map(|device_id| {
            let held_share = run.device(device_id).held_shares().next()?;
            (held_share.share_image.index != typed_index).then_some((device_id, held_share))
        })
        .unwrap();
    run.coordinator
        .add_recovery_share_to_restoration(
            restoration_id,
            &RecoverShare {
                held_by: holder,
                held_share,
            },
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();

    let state = run
        .coordinator
        .get_restoration_state(restoration_id)
        .unwrap();
    assert!(state.is_restorable());
    assert!(state.devices_to_confirm().is_empty());
}

#[test]
fn finishing_refuses_a_key_a_held_share_says_is_another_wallet() {
    let mut rng = ChaCha20Rng::from_seed([46u8; 32]);
    let mut env = TestEnv::default();
    let mut run = Run::start_after_keygen_and_nonces(3, 2, &mut env, &mut rng, 2, KeyPurpose::Test);
    let device_id = *run.device_set().iter().next().unwrap();
    let held_share = run.device(device_id).held_shares().next().unwrap();

    run.clear_coordinator();
    let restoration_id = frostsnap_core::RestorationId::new(&mut rng);
    // With a threshold of 1 the device's share alone makes a key, but not the wallet it's in.
    run.coordinator.start_restoring_key(
        "Restored".to_string(),
        Some(1),
        KeyPurpose::Test,
        restoration_id,
    );
    run.coordinator
        .add_recovery_share_to_restoration(
            restoration_id,
            &RecoverShare {
                held_by: device_id,
                held_share,
            },
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();
    assert!(run
        .coordinator
        .get_restoration_state(restoration_id)
        .unwrap()
        .is_restorable());

    assert!(matches!(
        run.coordinator
            .finish_restoring(restoration_id, TEST_ENCRYPTION_KEY, &mut rng),
        Err(RestorationError::HeldForAnotherWallet { device_id: refused }) if refused == device_id
    ));
}
