use common::{TestDeviceKeyGen, TEST_ENCRYPTION_KEY};
use frostsnap_core::bitcoin_transaction::{LocalSpk, TransactionTemplate};
use frostsnap_core::coordinator::{
    healthcheck::{HealthCheckError, HealthCheckOutcome, RequestHealthCheck},
    CoordinatorSend, CoordinatorToUserMessage,
};
use frostsnap_core::device::{healthcheck, DeviceToUserMessage, KeyPurpose};
use frostsnap_core::device_nonces::NonceStreamSlot;
use frostsnap_core::message::{
    health_check::{CoordinatorHealthCheck, DeviceHealthCheck, HealthCheckRequest},
    CoordinatorToDeviceMessage, DeviceSend, DeviceToCoordinatorMessage,
};
use frostsnap_core::{AccessStructureRef, ActionError, DeviceId, MessageResult};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use schnorr_fun::{binonce::Nonce, frost, fun::s, Message};
use std::collections::BTreeMap;

// Only what an honest-party proptest can't reach: misbehaving devices, forged requests, a second
// check on a device and a cancel for a check already answered. The state-machine properties are
// in `proptest.rs`.

mod common;
mod env;
use crate::common::Run;
use crate::env::TestEnv;

struct Setup {
    run: Run,
    rng: ChaCha20Rng,
    access_structure_ref: AccessStructureRef,
}

fn setup(n: usize, t: u16, nonce_streams: usize, seed: u8) -> Setup {
    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([seed; 32]);
    let run = Run::start_after_keygen_and_nonces(
        n,
        t,
        &mut env,
        &mut rng,
        nonce_streams,
        KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin),
    );
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    Setup {
        run,
        rng,
        access_structure_ref,
    }
}

impl Setup {
    fn request(&mut self, device_id: DeviceId) -> RequestHealthCheck {
        self.run
            .coordinator
            .request_health_check(
                device_id,
                self.access_structure_ref,
                TEST_ENCRYPTION_KEY,
                &mut self.rng,
            )
            .unwrap()
    }

    fn deliver_reply(
        &mut self,
        from: DeviceId,
        reply: DeviceHealthCheck,
    ) -> MessageResult<Vec<CoordinatorSend>> {
        self.run
            .coordinator
            .recv_device_message(from, DeviceToCoordinatorMessage::HealthCheck(reply))
    }
}

fn to_device(request: HealthCheckRequest) -> CoordinatorToDeviceMessage {
    CoordinatorToDeviceMessage::HealthCheck(CoordinatorHealthCheck::Request(Box::new(request)))
}

/// Drives the device by hand so tests can hold, replay, alter or drop what it sends back.
fn device_ack(
    run: &mut Run,
    device_id: DeviceId,
    request: HealthCheckRequest,
) -> Result<DeviceHealthCheck, ActionError> {
    let mut rng = ChaCha20Rng::from_seed([0u8; 32]);
    let sends = run
        .device(device_id)
        .recv_coordinator_message(to_device(request), &mut rng)
        .unwrap();
    let [DeviceSend::ToUser(to_user)] = &sends[..] else {
        panic!("expected a prompt");
    };
    let DeviceToUserMessage::HealthCheckRequest { phase, .. } = *to_user.clone() else {
        panic!("expected a health check prompt");
    };
    let sends = run
        .device(device_id)
        .health_check_ack(*phase, &mut TestDeviceKeyGen)?;
    let [DeviceSend::ToCoordinator(reply)] = &sends[..] else {
        panic!("expected a reply");
    };
    match *reply.clone() {
        DeviceToCoordinatorMessage::HealthCheck(reply) => Ok(reply),
        other => panic!("unexpected reply {other:?}"),
    }
}

fn outcome_of(sends: &[CoordinatorSend]) -> HealthCheckOutcome {
    match sends {
        [CoordinatorSend::ToUser(CoordinatorToUserMessage::HealthCheck { outcome, .. })] => {
            *outcome
        }
        other => panic!("expected one health check outcome, got {other:?}"),
    }
}

#[test]
fn a_tampered_share_fails() {
    let mut s = setup(3, 2, 1, 14);
    let device_id = s.run.device_vec()[2];

    let request = s.request(device_id);
    let DeviceHealthCheck::Share {
        session_id,
        signature_share,
        replenish_nonces,
    } = device_ack(&mut s.run, device_id, request.request).unwrap();
    let tampered = DeviceHealthCheck::Share {
        session_id,
        signature_share: s!(signature_share + 1).public(),
        replenish_nonces,
    };
    let sends = s.deliver_reply(device_id, tampered).unwrap();
    assert_eq!(
        outcome_of(&sends),
        HealthCheckOutcome::InvalidSignatureShare
    );
}

#[test]
fn a_replayed_request_gets_the_cached_share() {
    let mut s = setup(3, 2, 1, 20);
    let device_id = s.run.device_vec()[0];

    let request = s.request(device_id);
    let first = device_ack(&mut s.run, device_id, request.request.clone()).unwrap();
    let replay = device_ack(&mut s.run, device_id, request.request).unwrap();
    let share = |reply: &DeviceHealthCheck| match reply {
        DeviceHealthCheck::Share {
            session_id,
            signature_share,
            ..
        } => (*session_id, *signature_share),
    };
    assert_eq!(share(&first), share(&replay));
    assert_eq!(
        outcome_of(&s.deliver_reply(device_id, replay).unwrap()),
        HealthCheckOutcome::Healthy
    );
}

#[test]
fn a_device_has_one_live_check_at_a_time() {
    let mut s = setup(3, 2, 2, 21);
    let [a, b, _] = s.run.device_vec()[..] else {
        unreachable!()
    };

    let live = s.request(a).request;
    let second = s.run.coordinator.request_health_check(
        a,
        s.access_structure_ref,
        TEST_ENCRYPTION_KEY,
        &mut s.rng,
    );
    assert!(matches!(second, Err(HealthCheckError::AlreadyLive)));

    let on_another_device = s.request(b).request;
    for (device_id, request) in [(a, live), (b, on_another_device)] {
        let reply = device_ack(&mut s.run, device_id, request).unwrap();
        assert_eq!(
            outcome_of(&s.deliver_reply(device_id, reply).unwrap()),
            HealthCheckOutcome::Healthy
        );
    }
    s.request(a);
}

#[test]
fn cancelling_an_answered_check_leaves_a_newer_one_live() {
    let mut s = setup(3, 2, 1, 22);
    let device_id = s.run.device_vec()[0];

    let answered = s.request(device_id).request;
    let answered_id = answered.session_id();
    let reply = device_ack(&mut s.run, device_id, answered).unwrap();
    s.deliver_reply(device_id, reply).unwrap();
    let live = s.request(device_id).request;

    s.run
        .coordinator
        .cancel_health_check(device_id, answered_id);

    assert!(s
        .run
        .coordinator
        .locked_nonce_streams()
        .contains(&live.nonces.stream_id));
    let reply = device_ack(&mut s.run, device_id, live).unwrap();
    assert_eq!(
        outcome_of(&s.deliver_reply(device_id, reply).unwrap()),
        HealthCheckOutcome::Healthy
    );
}

#[test]
fn the_share_never_verifies_against_a_substituted_sighash() {
    let mut s = setup(2, 1, 1, 24);
    let device_id = s.run.device_vec()[0];
    let access_structure = s
        .run
        .coordinator
        .get_access_structure(s.access_structure_ref)
        .unwrap();
    let master_appkey = access_structure.master_appkey();
    let tweaked_key = healthcheck::app_tweak().derive_xonly_key(&access_structure.app_shared_key());

    let honest = s.request(device_id).request;

    let device_nonce: Nonce = {
        let slot = s
            .run
            .device(device_id)
            .nonce_slots()
            .get(honest.nonces.stream_id)
            .unwrap()
            .read_slot()
            .unwrap();
        let mut job = slot.nonce_task(Some(honest.nonces.index), 1);
        job.run_until_finished(&mut TestDeviceKeyGen);
        job.into_segment().nonces[0]
    };
    let nonces = BTreeMap::from([(honest.share_index, device_nonce)]);

    let mut spend = TransactionTemplate::new();
    spend.push_imaginary_owned_input(
        LocalSpk {
            master_appkey,
            bip32_path: healthcheck::bip32_path(),
        },
        bitcoin::Amount::from_sat(100_000),
    );
    let spend_sighash = spend.iter_sighash().next().unwrap();
    let health_sighash =
        healthcheck::sighash(master_appkey, s.access_structure_ref.access_structure_id);

    let frost = frost::new_without_nonce_generation::<sha2::Sha256>();
    let spend_session = frost.coordinator_sign_session(
        &tweaked_key,
        nonces.clone(),
        Message::raw(spend_sighash.as_ref()),
    );
    let health_session =
        frost.coordinator_sign_session(&tweaked_key, nonces, Message::raw(&health_sighash));
    assert_eq!(spend_session.agg_binonce(), health_session.agg_binonce());

    let malicious = HealthCheckRequest {
        agg_nonce: spend_session.agg_binonce(),
        ..honest
    };
    let DeviceHealthCheck::Share {
        signature_share, ..
    } = device_ack(&mut s.run, device_id, malicious.clone()).unwrap();
    let verification_share = tweaked_key.verification_share(malicious.share_index);

    assert!(spend_session
        .verify_signature_share(verification_share, signature_share)
        .is_err());
    assert!(health_session
        .verify_signature_share(verification_share, signature_share)
        .is_ok());
}
