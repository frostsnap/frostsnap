use frostsnap_core::coordinator::restoration::{
    ConsolidateError, PendingConsolidation, RestorationMutation,
};
use frostsnap_core::coordinator::{BeginKeygen, Mutation};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::test::{RunSingleCoordinator as Run, TestEnv, TEST_ENCRYPTION_KEY};
use frostsnap_core::{
    AccessStructureId, AccessStructureRef, EnterPhysicalId, KeyId, SymmetricKey, WireSignTask,
};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use schnorr_fun::fun::prelude::*;
use schnorr_fun::Schnorr;
use std::collections::BTreeSet;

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

/// Records what the coordinator tells the user about remote saves, and otherwise acts as
/// [`TestEnv`].
#[derive(Default)]
struct RemoteSaveEnv {
    inner: TestEnv,
    saved: Vec<(
        frostsnap_core::DeviceId,
        frostsnap_core::schnorr_fun::frost::ShareIndex,
    )>,
}

impl frostsnap_core::test::Env for RemoteSaveEnv {
    fn user_react_to_coordinator(
        &mut self,
        run: &mut frostsnap_core::test::Run,
        coordinator_index: usize,
        message: frostsnap_core::coordinator::CoordinatorToUserMessage,
        rng: &mut impl rand_chacha::rand_core::RngCore,
    ) {
        use frostsnap_core::coordinator::restoration::ToUserRestoration;
        use frostsnap_core::coordinator::CoordinatorToUserMessage;
        if let CoordinatorToUserMessage::Restoration(
            ToUserRestoration::RemotePhysicalBackupSaved {
                device_id,
                share_index,
            },
        ) = &message
        {
            self.saved.push((*device_id, *share_index));
        }
        self.inner
            .user_react_to_coordinator(run, coordinator_index, message, rng)
    }

    fn user_react_to_device(
        &mut self,
        run: &mut frostsnap_core::test::Run,
        from: frostsnap_core::DeviceId,
        message: frostsnap_core::device::DeviceToUserMessage,
        rng: &mut impl rand_chacha::rand_core::RngCore,
    ) {
        self.inner.user_react_to_device(run, from, message, rng)
    }
}

/// A remote recovery lobby has the device save the backup it was given before the app posts the
/// share. The saved backup outlives the cancel that wipes what a device holds in memory, so the
/// device can still consolidate the share once the lobby recovers the key.
#[test]
fn a_backup_saved_for_a_remote_lobby_survives_a_cancel() {
    let mut rng = ChaCha20Rng::from_seed([71u8; 32]);
    let mut env = RemoteSaveEnv::default();
    let mut run =
        Run::start_after_keygen_and_nonces(3, 2, &mut env.inner, &mut rng, 2, KeyPurpose::Test);
    let device_id = *run.device_set().iter().next().unwrap();
    let access_structure_ref = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let display_backup = run
        .coordinator
        .request_device_display_backup(device_id, access_structure_ref, TEST_ENCRYPTION_KEY)
        .unwrap();
    run.extend(display_backup);
    run.run_until_finished(&mut env, &mut rng).unwrap();
    let (_, backup) = env.inner.backups[&device_id].clone();

    // A blank device in a remote lobby, which keeps no restoration on this coordinator.
    run.clear_coordinator();
    let blank = run.new_device(&mut rng);
    let unsaved = run.new_device(&mut rng);
    env.inner.backup_to_enter.insert(blank, backup.clone());
    env.inner.backup_to_enter.insert(unsaved, backup);
    let mut enter = |run: &mut Run, env: &mut RemoteSaveEnv, device| {
        let load = run
            .coordinator
            .tell_device_to_load_physical_backup(EnterPhysicalId::new(&mut rng), device);
        run.extend(load);
        run.run_until_finished(env, &mut rng).unwrap();
        *env.inner.physical_backups_entered.last().unwrap()
    };
    let phase = enter(&mut run, &mut env, blank);
    enter(&mut run, &mut env, unsaved);

    // A local save of the same backup that never reached the device, as when the app went away
    // while it was sent. Its wait must not take the remote save's answer.
    let restoration_id = frostsnap_core::RestorationId::new(&mut rng);
    run.coordinator
        .start_restoring_key("abandoned".into(), None, KeyPurpose::Test, restoration_id);
    let _never_sent = run
        .coordinator
        .tell_device_to_save_physical_backup(phase, restoration_id);

    let save = run
        .coordinator
        .tell_device_to_save_physical_backup_for_remote(phase);
    run.extend(save);
    run.run_until_finished(&mut env, &mut ChaCha20Rng::from_seed([72u8; 32]))
        .unwrap();
    assert_eq!(env.saved, [(blank, phase.backup.share_image.index)]);

    // What a Cancel does on the device.
    run.device(blank).clear_tmp_data();
    run.device(unsaved).clear_tmp_data();
    let saved = run.device(blank).saved_backups();
    let saved = saved
        .get(&phase.backup.share_image)
        .expect("the saved backup survives the cancel");
    assert!(saved.key_name.is_none() && saved.purpose.is_none());
    assert!(
        run.device(unsaved).saved_backups().is_empty(),
        "a backup the device never saved is gone"
    );
}
