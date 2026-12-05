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
    )
    .unwrap();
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
        .unwrap()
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
    .unwrap()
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

#[test]
fn remote_signing_functions_reject_malformed_and_short_binonces_without_panicking() {
    use frostsnap_core::coordinator::signing::{FromBinoncesError, ParticipantBinonces};

    let mut rng = ChaCha20Rng::from_seed([99u8; 32]);
    let mut env = RemoteSigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "f12 bounds",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let access_structure_ref = run.participants[0]
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let key_data = run.participants[0].coordinator.iter_keys().next().unwrap();
    let access_structure = key_data
        .get_access_structure(access_structure_ref.access_structure_id)
        .unwrap();
    let signing_key = frostsnap_core::coordinator::KeyContext {
        app_shared_key: access_structure.app_shared_key(),
        purpose: KeyPurpose::Test,
    };

    let sign_task = WireSignTask::Test {
        message: "bounds check".into(),
    };
    let randomness = RemoteSignRandomness::random(&mut rng);
    let id = RemoteSignSessionId::new([0x77; 32]);

    let dev0 = *run.participants[0].devices.keys().next().unwrap();
    let dev1 = *run.participants[1].devices.keys().next().unwrap();
    let offer0 = run.participants[0]
        .coordinator
        .offer_to_sign(id, access_structure_ref, sign_task.clone(), dev0)
        .unwrap()
        .participant_binonces;
    let offer1 = run.participants[1]
        .coordinator
        .offer_to_sign(id, access_structure_ref, sign_task.clone(), dev1)
        .unwrap()
        .participant_binonces;

    // `verify_signature_shares` only answers yes or no, so its checks below prove nothing
    // panics. The `combine_signatures` and `sign_with_nonce_reservation` checks pin the reason.
    let dummy_share = ParticipantSignatureShares {
        share_index: offer0.share_index,
        signature_shares: vec![],
    };

    // 1. Empty binonces slice.
    assert!(
        !frostsnap_core::coordinator::remote_signing::verify_signature_shares(
            &sign_task,
            &signing_key,
            &[],
            &randomness,
            &dummy_share,
        )
    );
    assert!(matches!(
        frostsnap_core::coordinator::remote_signing::combine_signatures(
            sign_task.clone(),
            &signing_key,
            &[],
            &randomness,
            &[],
        ),
        Err(CombineSignatureError::InvalidBinonces(
            FromBinoncesError::EmptyParticipants
        ))
    ));

    // 2. Fewer than threshold participants (1 for threshold 2).
    let below_threshold = vec![offer0.clone()];
    assert!(
        !frostsnap_core::coordinator::remote_signing::verify_signature_shares(
            &sign_task,
            &signing_key,
            &below_threshold,
            &randomness,
            &dummy_share,
        )
    );
    assert!(matches!(
        frostsnap_core::coordinator::remote_signing::combine_signatures(
            sign_task.clone(),
            &signing_key,
            &below_threshold,
            &randomness,
            &[&dummy_share],
        ),
        Err(CombineSignatureError::NotEnoughShares {
            got: 1,
            threshold: 2
        })
    ));

    // 3. Duplicate share index (2 entries collapsing to 1 unique party < threshold).
    let duplicate_party = vec![offer0.clone(), offer0.clone()];
    assert!(
        !frostsnap_core::coordinator::remote_signing::verify_signature_shares(
            &sign_task,
            &signing_key,
            &duplicate_party,
            &randomness,
            &dummy_share,
        )
    );
    assert!(matches!(
        frostsnap_core::coordinator::remote_signing::combine_signatures(
            sign_task.clone(),
            &signing_key,
            &duplicate_party,
            &randomness,
            &[&dummy_share],
        ),
        Err(CombineSignatureError::InvalidBinonces(
            FromBinoncesError::DuplicateShareIndex(index)
        )) if index == offer0.share_index
    ));
    assert!(!run.participants[0]
        .coordinator
        .can_sign_with_nonce_reservation(&duplicate_party, &randomness, id, dev0));
    assert!(matches!(
        run.participants[0].coordinator.sign_with_nonce_reservation(
            id,
            dev0,
            &duplicate_party,
            &randomness,
            TEST_ENCRYPTION_KEY,
        ),
        Err(StartSignError::InvalidBinonces(
            FromBinoncesError::DuplicateShareIndex(index)
        )) if index == offer0.share_index
    ));

    // 4. Short / mismatched binonce vector (participant 1 has 0 binonces while task needs 1).
    let short_peer = vec![
        offer0.clone(),
        ParticipantBinonces {
            share_index: offer1.share_index,
            binonces: vec![],
        },
    ];
    assert!(
        !frostsnap_core::coordinator::remote_signing::verify_signature_shares(
            &sign_task,
            &signing_key,
            &short_peer,
            &randomness,
            &dummy_share,
        )
    );
    let short_count = FromBinoncesError::MismatchedBinonceCount {
        expected: 1,
        got: 0,
    };
    assert!(matches!(
        frostsnap_core::coordinator::remote_signing::combine_signatures(
            sign_task.clone(),
            &signing_key,
            &short_peer,
            &randomness,
            &[&dummy_share],
        ),
        Err(CombineSignatureError::InvalidBinonces(e)) if e == short_count
    ));
    assert!(!run.participants[0]
        .coordinator
        .can_sign_with_nonce_reservation(&short_peer, &randomness, id, dev0));
    assert!(matches!(
        run.participants[0].coordinator.sign_with_nonce_reservation(
            id,
            dev0,
            &short_peer,
            &randomness,
            TEST_ENCRYPTION_KEY,
        ),
        Err(StartSignError::InvalidBinonces(e)) if e == short_count
    ));

    // 5. Extra binonces (2 instead of 1).
    let extra_nonces = vec![
        ParticipantBinonces {
            share_index: offer0.share_index,
            binonces: vec![offer0.binonces[0], offer0.binonces[0]],
        },
        ParticipantBinonces {
            share_index: offer1.share_index,
            binonces: vec![offer1.binonces[0], offer1.binonces[0]],
        },
    ];
    assert!(
        !frostsnap_core::coordinator::remote_signing::verify_signature_shares(
            &sign_task,
            &signing_key,
            &extra_nonces,
            &randomness,
            &dummy_share,
        )
    );
    let extra_count = FromBinoncesError::MismatchedBinonceCount {
        expected: 1,
        got: 2,
    };
    assert!(matches!(
        frostsnap_core::coordinator::remote_signing::combine_signatures(
            sign_task.clone(),
            &signing_key,
            &extra_nonces,
            &randomness,
            &[&dummy_share],
        ),
        Err(CombineSignatureError::InvalidBinonces(e)) if e == extra_count
    ));
    assert!(!run.participants[0]
        .coordinator
        .can_sign_with_nonce_reservation(&extra_nonces, &randomness, id, dev0));
    assert!(matches!(
        run.participants[0].coordinator.sign_with_nonce_reservation(
            id,
            dev0,
            &extra_nonces,
            &randomness,
            TEST_ENCRYPTION_KEY,
        ),
        Err(StartSignError::InvalidBinonces(e)) if e == extra_count
    ));
}

#[test]
fn signing_needs_the_reserved_binonces_under_the_devices_own_share_index() {
    use frostsnap_core::coordinator::signing::ParticipantBinonces;

    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([71u8; 32]);
    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        3,
        2,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );
    let devices: Vec<_> = run.devices.keys().copied().collect();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "own binonces".into(),
    };
    let id = RemoteSignSessionId::new([0x71; 32]);
    let randomness = RemoteSignRandomness([0x72; 32]);
    let offers: Vec<ParticipantBinonces> = devices
        .iter()
        .map(|&d| {
            run.coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), d)
                .unwrap()
                .participant_binonces
        })
        .collect();

    // A confirmed subset that leaves device 0 out.
    let without_dev0 = vec![offers[1].clone(), offers[2].clone()];
    // A confirmed subset that names device 0's share index with someone else's binonces.
    let wrong_binonces = vec![
        ParticipantBinonces {
            share_index: offers[0].share_index,
            binonces: offers[2].binonces.clone(),
        },
        offers[1].clone(),
    ];

    for all_binonces in [&without_dev0, &wrong_binonces] {
        let staged_before = run.coordinator.staged_mutations().len();
        assert!(!run.coordinator.can_sign_with_nonce_reservation(
            all_binonces,
            &randomness,
            id,
            devices[0]
        ));
        assert!(matches!(
            run.coordinator.sign_with_nonce_reservation(
                id,
                devices[0],
                all_binonces,
                &randomness,
                TEST_ENCRYPTION_KEY,
            ),
            Err(StartSignError::ReservationNotInSession)
        ));
        assert_eq!(
            run.coordinator.staged_mutations().len(),
            staged_before,
            "a refused request must not consume the reserved nonces"
        );
    }

    // The honest set that holds device 0's reservation still signs.
    let with_dev0 = vec![offers[0].clone(), offers[1].clone()];
    assert!(run.coordinator.can_sign_with_nonce_reservation(
        &with_dev0,
        &randomness,
        id,
        devices[0]
    ));
    run.coordinator
        .sign_with_nonce_reservation(id, devices[0], &with_dev0, &randomness, TEST_ENCRYPTION_KEY)
        .unwrap();
}

#[test]
fn group_sign_req_from_binonces_validates_inputs() {
    use core::num::NonZeroU32;
    use frostsnap_core::coordinator::signing::{FromBinoncesError, ParticipantBinonces};
    use frostsnap_core::message::GroupSignReq;
    use frostsnap_core::AccessStructureId;
    use schnorr_fun::{binonce::Nonce, frost::ShareIndex, fun::Point};

    let task = WireSignTask::Test {
        message: "validate".into(),
    };
    let as_id = AccessStructureId([0x11; 32]);
    let randomness = RemoteSignRandomness([0x22; 32]);
    let nonce = Nonce([Point::generator(), Point::generator()]);
    let idx1 = ShareIndex::from(NonZeroU32::new(1).unwrap());
    let idx2 = ShareIndex::from(NonZeroU32::new(2).unwrap());

    assert_eq!(
        GroupSignReq::from_binonces(task.clone(), as_id, &[], &randomness).unwrap_err(),
        FromBinoncesError::EmptyParticipants
    );

    let empty_binonces = vec![ParticipantBinonces {
        share_index: idx1,
        binonces: vec![],
    }];
    assert_eq!(
        GroupSignReq::from_binonces(task.clone(), as_id, &empty_binonces, &randomness).unwrap_err(),
        FromBinoncesError::EmptyBinonces
    );

    let mismatched = vec![
        ParticipantBinonces {
            share_index: idx1,
            binonces: vec![nonce, nonce],
        },
        ParticipantBinonces {
            share_index: idx2,
            binonces: vec![nonce],
        },
    ];
    assert_eq!(
        GroupSignReq::from_binonces(task.clone(), as_id, &mismatched, &randomness).unwrap_err(),
        FromBinoncesError::MismatchedBinonceCount {
            expected: 2,
            got: 1
        }
    );

    let duplicate = vec![
        ParticipantBinonces {
            share_index: idx1,
            binonces: vec![nonce],
        },
        ParticipantBinonces {
            share_index: idx1,
            binonces: vec![nonce],
        },
    ];
    assert_eq!(
        GroupSignReq::from_binonces(task, as_id, &duplicate, &randomness).unwrap_err(),
        FromBinoncesError::DuplicateShareIndex(idx1)
    );
}

#[test]
fn sign_with_nonce_reservation_stages_consume_nonces_before_use_session() {
    use frostsnap_core::coordinator::{
        remote_signing::RemoteSigningMutation, signing::SigningMutation, Mutation,
    };

    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([88u8; 32]);
    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        2,
        2,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );

    let devices: Vec<_> = run.devices.keys().copied().collect();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "mutation order".into(),
    };
    let id = RemoteSignSessionId::new([0x44; 32]);
    let all_binonces: Vec<_> = devices
        .iter()
        .map(|&d| {
            run.coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), d)
                .unwrap()
                .participant_binonces
        })
        .collect();
    let before_len = run.coordinator.staged_mutations().len();

    run.coordinator
        .sign_with_nonce_reservation(
            id,
            devices[0],
            &all_binonces,
            &RemoteSignRandomness([0x55; 32]),
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();

    let staged: Vec<_> = run
        .coordinator
        .staged_mutations()
        .iter()
        .skip(before_len)
        .map(|m| m.mutation.clone())
        .collect();
    assert_eq!(staged.len(), 2);
    assert!(
        matches!(
            staged[0],
            Mutation::Signing(SigningMutation::ConsumeNonces { .. })
        ),
        "ConsumeNonces must be staged before UseRemoteSignSession; got {:?}",
        staged[0]
    );
    assert!(
        matches!(
            staged[1],
            Mutation::RemoteSigning(RemoteSigningMutation::UseRemoteSignSession { .. })
        ),
        "UseRemoteSignSession must be staged second; got {:?}",
        staged[1]
    );
}

/// Signs one reservation of a 2-of-3 key with devices 0 and 1, after persisting every mutation
/// up to the offers. Returns the run, the offers and the reservation id.
fn offered_two_of_three(
    seed: u8,
) -> (
    RunSingleCoordinator,
    Vec<frostsnap_core::coordinator::signing::ParticipantBinonces>,
    RemoteSignSessionId,
) {
    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([seed; 32]);
    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        3,
        2,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );
    let devices: Vec<_> = run.devices.keys().copied().collect();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "persistence".into(),
    };
    let id = RemoteSignSessionId::new([seed; 32]);
    let offers = devices
        .iter()
        .map(|&d| {
            run.coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), d)
                .unwrap()
                .participant_binonces
        })
        .collect();
    run.restart_coordinator();
    (run, offers, id)
}

#[test]
fn a_log_cut_after_consume_nonces_never_hands_the_nonces_out_again() {
    use frostsnap_core::coordinator::{signing::SigningMutation, Mutation};

    let (mut run, offers, id) = offered_two_of_three(61);
    let dev0 = *run.devices.keys().next().unwrap();
    let subset_a = vec![offers[0].clone(), offers[1].clone()];
    run.coordinator
        .sign_with_nonce_reservation(
            id,
            dev0,
            &subset_a,
            &RemoteSignRandomness([0x61; 32]),
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();

    // Only ConsumeNonces reaches the log before the app dies.
    let consume = run.coordinator.take_staged_mutations().pop_front().unwrap();
    assert!(matches!(
        consume.mutation,
        Mutation::Signing(SigningMutation::ConsumeNonces { .. })
    ));
    run.coordinator_log.push(consume);
    let mut replayed = run.start_coordinator.clone();
    for logged in &run.coordinator_log {
        replayed.apply_mutation(logged.mutation.clone());
    }
    run.coordinator = replayed;
    assert!(matches!(
        run.coordinator
            .get_remote_sign_session(id, dev0)
            .unwrap()
            .status,
        RemoteSignStatus::Open
    ));

    // A different subset would build a new session over the same nonces.
    let subset_b = vec![offers[0].clone(), offers[2].clone()];
    let randomness_b = RemoteSignRandomness([0x62; 32]);
    assert!(!run
        .coordinator
        .can_sign_with_nonce_reservation(&subset_b, &randomness_b, id, dev0));
    assert!(matches!(
        run.coordinator.sign_with_nonce_reservation(
            id,
            dev0,
            &subset_b,
            &randomness_b,
            TEST_ENCRYPTION_KEY,
        ),
        Err(StartSignError::ReservationNoncesSpent)
    ));
}

/// A reservation left `Open` with spent nonces by a log cut can't sign any round, so it counts as
/// having signed another round.
#[test]
fn a_log_cut_reservation_is_reported_against_every_round() {
    use frostsnap_core::coordinator::{signing::SigningMutation, Mutation};

    let (mut run, offers, id) = offered_two_of_three(65);
    let dev0 = *run.devices.keys().next().unwrap();
    let randomness = RemoteSignRandomness([0x65; 32]);
    let round_a = vec![offers[0].clone(), offers[1].clone()];
    let round_b = vec![offers[0].clone(), offers[2].clone()];
    assert!(!run
        .coordinator
        .signed_another_round(id, &round_a, &randomness));
    run.coordinator
        .sign_with_nonce_reservation(id, dev0, &round_a, &randomness, TEST_ENCRYPTION_KEY)
        .unwrap();

    let consume = run.coordinator.take_staged_mutations().pop_front().unwrap();
    assert!(matches!(
        consume.mutation,
        Mutation::Signing(SigningMutation::ConsumeNonces { .. })
    ));
    run.coordinator_log.push(consume);
    let mut replayed = run.start_coordinator.clone();
    for logged in &run.coordinator_log {
        replayed.apply_mutation(logged.mutation.clone());
    }
    run.coordinator = replayed;

    for round in [&round_a, &round_b] {
        assert!(run.coordinator.signed_another_round(id, round, &randomness));
    }
}

/// A log written before `ConsumeNonces` came first can hold a Use without its
/// `ConsumeNonces`. Replaying it must still spend the nonces, or cancelling the session would
/// offer them again.
#[test]
fn a_legacy_log_with_use_and_no_consume_never_offers_the_nonces_again() {
    use frostsnap_core::coordinator::{remote_signing::RemoteSigningMutation, Mutation};

    let (mut run, offers, id) = offered_two_of_three(63);
    let dev0 = *run.devices.keys().next().unwrap();
    let subset = vec![offers[0].clone(), offers[1].clone()];
    run.coordinator
        .sign_with_nonce_reservation(
            id,
            dev0,
            &subset,
            &RemoteSignRandomness([0x63; 32]),
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();

    // The old app logged only the Use.
    let use_session = run
        .coordinator
        .take_staged_mutations()
        .into_iter()
        .find(|staged| {
            matches!(
                staged.mutation,
                Mutation::RemoteSigning(RemoteSigningMutation::UseRemoteSignSession { .. })
            )
        })
        .unwrap();
    run.coordinator_log.push(use_session);
    let mut replayed = run.start_coordinator.clone();
    for logged in &run.coordinator_log {
        replayed.apply_mutation(logged.mutation.clone());
    }
    run.coordinator = replayed;
    assert!(matches!(
        run.coordinator
            .get_remote_sign_session(id, dev0)
            .unwrap()
            .status,
        RemoteSignStatus::Used { .. }
    ));

    // Cancelling frees the stream, and a new offer must not carry the exposed nonces.
    run.coordinator.cancel_remote_sign_session(id);
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let again = run
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x64; 32]),
            access_structure_ref,
            WireSignTask::Test {
                message: "after a legacy log".into(),
            },
            dev0,
        )
        .unwrap()
        .participant_binonces;
    assert_ne!(again.binonces, offers[0].binonces);
}

#[test]
fn a_retry_after_a_failed_write_stages_the_nonce_use_again() {
    use frostsnap_core::coordinator::{
        remote_signing::RemoteSigningMutation, signing::SigningMutation, Mutation,
    };

    let (mut run, offers, id) = offered_two_of_three(63);
    let dev0 = *run.devices.keys().next().unwrap();
    let subset = vec![offers[0].clone(), offers[1].clone()];
    let randomness = RemoteSignRandomness([0x63; 32]);
    let first = run
        .coordinator
        .sign_with_nonce_reservation(id, dev0, &subset, &randomness, TEST_ENCRYPTION_KEY)
        .unwrap();

    // The write fails, so the app drops the batch and goes back to what its log holds.
    run.coordinator.take_staged_mutations();
    let mut committed = run.start_coordinator.clone();
    for logged in &run.coordinator_log {
        committed.apply_mutation(logged.mutation.clone());
    }
    run.coordinator = committed;
    assert!(matches!(
        run.coordinator
            .get_remote_sign_session(id, dev0)
            .unwrap()
            .status,
        RemoteSignStatus::Open
    ));

    let retry = run
        .coordinator
        .sign_with_nonce_reservation(id, dev0, &subset, &randomness, TEST_ENCRYPTION_KEY)
        .unwrap();
    assert_eq!(retry, first);
    let staged: Vec<_> = run
        .coordinator
        .staged_mutations()
        .iter()
        .map(|m| m.mutation.clone())
        .collect();
    assert!(matches!(
        staged.as_slice(),
        [
            Mutation::Signing(SigningMutation::ConsumeNonces { .. }),
            Mutation::RemoteSigning(RemoteSigningMutation::UseRemoteSignSession { .. }),
        ]
    ));

    run.restart_coordinator();
    assert!(matches!(
        run.coordinator
            .get_remote_sign_session(id, dev0)
            .unwrap()
            .status,
        RemoteSignStatus::Used { .. }
    ));
}

/// Local sessions and remote offers both keep their change index out of the next send.
#[test]
fn remote_offers_reserve_their_change_index_like_local_sessions() {
    use frostsnap_core::bitcoin_transaction::{LocalSpk, TransactionTemplate};
    use frostsnap_core::tweak::{BitcoinAccount, BitcoinBip32Path, NormalIndex};

    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([7u8; 32]);
    let purpose = KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin);
    let mut run =
        RunSingleCoordinator::start_after_keygen_and_nonces(2, 2, &mut env, &mut rng, 2, purpose);
    let devices = run.device_set();
    let device_id = *devices.iter().next().unwrap();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let master_appkey = run
        .coordinator
        .get_frost_key(access_structure_ref.key_id)
        .unwrap()
        .complete_key
        .master_appkey;
    let spending_with_change = |change: u32| {
        let mut template = TransactionTemplate::new();
        template.push_imaginary_owned_input(
            LocalSpk {
                master_appkey,
                bip32_path: BitcoinBip32Path::external(NormalIndex::new(0).unwrap()),
            },
            bitcoin::Amount::from_sat(100_000),
        );
        template.push_owned_output(
            bitcoin::Amount::from_sat(90_000),
            LocalSpk {
                master_appkey,
                bip32_path: BitcoinBip32Path::internal(NormalIndex::new(change).unwrap()),
            },
        );
        WireSignTask::BitcoinTransaction(template)
    };
    let reserved = |run: &RunSingleCoordinator| {
        run.coordinator
            .reserved_change_indices(master_appkey, BitcoinAccount::default())
    };

    run.coordinator
        .start_sign(
            access_structure_ref,
            spending_with_change(5),
            &devices,
            &mut rng,
        )
        .unwrap();
    assert_eq!(reserved(&run), [5].into());

    let remote = RemoteSignSessionId::new([3u8; 32]);
    run.coordinator
        .offer_to_sign(
            remote,
            access_structure_ref,
            spending_with_change(9),
            device_id,
        )
        .unwrap();
    assert_eq!(reserved(&run), [5, 9].into());

    run.coordinator.cancel_remote_sign_session(remote);
    assert_eq!(reserved(&run), [5].into());
}

/// Cancelling one device's reservation frees that device's nonce stream and keeps the other
/// device's offer, so a failed or declined offer for one device can't undo a published one.
#[test]
fn cancelling_one_device_keeps_the_other_devices_offer() {
    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([11u8; 32]);
    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        2,
        2,
        &mut env,
        &mut rng,
        1,
        KeyPurpose::Test,
    );
    let devices: Vec<_> = run.devices.keys().copied().collect();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let task = WireSignTask::Test {
        message: "per device".into(),
    };
    let id = RemoteSignSessionId::new([4u8; 32]);
    for &device_id in &devices {
        run.coordinator
            .offer_to_sign(id, access_structure_ref, task.clone(), device_id)
            .unwrap();
    }

    run.coordinator.cancel_remote_sign_device(id, devices[1]);

    assert!(run
        .coordinator
        .get_remote_sign_session(id, devices[0])
        .is_some());
    assert!(run
        .coordinator
        .get_remote_sign_session(id, devices[1])
        .is_none());
    // With one stream per device, device 1 can only offer again if its stream was freed.
    let other = RemoteSignSessionId::new([5u8; 32]);
    assert!(run
        .coordinator
        .offer_to_sign(other, access_structure_ref, task.clone(), devices[1])
        .is_ok());
    assert!(run
        .coordinator
        .offer_to_sign(other, access_structure_ref, task, devices[0])
        .is_err());
}

/// A proposal nobody has offered on yet still holds its change index and coins, and both are
/// freed once the transaction is broadcast, along with any completed reservation for the same
/// transaction.
#[test]
fn proposals_hold_their_change_and_coins_until_the_transaction_is_out() {
    use frostsnap_core::bitcoin_transaction::{LocalSpk, TransactionTemplate};
    use frostsnap_core::tweak::{BitcoinAccount, BitcoinBip32Path, NormalIndex};

    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([12u8; 32]);
    let purpose = KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin);
    let mut run =
        RunSingleCoordinator::start_after_keygen_and_nonces(2, 2, &mut env, &mut rng, 1, purpose);
    let device_id = *run.devices.keys().next().unwrap();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let master_appkey = run
        .coordinator
        .get_frost_key(access_structure_ref.key_id)
        .unwrap()
        .complete_key
        .master_appkey;
    let mut template = TransactionTemplate::new();
    template.push_imaginary_owned_input(
        LocalSpk {
            master_appkey,
            bip32_path: BitcoinBip32Path::external(NormalIndex::new(0).unwrap()),
        },
        bitcoin::Amount::from_sat(100_000),
    );
    template.push_owned_output(
        bitcoin::Amount::from_sat(90_000),
        LocalSpk {
            master_appkey,
            bip32_path: BitcoinBip32Path::internal(NormalIndex::new(3).unwrap()),
        },
    );
    let txid = template.txid();
    let outpoint = template.inputs()[0].outpoint();
    let task = WireSignTask::BitcoinTransaction(template);
    let reserved = |run: &RunSingleCoordinator| {
        run.coordinator
            .reserved_change_indices(master_appkey, BitcoinAccount::default())
    };

    let proposal = RemoteSignSessionId::new(bitcoin::hashes::Hash::to_byte_array(txid));
    run.coordinator
        .propose_remote_sign(proposal, access_structure_ref, task.clone());
    assert_eq!(reserved(&run), [3].into());
    assert_eq!(
        run.coordinator.reserved_remote_outpoints(),
        [outpoint].into()
    );

    let offered = RemoteSignSessionId::new([6u8; 32]);
    run.coordinator
        .offer_to_sign(offered, access_structure_ref, task, device_id)
        .unwrap();

    run.coordinator.forget_remote_signing_for_tx(txid);
    assert!(reserved(&run).is_empty());
    assert!(run.coordinator.reserved_remote_outpoints().is_empty());
    assert!(run
        .coordinator
        .get_remote_sign_session(offered, device_id)
        .is_none());
}

/// An app killed between building a send and sending its request leaves the send's proposal
/// behind. The app lets go of such drafts as it starts, but keeps a proposal whose request was
/// about to go out, since the request may have reached a relay.
#[test]
fn only_draft_proposals_are_let_go_after_a_restart() {
    use frostsnap_core::bitcoin_transaction::{LocalSpk, TransactionTemplate};
    use frostsnap_core::coordinator::remote_signing::RemoteSigningMutation;
    use frostsnap_core::coordinator::Mutation;
    use frostsnap_core::tweak::{BitcoinBip32Path, NormalIndex};

    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([13u8; 32]);
    let purpose = KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin);
    let mut run =
        RunSingleCoordinator::start_after_keygen_and_nonces(2, 2, &mut env, &mut rng, 1, purpose);
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let master_appkey = run
        .coordinator
        .get_frost_key(access_structure_ref.key_id)
        .unwrap()
        .complete_key
        .master_appkey;
    let send = |input: u32| {
        let mut template = TransactionTemplate::new();
        template.push_imaginary_owned_input(
            LocalSpk {
                master_appkey,
                bip32_path: BitcoinBip32Path::external(NormalIndex::new(input).unwrap()),
            },
            bitcoin::Amount::from_sat(100_000),
        );
        let outpoint = template.inputs()[0].outpoint();
        let id = RemoteSignSessionId::new(bitcoin::hashes::Hash::to_byte_array(template.txid()));
        (id, outpoint, WireSignTask::BitcoinTransaction(template))
    };
    let (draft, draft_coin, draft_task) = send(0);
    let (sent, sent_coin, sent_task) = send(1);
    let (legacy, legacy_coin, legacy_task) = send(2);
    run.coordinator
        .propose_remote_sign(draft, access_structure_ref, draft_task);
    run.coordinator
        .propose_remote_sign(sent, access_structure_ref, sent_task);
    run.coordinator.start_publishing_remote_proposal(sent);
    // The app dies here and starts again. The marks come back with the proposals.
    run.restart_coordinator();
    // A proposal from a build that kept no drafts. Its request may be in the channel.
    run.coordinator
        .propose_remote_sign(legacy, access_structure_ref, legacy_task);
    let staged = run.coordinator.take_staged_mutations();
    run.coordinator_log
        .extend(staged.into_iter().filter(|staged| {
            !matches!(
                staged.mutation,
                Mutation::RemoteSigning(RemoteSigningMutation::DraftRemoteProposal { .. })
            )
        }));
    let mut replayed = run.start_coordinator.clone();
    for logged in &run.coordinator_log {
        replayed.apply_mutation(logged.mutation.clone());
    }
    run.coordinator = replayed;
    assert!(run
        .coordinator
        .reserved_remote_outpoints()
        .contains(&draft_coin));

    run.coordinator.forget_draft_remote_proposals();
    assert_eq!(
        run.coordinator.reserved_remote_outpoints(),
        [sent_coin, legacy_coin].into(),
        "the draft's coin is free again, and the other proposals still hold theirs"
    );
}

/// A round that a device signed, or began to sign, pins the device to that round. The app asks
/// before it starts signing a round, so a request whose round changed can't sign again.
#[test]
fn a_device_that_signed_one_round_is_reported_against_any_other_round() {
    let mut env = TestEnv::default();
    let mut rng = ChaCha20Rng::from_seed([81u8; 32]);
    let mut run = RunSingleCoordinator::start_after_keygen_and_nonces(
        3,
        2,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );
    let devices: Vec<_> = run.devices.keys().copied().collect();
    let access_structure_ref = run
        .coordinator
        .iter_access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let sign_task = WireSignTask::Test {
        message: "two rounds".into(),
    };
    let id = RemoteSignSessionId::new([0x81; 32]);
    let randomness = RemoteSignRandomness([0x82; 32]);
    let offers: Vec<_> = devices
        .iter()
        .map(|&d| {
            run.coordinator
                .offer_to_sign(id, access_structure_ref, sign_task.clone(), d)
                .unwrap()
                .participant_binonces
        })
        .collect();
    let round_a = vec![offers[0].clone(), offers[1].clone()];
    let round_b = vec![offers[0].clone(), offers[2].clone()];

    // Nothing has signed, so either round can still have every share.
    assert!(!run
        .coordinator
        .signed_another_round(id, &round_a, &randomness));
    assert!(!run
        .coordinator
        .signed_another_round(id, &round_b, &randomness));

    let sign_req = run
        .coordinator
        .sign_with_nonce_reservation(id, devices[0], &round_a, &randomness, TEST_ENCRYPTION_KEY)
        .unwrap();
    assert!(!run
        .coordinator
        .signed_another_round(id, &round_a, &randomness));
    assert!(
        run.coordinator
            .signed_another_round(id, &round_b, &randomness),
        "a device asked to sign round A has no nonces left for round B"
    );
    run.restart_coordinator();
    assert!(
        run.coordinator
            .signed_another_round(id, &round_b, &randomness),
        "the reservation remembers the round across a restart before the share comes back"
    );

    run.extend(sign_req);
    run.run_until_finished(&mut env, &mut rng).unwrap();
    assert!(matches!(
        run.coordinator
            .get_remote_sign_session(id, devices[0])
            .unwrap()
            .status,
        RemoteSignStatus::Completed { .. }
    ));
    run.restart_coordinator();

    assert!(!run
        .coordinator
        .signed_another_round(id, &round_a, &randomness));
    assert!(
        run.coordinator
            .signed_another_round(id, &round_b, &randomness),
        "the share cached for round A doesn't sign round B"
    );
    assert!(
        run.coordinator
            .signed_another_round(id, &round_a, &RemoteSignRandomness([0x83; 32])),
        "the same offers under other randomness make another round"
    );
    assert!(
        run.coordinator.signed_another_round(id, &[], &randomness),
        "a round that can't be built is never the round the device signed"
    );
    assert!(!run.coordinator.signed_another_round(
        RemoteSignSessionId::new([0x84; 32]),
        &round_b,
        &randomness
    ));
}
