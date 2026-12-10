//! A nonce request may carry an id, and the device's answer echoes it. The coordinator uses it
//! to tell the answer from one to an earlier request.
mod common;

use common::TestDeviceKeyGen;
use frostsnap_core::{
    device::{DeviceToUserMessage, FrostSigner},
    message::{
        signing::{CoordinatorSigning, DeviceSigning, OpenNonceStreams},
        CoordinatorToDeviceMessage, DeviceSend, DeviceToCoordinatorMessage,
    },
    nonce_stream::{CoordNonceStreamState, NonceStreamId},
};
use rand::{rngs::StdRng, SeedableRng};

const REQUEST_ID: u64 = 0x5eed;

/// A stream the device doesn't have yet, so it makes a batch of nonces for it
fn new_stream(id: u8) -> Vec<CoordNonceStreamState> {
    vec![CoordNonceStreamState {
        stream_id: NonceStreamId([id; 16]),
        index: 0,
        remaining: 0,
    }]
}

/// What `device` sends straight away in reply to `request`
fn reply(device: &mut FrostSigner, request: CoordinatorSigning, rng: &mut StdRng) -> DeviceSend {
    let request = CoordinatorToDeviceMessage::Signing(request);
    let mut sends = device.recv_coordinator_message(request, rng).unwrap();
    assert_eq!(sends.len(), 1, "one reply");
    sends.remove(0)
}

/// The answer a reply ends in, once any nonce work in it is done
fn finish(reply: DeviceSend) -> DeviceSigning {
    match reply {
        DeviceSend::ToCoordinator(message) => match *message {
            DeviceToCoordinatorMessage::Signing(answer) => answer,
            other => panic!("not a signing message: {other:?}"),
        },
        DeviceSend::ToUser(message) => match *message {
            DeviceToUserMessage::NonceJobs(mut batch) => {
                batch.run_until_finished(&mut TestDeviceKeyGen);
                batch.into_response()
            }
            other => panic!("no nonce work: {other:?}"),
        },
    }
}

/// What a fresh device answers to `request`
fn answer(request: CoordinatorSigning) -> DeviceSigning {
    let mut rng = StdRng::seed_from_u64(42);
    let mut device = FrostSigner::new_random(&mut rng, 4);
    finish(reply(&mut device, request, &mut rng))
}

/// The request id an answer echoes
fn echoed(answer: &DeviceSigning) -> Option<u64> {
    let (request_id, _) = answer.as_nonce_response().expect("a nonce answer");
    request_id
}

#[test]
fn an_answer_echoes_the_requests_id() {
    let request = CoordinatorSigning::open_nonce_streams(Some(REQUEST_ID), new_stream(1));
    let answer = answer(request);
    let (request_id, segments) = answer.as_nonce_response().expect("a nonce answer");
    assert_eq!(request_id, Some(REQUEST_ID));
    assert_eq!(segments.len(), 1, "it made nonces");
}

/// A device with nothing to make answers at once, and still echoes the id.
#[test]
fn an_answer_at_once_echoes_the_requests_id() {
    let request = CoordinatorSigning::open_nonce_streams(Some(REQUEST_ID), vec![]);
    let answer = answer(request);
    let (request_id, segments) = answer.as_nonce_response().expect("a nonce answer");
    assert_eq!(request_id, Some(REQUEST_ID));
    assert!(segments.is_empty());
}

/// Nonce work for an earlier request can finish after a newer request comes in. Its answer still
/// echoes the earlier id, so the app can tell the two answers apart.
#[test]
fn each_answer_echoes_its_own_requests_id() {
    let mut rng = StdRng::seed_from_u64(42);
    let mut device = FrostSigner::new_random(&mut rng, 4);
    let first = CoordinatorSigning::open_nonce_streams(Some(1), new_stream(1));
    let first = reply(&mut device, first, &mut rng);
    let second = CoordinatorSigning::open_nonce_streams(Some(2), new_stream(2));
    let second = reply(&mut device, second, &mut rng);

    assert_eq!(echoed(&finish(first)), Some(1));
    assert_eq!(echoed(&finish(second)), Some(2));
}

/// A request without an id is answered the old way.
#[test]
fn an_untagged_request_gets_an_untagged_answer() {
    for streams in [new_stream(1), vec![]] {
        let answer = answer(CoordinatorSigning::open_nonce_streams(None, streams));
        assert!(matches!(answer, DeviceSigning::NonceResponse { .. }));
    }
}

/// The tagged messages come after the old ones, so firmware and apps that don't know them still
/// read the old ones the same way.
#[test]
fn the_old_nonce_messages_keep_their_encoding() {
    let request = |signing| {
        let message = CoordinatorToDeviceMessage::Signing(signing);
        bincode::encode_to_vec(message, bincode::config::standard()).unwrap()
    };
    let response = |signing| {
        let message = DeviceToCoordinatorMessage::Signing(signing);
        bincode::encode_to_vec(message, bincode::config::standard()).unwrap()
    };

    let old_request = CoordinatorSigning::OpenNonceStreams(OpenNonceStreams { streams: vec![] });
    assert_eq!(request(old_request), [1, 1, 0]);
    let old_response = DeviceSigning::NonceResponse { segments: vec![] };
    assert_eq!(response(old_response), [1, 0, 0]);

    let tagged_request = CoordinatorSigning::open_nonce_streams(Some(7), vec![]);
    assert_eq!(request(tagged_request), [1, 2, 7, 0]);
    let tagged_response = DeviceSigning::nonce_response(Some(7), vec![]);
    assert_eq!(response(tagged_response), [1, 2, 7, 0]);
}
