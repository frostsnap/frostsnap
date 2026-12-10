//! How the coordinator takes in the nonce segments its devices send.

use common::{Run, Send, TestDeviceKeyGen, TEST_ENCRYPTION_KEY};
use env::TestEnv;
use frostsnap_core::device::{DeviceToUserMessage, KeyPurpose};
use frostsnap_core::device_nonces::NonceStreamSlot;
use frostsnap_core::message::{
    signing::{CoordinatorSigning, DeviceSigning},
    CoordinatorToDeviceMessage, DeviceSend, DeviceToCoordinatorMessage,
};
use frostsnap_core::nonce_stream::{CoordNonceStreamState, NonceStreamId, NonceStreamSegment};
use frostsnap_core::{DeviceId, SignSessionId, WireSignTask};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use schnorr_fun::binonce::NonceKeyPair;
use std::collections::BTreeSet;

mod common;
mod env;

/// The nonce batch size `Run::generate` gives its devices.
const NONCE_BATCH_SIZE: usize = 10;
const NONCE_STREAMS: usize = 1;

/// An app restored from an older backup is behind its devices. Its nonce segment still starts
/// at nonces the device has signed with since the backup. When the device tops the stream up,
/// its segment starts at the first nonce it hasn't used, and the coordinator must drop the ones
/// before it. Otherwise it asks the device to sign with a used nonce, which the device refuses.
#[test]
fn a_restored_coordinator_never_asks_a_device_for_a_used_nonce() {
    for signed_since_backup in [
        1,
        NONCE_BATCH_SIZE - 1,
        NONCE_BATCH_SIZE,
        NONCE_BATCH_SIZE + 2,
    ] {
        let (mut run, mut env, mut rng) = after_one_signature();
        let device_id = only_device(&run);
        let backup = (run.coordinator.clone(), run.coordinator_log.clone());
        for i in 0..signed_since_backup {
            sign(
                &mut run,
                &mut env,
                &mut rng,
                &format!("after the backup {i}"),
            );
        }

        // The app restarts from the backup, so nothing it held only in memory survives.
        (run.coordinator, run.coordinator_log) = backup;
        run.coordinator.clear_tmp_data();
        let reconnect = run.coordinator.maybe_request_nonce_replenishment(
            &run.device_set(),
            NONCE_STREAMS,
            &mut rng,
        );
        run.extend(reconnect);
        run.run_until_finished(&mut env, &mut rng).unwrap();

        let session_id = start_sign(&mut run, &mut rng, "after the restore");
        let request =
            run.coordinator
                .request_device_sign(session_id, device_id, TEST_ENCRYPTION_KEY);
        let asked = request.request_sign.device_sign_req.nonces;
        let unused = device_index(&mut run, device_id, &asked);
        assert!(
            asked.index >= unused,
            "{signed_since_backup} signed since the backup: asked for nonce {} but the device \
             has used every nonce before {unused}",
            asked.index
        );
        run.extend(request);
        run.run_until_finished(&mut env, &mut rng).unwrap();
        assert!(env.signatures.contains_key(&session_id), "signing works");
        assert!(sign_requests(&run) > signed_since_backup + 1);
        run.check_mutations();
    }
}

/// How a device's segment joins the coordinator's when it starts further on. The coordinator
/// keeps its own nonces from there on, and adds the device's past its end.
#[test]
fn a_segment_that_starts_further_on_drops_the_nonces_before_it() {
    let nonces: Vec<_> = (0..30u8)
        .map(|i| NonceKeyPair::random(&mut ChaCha20Rng::from_seed([i; 32])).public())
        .collect();
    let stream_id = NonceStreamId([3; 16]);
    let segment = |start: u32, end: u32| NonceStreamSegment {
        stream_id,
        nonces: nonces[start as usize..end as usize]
            .iter()
            .copied()
            .collect(),
        index: start,
    };
    // (ours, the device's, the result)
    let cases = [
        // Inside ours, so our tail stays.
        ((0, 20), (5, 15), (5, 20)),
        // Overlapping our end, so it runs on past it.
        ((0, 20), (15, 25), (15, 25)),
        // Right after ours, or past a gap, so nothing of ours is left.
        ((0, 20), (20, 25), (20, 25)),
        ((0, 20), (22, 25), (22, 25)),
        // Starting at or before ours, as before.
        ((5, 20), (5, 10), (5, 20)),
        ((5, 20), (0, 10), (0, 20)),
    ];
    for (ours, theirs, expected) in cases {
        let mut merged = segment(ours.0, ours.1);
        merged.extend(segment(theirs.0, theirs.1)).unwrap();
        assert_eq!(
            merged,
            segment(expected.0, expected.1),
            "ours {ours:?}, the device's {theirs:?}"
        );
    }
}

/// A device's answer with no nonces in it is wrong, but it's the device's mistake. The
/// coordinator ignores it instead of panicking, and remembers nothing of it.
#[test]
fn an_empty_segment_from_a_device_changes_nothing() {
    let (mut run, mut env, mut rng) = after_one_signature();
    let device_id = only_device(&run);
    let stream = the_stream(&mut run, device_id, &mut rng);
    assert!(stream.index > 0);
    let unknown = NonceStreamId([7; 16]);

    let known = [
        0,
        stream.index,
        stream.index + 3,
        stream.index + stream.remaining,
        u32::MAX,
    ]
    .map(|index| (stream.stream_id, index));
    for (stream_id, index) in known.into_iter().chain([(unknown, 0), (unknown, 7)]) {
        let before = run.coordinator.clone();
        let empty = NonceStreamSegment {
            stream_id,
            nonces: Default::default(),
            index,
        };
        run.coordinator
            .recv_device_message(device_id, nonce_response(empty))
            .unwrap();
        assert_eq!(
            run.coordinator, before,
            "an empty segment on {stream_id} at {index} changed the coordinator"
        );
    }
    sign(&mut run, &mut env, &mut rng, "after the empty segments");
    run.check_mutations();
}

/// A segment that runs past the last index is refused, whether it answers a top-up or comes with
/// a signature share.
#[test]
fn an_overflowing_segment_from_a_device_is_refused() {
    let (mut run, _env, mut rng) = after_one_signature();
    let device_id = only_device(&run);
    let stream = the_stream(&mut run, device_id, &mut rng);
    let overflowing = |stream_id| NonceStreamSegment {
        stream_id,
        nonces: [NonceKeyPair::random(&mut ChaCha20Rng::from_seed([1; 32])).public()].into(),
        index: u32::MAX,
    };

    for stream_id in [stream.stream_id, NonceStreamId([7; 16])] {
        let before = run.coordinator.clone();
        let answer = nonce_response(overflowing(stream_id));
        assert!(run
            .coordinator
            .recv_device_message(device_id, answer)
            .is_err());
        assert_eq!(run.coordinator, before);
    }

    // A good segment in the same answer isn't taken in either.
    let good = NonceStreamSegment {
        stream_id: NonceStreamId([8; 16]),
        nonces: [NonceKeyPair::random(&mut rng).public()].into(),
        index: 0,
    };
    let before = run.coordinator.clone();
    let answer = DeviceToCoordinatorMessage::Signing(DeviceSigning::NonceResponse {
        segments: vec![good, overflowing(stream.stream_id)],
    });
    assert!(run
        .coordinator
        .recv_device_message(device_id, answer)
        .is_err());
    assert_eq!(run.coordinator, before);

    let session_id = start_sign(&mut run, &mut rng, "with a bad replenishment");
    let request = run
        .coordinator
        .request_device_sign(session_id, device_id, TEST_ENCRYPTION_KEY);
    let message = CoordinatorToDeviceMessage::Signing(CoordinatorSigning::RequestSign(Box::new(
        request.request_sign,
    )));
    let mut share = signature_share(&mut run, device_id, message, &mut rng);
    let DeviceToCoordinatorMessage::Signing(DeviceSigning::SignatureShare {
        replenish_nonces, ..
    }) = &mut share
    else {
        unreachable!()
    };
    *replenish_nonces = Some(overflowing(stream.stream_id));
    let before = run.coordinator.clone();
    assert!(run
        .coordinator
        .recv_device_message(device_id, share)
        .is_err());
    assert_eq!(run.coordinator, before);
    run.check_mutations();
}

fn after_one_signature() -> (Run, TestEnv, ChaCha20Rng) {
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
    sign(&mut run, &mut env, &mut rng, "first");
    run.check_mutations();
    (run, env, rng)
}

fn nonce_response(segment: NonceStreamSegment) -> DeviceToCoordinatorMessage {
    DeviceToCoordinatorMessage::Signing(DeviceSigning::NonceResponse {
        segments: vec![segment],
    })
}

/// What the device answers a signing request with, once the user confirms.
fn signature_share(
    run: &mut Run,
    device_id: DeviceId,
    request: CoordinatorToDeviceMessage,
    rng: &mut ChaCha20Rng,
) -> DeviceToCoordinatorMessage {
    let device = run.device(device_id);
    let [DeviceSend::ToUser(prompt)] = &device.recv_coordinator_message(request, rng).unwrap()[..]
    else {
        panic!("the device asks the user");
    };
    let DeviceToUserMessage::SignatureRequest { phase } = *prompt.clone() else {
        panic!("the device asks the user to sign");
    };
    let [DeviceSend::ToCoordinator(share)] =
        &device.sign_ack(*phase, &mut TestDeviceKeyGen).unwrap()[..]
    else {
        panic!("the device answers with its share");
    };
    *share.clone()
}

fn only_device(run: &Run) -> DeviceId {
    let devices = run.device_set();
    assert_eq!(devices.len(), 1);
    *devices.iter().next().unwrap()
}

/// The coordinator's view of the device's only nonce stream.
fn the_stream(run: &mut Run, device_id: DeviceId, rng: &mut ChaCha20Rng) -> CoordNonceStreamState {
    // Asking for no more streams than the device has lists just those.
    let streams = run
        .coordinator
        .maybe_request_nonce_replenishment(&BTreeSet::from([device_id]), 0, rng)
        .replenish_requests
        .remove(&device_id)
        .unwrap();
    assert_eq!(streams.len(), NONCE_STREAMS);
    streams[0]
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

/// The first nonce on the device's stream that it hasn't signed with.
fn device_index(run: &mut Run, device_id: DeviceId, stream: &CoordNonceStreamState) -> u32 {
    run.device(device_id)
        .nonce_slots()
        .get(stream.stream_id)
        .and_then(|slot| slot.read_slot())
        .unwrap()
        .index
}

fn sign_requests(run: &Run) -> usize {
    run.transcript
        .iter()
        .filter(|send| {
            matches!(
                send,
                Send::CoordinatorToDevice {
                    message: CoordinatorToDeviceMessage::Signing(CoordinatorSigning::RequestSign(
                        _
                    )),
                    ..
                }
            )
        })
        .count()
}
