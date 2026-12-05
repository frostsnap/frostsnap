//! A device whose nonce slots are rolled back to an older copy, as a restored flash image, backup
//! or VM snapshot would do, must never be asked to sign with a nonce it has already signed with.
//! Each signature share on one binonce is a linear equation in its two secret nonces and the
//! device's secret share, so three of them give the share away.

use common::{Run, Send, TEST_ENCRYPTION_KEY};
use env::TestEnv;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::message::{signing::CoordinatorSigning, CoordinatorToDeviceMessage};
use frostsnap_core::nonce_stream::NonceStreamId;
use frostsnap_core::{DeviceId, SignSessionId, WireSignTask};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use std::collections::{BTreeMap, BTreeSet};

mod common;
mod env;

/// The nonce batch size `Run::generate` gives its devices.
const NONCE_BATCH_SIZE: usize = 10;
const NONCE_STREAMS: usize = 1;

#[test]
fn a_rolled_back_device_is_never_asked_to_reuse_a_nonce() {
    let reused = sign_across_a_rollback(2, false);
    assert_eq!(reused, [], "the device was asked to reuse nonces");
}

#[test]
fn a_rolled_back_device_is_never_asked_to_reuse_a_nonce_when_the_coordinator_is_short() {
    let reused = sign_across_a_rollback(2, true);
    assert_eq!(reused, [], "the device was asked to reuse nonces");
}

#[test]
fn a_device_rolled_back_more_than_a_batch_is_never_asked_to_reuse_a_nonce() {
    let reused = sign_across_a_rollback(NONCE_BATCH_SIZE + 2, true);
    assert_eq!(reused, [], "the device was asked to reuse nonces");
}

/// Signs, snapshots the device's nonce slots, signs `signed_after_snapshot` more times, rolls the
/// slots back to the snapshot, reconnects the device, and signs again. A coordinator that is
/// `short` also lost a sign request, so it has fewer nonces than a batch when the device reconnects.
///
/// Returns every nonce the device was asked to sign with in more than one session.
fn sign_across_a_rollback(
    signed_after_snapshot: usize,
    short: bool,
) -> Vec<(DeviceId, NonceStreamId, u32)> {
    let mut rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut env = TestEnv::default();
    let mut run = Run::start_after_keygen_and_nonces(
        1,
        1,
        &mut env,
        &mut rng,
        NONCE_STREAMS,
        KeyPurpose::Test,
    );
    let device_id = *run.device_set().iter().next().unwrap();

    sign(&mut run, &mut env, &mut rng, "before the snapshot");
    let snapshot = run.device(device_id).nonce_slots().clone();
    for i in 0..signed_after_snapshot {
        sign(
            &mut run,
            &mut env,
            &mut rng,
            &format!("lost to the rollback {i}"),
        );
    }
    if short {
        // The request never reaches the device, so the coordinator can't know if it was used.
        let session_id = start_sign(&mut run, &mut rng, "lost in transit");
        let _lost = run
            .coordinator
            .request_device_sign(session_id, device_id, TEST_ENCRYPTION_KEY);
        run.coordinator.cancel_sign_session(session_id);
    }

    *run.device(device_id).nonce_slots() = snapshot;
    let reconnect = run.coordinator.maybe_request_nonce_replenishment(
        &run.device_set(),
        NONCE_STREAMS,
        &mut rng,
    );
    run.extend(reconnect);
    run.run_until_finished(&mut env, &mut rng).unwrap();

    let after = sign(&mut run, &mut env, &mut rng, "after the rollback");
    assert!(env.signatures.contains_key(&after), "signing still works");

    nonces_asked_in_more_than_one_session(&run)
}

fn start_sign(run: &mut Run, rng: &mut ChaCha20Rng, message: &str) -> SignSessionId {
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let task = WireSignTask::Test {
        message: message.into(),
    };
    run.coordinator
        .start_sign(access_structure_ref, task, &run.device_set(), rng)
        .unwrap()
}

fn sign(run: &mut Run, env: &mut TestEnv, rng: &mut ChaCha20Rng, message: &str) -> SignSessionId {
    let session_id = start_sign(run, rng, message);
    for device_id in run.device_set() {
        let sign_req =
            run.coordinator
                .request_device_sign(session_id, device_id, TEST_ENCRYPTION_KEY);
        run.extend(sign_req);
    }
    run.run_until_finished(env, rng).unwrap();
    session_id
}

fn nonces_asked_in_more_than_one_session(run: &Run) -> Vec<(DeviceId, NonceStreamId, u32)> {
    let mut sessions_by_nonce = BTreeMap::<_, BTreeSet<SignSessionId>>::new();
    for send in &run.transcript {
        let Send::CoordinatorToDevice {
            destinations,
            message: CoordinatorToDeviceMessage::Signing(CoordinatorSigning::RequestSign(request)),
        } = send
        else {
            continue;
        };
        let nonces = request.device_sign_req.nonces;
        let n_nonces = request.group_sign_req.n_signatures() as u32;
        for &device_id in destinations {
            for index in nonces.index..nonces.index + n_nonces {
                sessions_by_nonce
                    .entry((device_id, nonces.stream_id, index))
                    .or_default()
                    .insert(request.group_sign_req.session_id());
            }
        }
    }
    sessions_by_nonce
        .into_iter()
        .filter(|(_, sessions)| sessions.len() > 1)
        .map(|(nonce, _)| nonce)
        .collect()
}
