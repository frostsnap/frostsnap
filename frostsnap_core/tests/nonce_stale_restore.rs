mod common;
mod env;

use crate::common::{Run, TEST_ENCRYPTION_KEY};
use crate::env::TestEnv;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::{DeviceId, WireSignTask};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use std::collections::BTreeSet;

/// Drive one full signing round and leave the signature in `env`.
fn sign(
    run: &mut Run,
    env: &mut TestEnv,
    device_set: &BTreeSet<DeviceId>,
    message: &str,
    rng: &mut ChaCha20Rng,
) {
    let device_id = *device_set.iter().next().unwrap();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let ssid = run
        .coordinator
        .start_sign(
            access_structure_ref,
            WireSignTask::Test {
                message: message.into(),
            },
            device_set,
            rng,
        )
        .unwrap();
    let sign_req = run
        .coordinator
        .request_device_sign(ssid, device_id, TEST_ENCRYPTION_KEY);
    run.extend(sign_req);
    run.run_until_finished(env, rng).unwrap();
}

/// Reconnect the devices to the current coordinator and finish restoring the key they hold.
fn restore_key_from_devices(
    run: &mut Run,
    env: &mut TestEnv,
    device_set: &BTreeSet<DeviceId>,
    rng: &mut ChaCha20Rng,
) {
    for device_id in device_set.iter().cloned() {
        let messages = run.coordinator.request_held_shares(device_id);
        run.extend(messages);
    }
    run.run_until_finished(env, rng).unwrap();
    let restoration_id = run.coordinator.restoring().next().unwrap().restoration_id;
    run.coordinator
        .finish_restoring(restoration_id, TEST_ENCRYPTION_KEY, rng)
        .unwrap();
}

/// After a restore the coordinator's record can sit *behind* the device: the backup it was rebuilt
/// from predates nonces the device has since used, so it still thinks a consumed index is free.
/// The next sign then offers a nonce the device has already used and the device rejects it.
///
/// This drives the real paths — an actual sign ratchets the device's seed forward, and the
/// coordinator is rebuilt from a genuine earlier snapshot of itself — so the device's fresh nonces
/// are the real continuation of the coordinator's stale ones and overlap them, the case a
/// batch-boundary fixture would skip. Reconciling must move the coordinator forward to the index
/// the device reports.
///
/// Fails on master (and with the fast-forward removed): the reconcile merge keeps
/// `min(stale, device)`, so the coordinator keeps offering the used nonce and the device rejects
/// the sign with `IndexUsed`.
#[test]
fn reconcile_heals_a_coordinator_restored_behind_the_device() {
    let mut test_rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut env = TestEnv::default();
    let mut run =
        Run::start_after_keygen_and_nonces(1, 1, &mut env, &mut test_rng, 1, KeyPurpose::Test);
    let device_set = run.device_set();
    let device_id = *device_set.iter().next().unwrap();

    // Take the backup now, with both sides agreed on the stream at index 0. Draining the staged
    // mutations first makes the snapshotted log a faithful replay of the snapshotted coordinator.
    run.check_mutations();
    let backup_coordinator = run.coordinator.clone();
    let backup_log = run.coordinator_log.clone();

    // A real sign ratchets the device's stream forward; the coordinator records the usage too.
    sign(
        &mut run,
        &mut env,
        &device_set,
        "before restore",
        &mut test_rng,
    );
    assert_eq!(env.signatures.len(), 1);

    // Restore from the pre-sign backup: the coordinator is back at index 0 for a stream the device
    // has moved past. The device is not restored — it keeps the nonce state it really advanced to.
    run.coordinator = backup_coordinator;
    run.coordinator_log = backup_log;

    // The restore flow reconciles every stream. Without the fix the coordinator stays behind here.
    run.extend(run.coordinator.maybe_request_nonce_replenishment(
        &BTreeSet::from([device_id]),
        1,
        &mut test_rng,
    ));
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    sign(
        &mut run,
        &mut env,
        &device_set,
        "after restore",
        &mut test_rng,
    );
    assert_eq!(
        env.signatures.len(),
        2,
        "signing should succeed once the coordinator conforms to the device's nonce index"
    );
}

/// Baseline (case a): delete the wallet on the same phone, restart, restore the *same* key from the
/// devices, reconcile, and sign again. #647 records nonce use in a keyless mutation that outlives
/// the deletion, so the rebuilt coordinator is already level with the device — this passes with or
/// without the fast-forward, and documents that the same-phone path is not the broken one.
#[test]
fn same_phone_delete_then_restore_same_wallet_still_signs() {
    let mut test_rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut env = TestEnv::default();
    let mut run =
        Run::start_after_keygen_and_nonces(1, 1, &mut env, &mut test_rng, 1, KeyPurpose::Test);
    let device_set = run.device_set();

    sign(
        &mut run,
        &mut env,
        &device_set,
        "before delete",
        &mut test_rng,
    );
    assert_eq!(env.signatures.len(), 1);

    let key_id = run.coordinator.iter_keys().next().unwrap().key_id;
    run.coordinator.delete_key(key_id);
    run.restart_coordinator();

    let mut env = TestEnv::default();
    restore_key_from_devices(&mut run, &mut env, &device_set, &mut test_rng);

    run.extend(
        run.coordinator
            .maybe_request_nonce_replenishment(&device_set, 1, &mut test_rng),
    );
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    sign(
        &mut run,
        &mut env,
        &device_set,
        "after restore",
        &mut test_rng,
    );
    assert_eq!(env.signatures.len(), 1);
}

/// Baseline (case b): restore a previously *used* wallet onto a fresh coordinator (reinstall / new
/// phone), then replenish and sign. A coordinator with no nonce record opens brand-new random
/// stream ids, so it never points at the device's already-used streams and cannot reuse a nonce —
/// again independent of the fast-forward.
#[test]
fn used_wallet_restored_onto_fresh_coordinator_signs() {
    let mut test_rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut env = TestEnv::default();
    let mut run =
        Run::start_after_keygen_and_nonces(1, 1, &mut env, &mut test_rng, 1, KeyPurpose::Test);
    let device_set = run.device_set();

    sign(
        &mut run,
        &mut env,
        &device_set,
        "on old coordinator",
        &mut test_rng,
    );
    assert_eq!(env.signatures.len(), 1);

    run.clear_coordinator();

    let mut env = TestEnv::default();
    restore_key_from_devices(&mut run, &mut env, &device_set, &mut test_rng);

    run.extend(
        run.coordinator
            .maybe_request_nonce_replenishment(&device_set, 1, &mut test_rng),
    );
    run.run_until_finished(&mut env, &mut test_rng).unwrap();

    sign(
        &mut run,
        &mut env,
        &device_set,
        "on fresh coordinator",
        &mut test_rng,
    );
    assert_eq!(env.signatures.len(), 1);
}
