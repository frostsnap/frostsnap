use frostsnap_core::coordinator::remote_signing::{RemoteSignSessionId, RemoteSignStatus};
use frostsnap_core::coordinator::signing::{
    CombineSignatureError, ParticipantSignatureShares, RemoteSignRandomness,
};
use frostsnap_core::coordinator::{
    CoordinatorToUserMessage, CoordinatorToUserSigningMessage, StartSignError,
};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::test::{Env, Run, RunSingleCoordinator, TestEnv, TEST_ENCRYPTION_KEY};
use frostsnap_core::{SignSessionId, WireSignTask};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;
use schnorr_fun::Schnorr;
use std::collections::BTreeMap;

#[derive(Default)]
struct RemoteSigningEnv {
    shares: BTreeMap<(usize, SignSessionId), Vec<ParticipantSignatureShares>>,
}

impl Env for RemoteSigningEnv {
    fn user_react_to_coordinator(
        &mut self,
        run: &mut Run,
        ci: usize,
        message: CoordinatorToUserMessage,
        rng: &mut impl rand_chacha::rand_core::RngCore,
    ) {
        match message {
            CoordinatorToUserMessage::KeyGen {
                keygen_id,
                inner:
                    frostsnap_core::coordinator::CoordinatorToUserKeyGenMessage::KeyGenAck {
                        all_acks_received: true,
                        ..
                    },
            } => {
                let sends = run.participants[ci]
                    .coordinator
                    .finalize_keygen(keygen_id, TEST_ENCRYPTION_KEY, rng)
                    .unwrap();
                run.extend_from_coordinator(ci, sends);
            }
            CoordinatorToUserMessage::Signing(CoordinatorToUserSigningMessage::GotShare {
                session_id,
                shares,
                ..
            }) => {
                self.shares
                    .entry((ci, session_id))
                    .or_default()
                    .push(shares);
            }
            _ => {}
        }
    }
}

#[test]
fn two_coordinator_remote_signing() {
    let mut rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut env = RemoteSigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "remote sign key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let nonce_reservation_id = RemoteSignSessionId::new([0u8; 32]);

    let access_structure_ref = run.participants[0]
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    let sign_task = WireSignTask::Test {
        message: "remote signing test".into(),
    };

    let device_0 = *run.participants[0].devices.keys().next().unwrap();
    let free_streams = |run: &Run| {
        run.participants[0]
            .coordinator
            .nonces_available(device_0)
            .len()
    };
    let streams_before = free_streams(&run);

    let randomness = RemoteSignRandomness::random(&mut rng);
    let mut all_binonces = vec![];
    for participant in run.participants.iter_mut().take(2) {
        let device_id = *participant.devices.keys().next().unwrap();
        let offer = participant
            .coordinator
            .offer_to_sign(
                nonce_reservation_id,
                access_structure_ref,
                sign_task.clone(),
                device_id,
            )
            .unwrap();
        all_binonces.push(offer.participant_binonces.clone());
    }
    // Local signing must not pick the stream the offer reserved.
    assert_eq!(free_streams(&run), streams_before - 1);

    for i in 0..2 {
        let device_id = *run.participants[i].devices.keys().next().unwrap();
        let sign_req = run.participants[i]
            .coordinator
            .sign_with_nonce_reservation(
                nonce_reservation_id,
                device_id,
                &all_binonces,
                &randomness,
                TEST_ENCRYPTION_KEY,
            )
            .unwrap();
        run.extend_from_coordinator(i, sign_req);
    }

    run.run_until_finished(&mut env, &mut rng).unwrap();
    assert_eq!(
        free_streams(&run),
        streams_before,
        "a completed session frees its stream"
    );

    let group_request = frostsnap_core::message::GroupSignReq::from_binonces(
        sign_task.clone(),
        access_structure_ref.access_structure_id,
        &all_binonces,
        &randomness,
    );
    let session_id = group_request.session_id();
    // The devices signed against a blinded nonce; the shares verifying below shows the
    // coordinators' sessions carry the same blinding.
    assert_ne!(
        group_request.agg_nonces[0],
        schnorr_fun::binonce::Nonce::aggregate(all_binonces.iter().map(|b| b.binonces[0])),
        "the devices' aggregate nonce must be blinded"
    );
    // Coordinators may hold the binonces in any order.
    let reversed: Vec<_> = all_binonces.iter().rev().cloned().collect();
    assert_eq!(
        frostsnap_core::message::GroupSignReq::from_binonces(
            sign_task.clone(),
            access_structure_ref.access_structure_id,
            &reversed,
            &randomness,
        )
        .session_id(),
        session_id
    );

    // Each coordinator emitted GotShare → env collected shares from each
    let shares_0 = &env.shares[&(0, session_id)];
    let shares_1 = &env.shares[&(1, session_id)];
    assert_eq!(shares_0.len(), 1);
    assert_eq!(shares_1.len(), 1);

    let all_shares = vec![shares_0[0].clone(), shares_1[0].clone()];

    let key_data = run.participants[0].coordinator.iter_keys().next().unwrap();
    let access_structure = key_data
        .get_access_structure(access_structure_ref.access_structure_id)
        .unwrap();
    let signing_key = frostsnap_core::coordinator::KeyContext {
        app_shared_key: access_structure.app_shared_key(),
        purpose: KeyPurpose::Test,
    };

    for binonces in [&all_binonces, &reversed] {
        for shares in &all_shares {
            assert!(
                frostsnap_core::coordinator::remote_signing::verify_signature_shares(
                    &sign_task,
                    &signing_key,
                    binonces,
                    &randomness,
                    shares,
                ),
                "each participant's shares should verify independently"
            );
        }
    }

    let all_shares_refs: Vec<_> = all_shares.iter().collect();
    let signatures = frostsnap_core::coordinator::remote_signing::combine_signatures(
        sign_task.clone(),
        &signing_key,
        &all_binonces,
        &randomness,
        &all_shares_refs,
    )
    .unwrap();

    for wrong_signers in [
        vec![&all_shares[0]],
        vec![&all_shares[0], &all_shares[0]],
        vec![&all_shares[0], &all_shares[1], &all_shares[1]],
    ] {
        assert!(matches!(
            frostsnap_core::coordinator::remote_signing::combine_signatures(
                sign_task.clone(),
                &signing_key,
                &all_binonces,
                &randomness,
                &wrong_signers,
            ),
            Err(CombineSignatureError::SharesDontMatchSigners)
        ));
    }

    let schnorr = Schnorr::<sha2::Sha256>::verify_only();
    let checked_task = sign_task
        .check(key_data.complete_key.master_appkey, KeyPurpose::Test)
        .unwrap();
    let decoded: Vec<_> = signatures
        .iter()
        .map(|s| (*s).into_decoded().unwrap())
        .collect();
    assert!(checked_task.verify_final_signatures(&schnorr, &decoded));
}

#[test]
fn one_coordinator_signs_with_two_local_devices() {
    let mut rng = ChaCha20Rng::from_seed([43u8; 32]);
    let mut env = RemoteSigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[2, 1],
        2,
        "two local devices",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let id = RemoteSignSessionId::new([1u8; 32]);
    let access_structure_ref = run.participants[0]
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "two local devices".into(),
    };
    let randomness = RemoteSignRandomness::random(&mut rng);

    let devices: Vec<_> = run.participants[0].devices.keys().copied().collect();
    let all_binonces: Vec<_> = devices
        .iter()
        .map(|device_id| {
            run.participants[0]
                .coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), *device_id)
                .unwrap()
                .participant_binonces
        })
        .collect();
    let sign_reqs: Vec<_> = devices
        .iter()
        .map(|device_id| {
            run.participants[0]
                .coordinator
                .sign_with_nonce_reservation(
                    id,
                    *device_id,
                    &all_binonces,
                    &randomness,
                    TEST_ENCRYPTION_KEY,
                )
                .unwrap()
        })
        .collect();

    // The device that sorts last answers first.
    for sign_req in sign_reqs.into_iter().rev() {
        run.extend_from_coordinator(0, sign_req);
        run.run_until_finished(&mut env, &mut rng).unwrap();
    }

    let session_id = frostsnap_core::message::GroupSignReq::from_binonces(
        sign_task,
        access_structure_ref.access_structure_id,
        &all_binonces,
        &randomness,
    )
    .session_id();
    assert_eq!(env.shares[&(0, session_id)].len(), 2);
}

#[test]
fn signing_after_deleting_the_offered_share_fails_cleanly() {
    let mut rng = ChaCha20Rng::from_seed([44u8; 32]);
    let mut env = RemoteSigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "deleted share",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let id = RemoteSignSessionId::new([2u8; 32]);
    let access_structure_ref = run.participants[0]
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "deleted share".into(),
    };
    let device_ids: Vec<_> = (0..2)
        .map(|i| *run.participants[i].devices.keys().next().unwrap())
        .collect();
    let all_binonces: Vec<_> = (0..2)
        .map(|i| {
            run.participants[i]
                .coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), device_ids[i])
                .unwrap()
                .participant_binonces
        })
        .collect();

    let coordinator = &mut run.participants[0].coordinator;
    coordinator
        .delete_share(access_structure_ref, device_ids[0])
        .unwrap();
    let result = coordinator.sign_with_nonce_reservation(
        id,
        device_ids[0],
        &all_binonces,
        &RemoteSignRandomness::random(&mut rng),
        TEST_ENCRYPTION_KEY,
    );
    assert!(matches!(result, Err(StartSignError::CouldntDecryptRootKey)));
    assert!(matches!(
        coordinator
            .get_remote_sign_session(id, device_ids[0])
            .unwrap()
            .status,
        RemoteSignStatus::Open
    ));
}

#[test]
fn cancel_remote_sign_session_reuses_nonces() {
    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([42u8; 32]);

    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        3,
        2,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );

    let device_id = *run.devices.keys().next().unwrap();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();

    let sign_task = WireSignTask::Test {
        message: "reuse nonces test".into(),
    };
    let id1 = RemoteSignSessionId::new([1u8; 32]);
    let offer1 = run
        .coordinator
        .offer_to_sign(id1, access_structure_ref, sign_task.clone(), device_id)
        .unwrap();
    let binonces_1 = offer1.participant_binonces.binonces.clone();

    // A cancel for a request this coordinator never offered on changes nothing, so the
    // harness checks it isn't logged.
    run.coordinator
        .cancel_remote_sign_session(RemoteSignSessionId::new([9u8; 32]));
    run.coordinator.cancel_remote_sign_session(id1);

    let id2 = RemoteSignSessionId::new([2u8; 32]);
    let offer2 = run
        .coordinator
        .offer_to_sign(id2, access_structure_ref, sign_task, device_id)
        .unwrap();
    let binonces_2 = offer2.participant_binonces.binonces.clone();

    assert_eq!(binonces_1, binonces_2, "cancelled nonces should be reused");
}

#[test]
fn deleting_the_key_keeps_nonces_exposed_to_devices_consumed() {
    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([42u8; 32]);

    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        3,
        2,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );

    let devices: Vec<_> = run.devices.keys().copied().take(2).collect();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "delete key test".into(),
    };
    let id = RemoteSignSessionId::new([3u8; 32]);
    let available = |run: &RunSingleCoordinator, device| {
        run.coordinator
            .nonces_available(device)
            .values()
            .sum::<u32>()
    };
    let before = available(&run, devices[0]);

    let all_binonces: Vec<_> = devices
        .iter()
        .map(|&device| {
            run.coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), device)
                .unwrap()
                .participant_binonces
        })
        .collect();
    for &device in &devices {
        run.coordinator
            .sign_with_nonce_reservation(
                id,
                device,
                &all_binonces,
                &RemoteSignRandomness([0u8; 32]),
                TEST_ENCRYPTION_KEY,
            )
            .unwrap();
    }
    // The requests exist, so the devices may sign with these nonces even if nothing else happens.
    let exposed = all_binonces[0].binonces.len() as u32;

    run.coordinator.delete_key(access_structure_ref.key_id);
    // Replays the pruned log, so this fails if the usage was stored on a row the deletion pruned.
    run.restart_coordinator();
    assert_eq!(available(&run, devices[0]), before - exposed);
}
