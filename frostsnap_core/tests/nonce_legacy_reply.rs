use frostsnap_core::coordinator::{CoordinatorSend, CoordinatorToUserMessage, FrostCoordinator};
use frostsnap_core::message::signing::DeviceSigning;
use frostsnap_core::message::DeviceToCoordinatorMessage;
use frostsnap_core::nonce_stream::{NonceStreamId, NonceStreamSegment};
use frostsnap_core::DeviceId;
use schnorr_fun::{binonce, fun::prelude::*};
use std::collections::VecDeque;

/// Once `proptest.rs` replies through `into_nonce_response` (which emits `NonceResponse2`), nothing
/// else in the tree sends a non-empty legacy `NonceResponse`. This keeps that handler exercised: a
/// reply carrying segments must land in the coordinator's nonce cache and surface `ReplenishedNonces`.
#[test]
fn legacy_nonce_response_extends_the_cache() {
    let mut coordinator = FrostCoordinator::new();
    let device_id = DeviceId([7u8; 33]);
    let stream_id = NonceStreamId([3u8; 16]);
    let segment = NonceStreamSegment {
        stream_id,
        index: 0,
        nonces: VecDeque::from(vec![
            binonce::Nonce([g!(10 * G).normalize(), g!(11 * G).normalize()]),
            binonce::Nonce([g!(12 * G).normalize(), g!(13 * G).normalize()]),
        ]),
    };

    let outgoing = coordinator
        .recv_device_message(
            device_id,
            DeviceToCoordinatorMessage::Signing(DeviceSigning::NonceResponse {
                segments: vec![segment],
            }),
        )
        .unwrap();

    assert!(outgoing.iter().any(|send| matches!(
        send,
        CoordinatorSend::ToUser(CoordinatorToUserMessage::ReplenishedNonces { device_id: d })
            if *d == device_id
    )));
    assert_eq!(
        coordinator.nonces_available(device_id).get(&stream_id),
        Some(&2)
    );
}
