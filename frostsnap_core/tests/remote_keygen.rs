use frostsnap_core::test::{Env, Run, Send};
use frostsnap_core::{
    coordinator::{
        remote_keygen::{RemoteKeygenMessage, RemoteKeygenPayload},
        BeginKeygen, BroadcastPayload, CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
    },
    device::{DeviceToUserMessage, KeyPurpose},
    DeviceId, KeygenId, SessionHash,
};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use rand_core::RngCore;
use schnorr_fun::frost::ShareIndex;
use std::{collections::BTreeMap, num::NonZeroU32};

struct DefaultEnv;
impl Env for DefaultEnv {}

#[test]
fn two_coordinators() {
    let mut rng = ChaCha20Rng::seed_from_u64(42);
    let mut run = Run::generate_remote(&[1, 2], &mut rng);

    let begin = BeginKeygen::new(
        run.all_device_ids(),
        2,
        "two-coord key".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    let devices_in_order = begin.devices_in_order.clone();
    run.start_remote_keygen(begin, &mut rng);
    run.run_until_finished(&mut DefaultEnv, &mut rng).unwrap();

    // Each coordinator records shares for its own devices only, at the index the keygen gave them.
    for participant in &run.participants {
        let access_structure = participant
            .coordinator
            .iter_access_structures()
            .next()
            .unwrap();
        assert_eq!(access_structure.threshold(), 2);
        let expected: BTreeMap<_, _> = participant
            .devices
            .keys()
            .map(|device_id| {
                let position = devices_in_order
                    .iter()
                    .position(|d| d == device_id)
                    .unwrap();
                (
                    *device_id,
                    ShareIndex::from(NonZeroU32::new(position as u32 + 1).unwrap()),
                )
            })
            .collect();
        assert_eq!(access_structure.device_to_share_indicies(), expected);
    }

    let keys: Vec<_> = run
        .participants
        .iter()
        .filter_map(|p| p.coordinator.iter_keys().next())
        .collect();
    assert_eq!(keys.len(), 2, "both coordinators should have the key");
    assert_eq!(
        keys[0].complete_key.master_appkey, keys[1].complete_key.master_appkey,
        "both coordinators produce the same key"
    );
}

#[test]
fn three_coordinators_one_device_each() {
    let mut rng = ChaCha20Rng::seed_from_u64(123);
    let mut run = Run::generate_remote(&[1, 1, 1], &mut rng);

    let begin = BeginKeygen::new(
        run.all_device_ids(),
        2,
        "three-coord key".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);
    run.run_until_finished(&mut DefaultEnv, &mut rng).unwrap();

    let keys: Vec<_> = run
        .participants
        .iter()
        .filter_map(|p| p.coordinator.iter_keys().next())
        .collect();
    assert_eq!(keys.len(), 3);
    assert_eq!(
        keys[0].complete_key.master_appkey,
        keys[1].complete_key.master_appkey
    );
    assert_eq!(
        keys[1].complete_key.master_appkey,
        keys[2].complete_key.master_appkey
    );
}

#[test]
fn malicious_coordinator_replaces_device_input() {
    use frostsnap_core::coordinator::remote_keygen::RemoteKeygenPayload;

    let mut rng = ChaCha20Rng::seed_from_u64(42);
    let mut run = Run::generate_remote(&[1, 2], &mut rng);

    let device_ids = run.all_device_ids();
    let target_device = device_ids[0];

    let begin = BeginKeygen::new(
        device_ids.clone(),
        2,
        "malicious key".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);

    let coordinator_public_keys: Vec<schnorr_fun::fun::Point> =
        run.coordinator_ids().iter().map(|id| id.pubkey()).collect();
    let receiver_keys: Vec<schnorr_fun::fun::Point> =
        device_ids.iter().map(|d| d.pubkey()).collect();
    let receiver_index = device_ids.iter().position(|d| *d == target_device).unwrap() as u32;

    let schnorr = schnorr_fun::new_with_deterministic_nonces::<sha2::Sha256>();
    let (_fake_contributor, fake_input) = schnorr_fun::frost::chilldkg::certpedpop::Contributor::<
        schnorr_fun::frost::chilldkg::ShareReceiver,
    >::gen_keygen_input(
        &schnorr,
        2,
        &coordinator_public_keys,
        &receiver_keys,
        receiver_index,
        &mut rng,
    )
    .expect("test fake input");

    let owner = run.owner_of(target_device);
    let mut tampered = false;
    let result = run.run_until(&mut DefaultEnv, &mut rng, |run| {
        if !tampered {
            for msg in run.message_queue.iter_mut() {
                if let Send::Broadcast {
                    to,
                    from,
                    payload: BroadcastPayload::RemoteKeygen(ref mut payload),
                    ..
                } = msg
                {
                    if *from == target_device
                        && *to != owner
                        && matches!(payload, RemoteKeygenPayload::Input(_))
                    {
                        *payload = RemoteKeygenPayload::Input(fake_input.clone());
                        tampered = true;
                        break;
                    }
                }
            }
        }
        false
    });

    assert!(tampered, "should have found and tampered a message");
    assert!(
        result.is_err(),
        "protocol must detect the tampered device input"
    );
}

#[test]
fn dropped_input_halts_keygen() {
    use frostsnap_core::coordinator::remote_keygen::RemoteKeygenPayload;

    let mut rng = ChaCha20Rng::seed_from_u64(42);
    let mut run = Run::generate_remote(&[1, 2], &mut rng);
    let device_ids = run.all_device_ids();
    let dropped_device = device_ids[1];

    let begin = BeginKeygen::new(
        device_ids,
        2,
        "drop input".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);

    run.run_until(&mut DefaultEnv, &mut rng, |run| {
        run.message_queue.retain(|msg| {
            !matches!(
                msg,
                Send::Broadcast {
                    from,
                    payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Input(_)),
                    ..
                } if *from == dropped_device
            )
        });
        false
    })
    .unwrap();

    let n_keys: usize = run
        .participants
        .iter()
        .map(|p| p.coordinator.iter_keys().count())
        .sum();
    assert_eq!(n_keys, 0, "keygen should not complete with dropped input");
}

#[test]
fn dropped_certification_halts_keygen() {
    use frostsnap_core::coordinator::remote_keygen::RemoteKeygenPayload;

    let mut rng = ChaCha20Rng::seed_from_u64(42);
    let mut run = Run::generate_remote(&[1, 2], &mut rng);
    let device_ids = run.all_device_ids();
    let dropped_device = device_ids[2];

    let begin = BeginKeygen::new(
        device_ids,
        2,
        "drop cert".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);

    run.run_until(&mut DefaultEnv, &mut rng, |run| {
        run.message_queue.retain(|msg| {
            !matches!(
                msg,
                Send::Broadcast {
                    from,
                    payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Certification(_)),
                    ..
                } if *from == dropped_device
            )
        });
        false
    })
    .unwrap();

    let n_keys: usize = run
        .participants
        .iter()
        .map(|p| p.coordinator.iter_keys().count())
        .sum();
    assert_eq!(
        n_keys, 0,
        "keygen should not complete with dropped certification"
    );
}

/// `Env` that delegates to `DefaultEnv` for everything except CheckKeyGen
/// for `skip_ack` devices, which it ignores (modelling "user never confirms
/// the security check on this device").
struct PartialAckEnv {
    skip_ack: std::collections::BTreeSet<DeviceId>,
}

impl Env for PartialAckEnv {
    fn user_react_to_device(
        &mut self,
        run: &mut Run,
        from: DeviceId,
        message: DeviceToUserMessage,
        rng: &mut impl RngCore,
    ) {
        if matches!(&message, DeviceToUserMessage::CheckKeyGen { .. })
            && self.skip_ack.contains(&from)
        {
            return;
        }
        <DefaultEnv as Env>::user_react_to_device(&mut DefaultEnv, run, from, message, rng);
    }
}

/// Captures the session hash and keygen id seen on coord 0 so a test can
/// forge ack messages without exposing internal state.
#[derive(Default)]
struct CapturingEnv {
    session_hash: Option<SessionHash>,
    keygen_id: Option<KeygenId>,
}

impl Env for CapturingEnv {
    fn user_react_to_coordinator(
        &mut self,
        run: &mut Run,
        coordinator_index: usize,
        message: CoordinatorToUserMessage,
        rng: &mut impl RngCore,
    ) {
        if let CoordinatorToUserMessage::KeyGen {
            keygen_id,
            inner: CoordinatorToUserKeyGenMessage::CheckKeyGen { session_hash },
        } = &message
        {
            self.session_hash = Some(*session_hash);
            self.keygen_id = Some(*keygen_id);
        }
        <DefaultEnv as Env>::user_react_to_coordinator(
            &mut DefaultEnv,
            run,
            coordinator_index,
            message,
            rng,
        );
    }

    fn user_react_to_device(
        &mut self,
        _run: &mut Run,
        _from: DeviceId,
        _message: DeviceToUserMessage,
        _rng: &mut impl RngCore,
    ) {
        // Suppress device acks so coordinators stop in WaitingForAcks.
    }
}

#[test]
fn asymmetric_device_ack_blocks_finalization() {
    let mut rng = ChaCha20Rng::seed_from_u64(7);
    let mut run = Run::generate_remote(&[1, 1], &mut rng);
    let device_ids = run.all_device_ids();
    let device_b = device_ids[1];

    let begin = BeginKeygen::new(
        device_ids,
        2,
        "asymmetric ack".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);

    let mut env = PartialAckEnv {
        skip_ack: [device_b].into_iter().collect(),
    };
    run.run_until_finished(&mut env, &mut rng).unwrap();

    let n_keys: usize = run
        .participants
        .iter()
        .map(|p| p.coordinator.iter_keys().count())
        .sum();
    assert_eq!(
        n_keys, 0,
        "no coordinator should finalize while one device hasn't acked"
    );
}

#[test]
fn ack_from_unknown_device_is_rejected() {
    use schnorr_fun::fun::{prelude::*, KeyPair};

    let mut rng = ChaCha20Rng::seed_from_u64(11);
    let mut run = Run::generate_remote(&[1, 1], &mut rng);

    let begin = BeginKeygen::new(
        run.all_device_ids(),
        2,
        "reject unknown ack".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);

    let mut env = CapturingEnv::default();
    run.run_until_finished(&mut env, &mut rng).unwrap();

    let session_hash = env
        .session_hash
        .expect("WaitingForAcks reached so CheckKeyGen ToUser was emitted");
    let keygen_id = env.keygen_id.unwrap();

    let stranger_keypair = KeyPair::new(Scalar::random(&mut rng));
    let stranger = DeviceId(stranger_keypair.public_key().to_bytes());

    let result = run.inject_keygen_message(
        0,
        keygen_id,
        RemoteKeygenMessage {
            from: stranger,
            payload: RemoteKeygenPayload::Ack(session_hash),
        },
    );
    assert!(
        result.is_err(),
        "ack from a non-keygen device must be rejected"
    );
}

#[test]
fn duplicate_device_ack_dedupes() {
    let mut rng = ChaCha20Rng::seed_from_u64(13);
    let mut run = Run::generate_remote(&[1, 1], &mut rng);
    let device_ids = run.all_device_ids();
    let device_a = device_ids[0];

    let begin = BeginKeygen::new(
        device_ids,
        2,
        "dedupe ack".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    run.start_remote_keygen(begin, &mut rng);

    let mut env = CapturingEnv::default();
    run.run_until_finished(&mut env, &mut rng).unwrap();
    let session_hash = env.session_hash.unwrap();
    let keygen_id = env.keygen_id.unwrap();

    let baseline_queue_len = run.message_queue.len();
    run.inject_keygen_message(
        0,
        keygen_id,
        RemoteKeygenMessage {
            from: device_a,
            payload: RemoteKeygenPayload::Ack(session_hash),
        },
    )
    .expect("first ack from device A is accepted");
    let after_first = run.message_queue.len();
    assert!(
        after_first > baseline_queue_len,
        "first ack should produce at least the ToUser KeyGenAck"
    );

    run.inject_keygen_message(
        0,
        keygen_id,
        RemoteKeygenMessage {
            from: device_a,
            payload: RemoteKeygenPayload::Ack(session_hash),
        },
    )
    .expect("duplicate ack returns Ok(vec![])");
    assert_eq!(
        run.message_queue.len(),
        after_first,
        "duplicate ack must not enqueue another ToUser message"
    );
}

/// Ids a peer could send that aren't points: a bad prefix, and a good prefix whose x isn't on the
/// curve, since 5³ + 7 has no square root mod p.
fn invalid_ids() -> [DeviceId; 2] {
    let mut off_curve = [0u8; 33];
    off_curve[0] = 0x02;
    off_curve[32] = 5;
    let ids = [DeviceId([0u8; 33]), DeviceId(off_curve)];
    assert!(ids.iter().all(|id| id.try_pubkey().is_none()));
    ids
}

#[test]
fn begin_remote_keygen_rejects_invalid_device_id() {
    use frostsnap_core::coordinator::FrostCoordinator;
    use frostsnap_core::ActionError;
    use schnorr_fun::fun::{KeyPair, Scalar};
    use std::collections::BTreeSet;

    let mut rng = ChaCha20Rng::seed_from_u64(101);
    let my_keypair = KeyPair::new(Scalar::random(&mut rng));
    let my_coord_id = DeviceId::new(my_keypair.public_key());
    let valid_dev = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());

    for invalid_dev in invalid_ids() {
        let begin = BeginKeygen::new(
            vec![valid_dev, invalid_dev],
            2,
            "bad dev".into(),
            KeyPurpose::Test,
            &mut rng,
        );
        let mut coord = FrostCoordinator::new();
        let res = coord.begin_remote_keygen(
            begin,
            &[my_coord_id],
            &BTreeSet::from([valid_dev]),
            my_keypair,
            &mut rng,
        );
        assert!(matches!(res, Err(ActionError::StateInconsistent(_))));
    }
}

#[test]
fn begin_remote_keygen_rejects_invalid_coordinator_id() {
    use frostsnap_core::coordinator::FrostCoordinator;
    use frostsnap_core::ActionError;
    use schnorr_fun::fun::{KeyPair, Scalar};
    use std::collections::BTreeSet;

    let mut rng = ChaCha20Rng::seed_from_u64(102);
    let my_keypair = KeyPair::new(Scalar::random(&mut rng));
    let my_coord_id = DeviceId::new(my_keypair.public_key());
    let dev = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());

    for invalid_coord in [DeviceId([0x04; 33]), invalid_ids()[1]] {
        let begin = BeginKeygen::new(vec![dev], 1, "bad coord".into(), KeyPurpose::Test, &mut rng);
        let mut coord = FrostCoordinator::new();
        let res = coord.begin_remote_keygen(
            begin,
            &[my_coord_id, invalid_coord],
            &BTreeSet::from([dev]),
            my_keypair,
            &mut rng,
        );
        assert!(matches!(res, Err(ActionError::StateInconsistent(_))));
    }
}

#[test]
fn begin_remote_keygen_rejects_duplicate_and_colliding_ids() {
    use frostsnap_core::coordinator::FrostCoordinator;
    use frostsnap_core::ActionError;
    use schnorr_fun::fun::{KeyPair, Scalar};
    use std::collections::BTreeSet;

    let mut rng = ChaCha20Rng::seed_from_u64(103);
    let my_keypair = KeyPair::new(Scalar::random(&mut rng));
    let my_coord_id = DeviceId::new(my_keypair.public_key());
    let peer_coord_id = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());
    let dev = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());

    // Duplicate device id.
    let mut coord = FrostCoordinator::new();
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(
            vec![dev, dev],
            2,
            "dup dev".into(),
            KeyPurpose::Test,
            &mut rng,
        ),
        &[my_coord_id],
        &BTreeSet::from([dev]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));

    // Duplicate coordinator id.
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(vec![dev], 1, "dup coord".into(), KeyPurpose::Test, &mut rng),
        &[my_coord_id, my_coord_id],
        &BTreeSet::from([dev]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));

    // Device id colliding with a coordinator id.
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(
            vec![dev, peer_coord_id],
            2,
            "collision".into(),
            KeyPurpose::Test,
            &mut rng,
        ),
        &[my_coord_id, peer_coord_id],
        &BTreeSet::from([dev]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));
}

#[test]
fn begin_remote_keygen_rejects_missing_self_and_invalid_threshold() {
    use frostsnap_core::coordinator::FrostCoordinator;
    use frostsnap_core::ActionError;
    use schnorr_fun::fun::{KeyPair, Scalar};
    use std::collections::BTreeSet;

    let mut rng = ChaCha20Rng::seed_from_u64(104);
    let my_keypair = KeyPair::new(Scalar::random(&mut rng));
    let my_coord_id = DeviceId::new(my_keypair.public_key());
    let other_coord_id = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());
    let dev = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());
    let mut coord = FrostCoordinator::new();

    // my_keypair not in coordinator_ids.
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(
            vec![dev],
            1,
            "missing self".into(),
            KeyPurpose::Test,
            &mut rng,
        ),
        &[other_coord_id],
        &BTreeSet::from([dev]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));

    // threshold == 0.
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(
            vec![dev],
            0,
            "zero thresh".into(),
            KeyPurpose::Test,
            &mut rng,
        ),
        &[my_coord_id],
        &BTreeSet::from([dev]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));

    // threshold > devices.len().
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(
            vec![dev],
            2,
            "high thresh".into(),
            KeyPurpose::Test,
            &mut rng,
        ),
        &[my_coord_id],
        &BTreeSet::from([dev]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));

    // A local device that isn't one of the keygen's devices.
    let stranger = DeviceId::new(KeyPair::new(Scalar::random(&mut rng)).public_key());
    let res = coord.begin_remote_keygen(
        BeginKeygen::new(vec![dev], 1, "stranger".into(), KeyPurpose::Test, &mut rng),
        &[my_coord_id],
        &BTreeSet::from([dev, stranger]),
        my_keypair,
        &mut rng,
    );
    assert!(matches!(res, Err(ActionError::StateInconsistent(_))));
}

#[test]
fn certification_from_invalid_device_id_returns_error() {
    let mut rng = ChaCha20Rng::seed_from_u64(105);
    let mut run = Run::generate_remote(&[1, 1], &mut rng);
    let begin = BeginKeygen::new(
        run.all_device_ids(),
        2,
        "bad cert sender".into(),
        KeyPurpose::Test,
        &mut rng,
    );
    let keygen_id = begin.keygen_id;
    run.start_remote_keygen(begin, &mut rng);

    // Run until coordinator 0 broadcasts its own Certification (proving coord 0 has
    // transitioned into WaitingForCertificates), then replay that proof from an invalid DeviceId.
    let coord0_id = run.coordinator_ids()[0];
    let mut stolen_proof = None;
    run.run_until(&mut DefaultEnv, &mut rng, |run| {
        for msg in &run.message_queue {
            if let Send::Broadcast {
                from,
                payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Certification(proof)),
                ..
            } = msg
            {
                if *from == coord0_id {
                    stolen_proof = Some(proof.clone());
                    return true;
                }
            }
        }
        false
    })
    .unwrap();
    let proof = stolen_proof.expect("should reach WaitingForCertificates");

    for invalid_id in invalid_ids() {
        let res = run.inject_keygen_message(
            0,
            keygen_id,
            RemoteKeygenMessage {
                from: invalid_id,
                payload: RemoteKeygenPayload::Certification(proof.clone()),
            },
        );
        // The id check itself must refuse the sender. A fallback key would fail the proof too.
        let err = res.expect_err("certification with invalid DeviceId must return Err");
        assert!(
            err.to_string().contains("invalid sender device id"),
            "refused for another reason: {err}"
        );
    }
}

#[test]
fn buffered_acks_behind_phase_completing_certifications_are_preserved() {
    use frostsnap_core::test::TEST_ENCRYPTION_KEY;

    // Run 1: deterministic reference execution that records every RemoteKeygen broadcast.
    let mut rng1 = ChaCha20Rng::seed_from_u64(200);
    let mut run1 = Run::generate_remote(&[1, 1], &mut rng1);
    let begin1 = BeginKeygen::new(
        run1.all_device_ids(),
        2,
        "buffer tail".into(),
        KeyPurpose::Test,
        &mut rng1,
    );
    let keygen_id = begin1.keygen_id;
    run1.start_remote_keygen(begin1, &mut rng1);

    let mut all_broadcasts: Vec<RemoteKeygenMessage> = Vec::new();
    run1.run_until(&mut DefaultEnv, &mut rng1, |run| {
        for msg in &run.message_queue {
            if let Send::Broadcast {
                from,
                payload: BroadcastPayload::RemoteKeygen(payload),
                ..
            } = msg
            {
                let rk = RemoteKeygenMessage {
                    from: *from,
                    payload: payload.clone(),
                };
                if !all_broadcasts.contains(&rk) {
                    all_broadcasts.push(rk);
                }
            }
        }
        false
    })
    .unwrap();

    let mut inputs_for_0 = Vec::new();
    let mut certs_for_0 = Vec::new();
    let mut acks_for_0 = Vec::new();
    let coord0_id = run1.coordinator_ids()[0];
    for msg in all_broadcasts {
        if msg.from == coord0_id {
            continue; // coord 0 already added its own input & cert
        }
        match msg.payload {
            RemoteKeygenPayload::Input(_) => inputs_for_0.push(msg),
            RemoteKeygenPayload::Certification(_) => certs_for_0.push(msg),
            RemoteKeygenPayload::Ack(_) => acks_for_0.push(msg),
        }
    }
    assert!(!inputs_for_0.is_empty());
    assert!(!certs_for_0.is_empty());
    assert_eq!(acks_for_0.len(), 2);

    // Run 2: same deterministic seed. Start keygen on coord 0 directly; leave it in
    // WaitingForInputs while buffering ALL Certifications followed by ALL Acks, then
    // inject the Inputs. The last Certification flips WaitingForCertificates -> WaitingForAcks;
    // the buffered Acks behind it must not be dropped.
    let mut rng2 = ChaCha20Rng::seed_from_u64(200);
    let mut run2 = Run::generate_remote(&[1, 1], &mut rng2);
    let begin2 = BeginKeygen::new(
        run2.all_device_ids(),
        2,
        "buffer tail".into(),
        KeyPurpose::Test,
        &mut rng2,
    );
    let coord_ids = run2.coordinator_ids();
    let local_devs = run2.participants[0].devices.keys().copied().collect();
    let kp0 = run2.participants[0].keypair;
    run2.participants[0]
        .coordinator
        .begin_remote_keygen(begin2, &coord_ids, &local_devs, kp0, &mut rng2)
        .unwrap();

    for cert in certs_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, cert)
            .unwrap();
    }
    for ack in acks_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, ack)
            .unwrap();
    }
    for input in inputs_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, input)
            .unwrap();
    }

    run2.participants[0]
        .coordinator
        .finalize_remote_keygen(keygen_id, TEST_ENCRYPTION_KEY, &mut rng2)
        .expect("buffered Acks behind phase-completing Certifications must reach NeedsFinalize");
}

#[test]
fn early_invalid_buffered_messages_do_not_deadlock_phase_transition() {
    use frostsnap_core::coordinator::{
        CoordinatorSend, CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
    };
    use frostsnap_core::message::keygen::Keygen;
    use frostsnap_core::message::CoordinatorToDeviceMessage;
    use frostsnap_core::test::TEST_ENCRYPTION_KEY;
    use frostsnap_core::SessionHash;

    // Run 1: capture valid broadcasts from a deterministic keygen.
    let mut rng1 = ChaCha20Rng::seed_from_u64(201);
    let mut run1 = Run::generate_remote(&[1, 1], &mut rng1);
    let begin1 = BeginKeygen::new(
        run1.all_device_ids(),
        2,
        "invalid buffered".into(),
        KeyPurpose::Test,
        &mut rng1,
    );
    let keygen_id = begin1.keygen_id;
    run1.start_remote_keygen(begin1, &mut rng1);

    let mut all_broadcasts: Vec<RemoteKeygenMessage> = Vec::new();
    run1.run_until(&mut DefaultEnv, &mut rng1, |run| {
        for msg in &run.message_queue {
            if let Send::Broadcast {
                from,
                payload: BroadcastPayload::RemoteKeygen(payload),
                ..
            } = msg
            {
                let rk = RemoteKeygenMessage {
                    from: *from,
                    payload: payload.clone(),
                };
                if !all_broadcasts.contains(&rk) {
                    all_broadcasts.push(rk);
                }
            }
        }
        false
    })
    .unwrap();

    let coord0_id = run1.coordinator_ids()[0];
    let coord1_id = run1.coordinator_ids()[1];
    let device0_id = run1.all_device_ids()[0];
    let mut inputs_for_0 = Vec::new();
    let mut certs_for_0 = Vec::new();
    let mut acks_for_0 = Vec::new();
    let mut coord0_proof = None;
    for msg in all_broadcasts {
        if msg.from == coord0_id {
            if let RemoteKeygenPayload::Certification(proof) = msg.payload {
                coord0_proof = Some(proof);
            }
            continue;
        }
        match msg.payload {
            RemoteKeygenPayload::Input(_) => inputs_for_0.push(msg),
            RemoteKeygenPayload::Certification(_) => certs_for_0.push(msg),
            RemoteKeygenPayload::Ack(_) => acks_for_0.push(msg),
        }
    }
    let mismatched_proof = coord0_proof.expect("coord 0 should broadcast a certification");

    // Run 2: inject an early invalid Certification (wrong VRF proof for coord 1) and an early
    // invalid Ack (wrong session hash for device 0) BEFORE the valid buffered messages, while
    // coord 0 is still in WaitingForInputs.
    let mut rng2 = ChaCha20Rng::seed_from_u64(201);
    let mut run2 = Run::generate_remote(&[1, 1], &mut rng2);
    let begin2 = BeginKeygen::new(
        run2.all_device_ids(),
        2,
        "invalid buffered".into(),
        KeyPurpose::Test,
        &mut rng2,
    );
    let coord_ids = run2.coordinator_ids();
    let local_devs = run2.participants[0].devices.keys().copied().collect();
    let kp0 = run2.participants[0].keypair;
    run2.participants[0]
        .coordinator
        .begin_remote_keygen(begin2, &coord_ids, &local_devs, kp0, &mut rng2)
        .unwrap();

    // Spam 300 early messages from an unknown sender to ensure unknown senders cannot
    // fill the future-phase buffer and crowd out legitimate buffered messages.
    let stranger = DeviceId([0x42; 33]);
    for _ in 0..300 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(
                keygen_id,
                RemoteKeygenMessage {
                    from: stranger,
                    payload: RemoteKeygenPayload::Certification(mismatched_proof.clone()),
                },
            )
            .unwrap();
        run2.participants[0]
            .coordinator
            .apply_keygen_message(
                keygen_id,
                RemoteKeygenMessage {
                    from: stranger,
                    payload: RemoteKeygenPayload::Ack(SessionHash([0xAA; 32])),
                },
            )
            .unwrap();
    }

    // Early invalid Certification attributed to coord 1 (proof was generated by coord 0).
    run2.participants[0]
        .coordinator
        .apply_keygen_message(
            keygen_id,
            RemoteKeygenMessage {
                from: coord1_id,
                payload: RemoteKeygenPayload::Certification(mismatched_proof),
            },
        )
        .unwrap();

    // Early invalid Ack with wrong session hash from a known device.
    run2.participants[0]
        .coordinator
        .apply_keygen_message(
            keygen_id,
            RemoteKeygenMessage {
                from: device0_id,
                payload: RemoteKeygenPayload::Ack(SessionHash([0xFF; 32])),
            },
        )
        .unwrap();

    // Valid buffered Certifications and Acks behind the invalid ones.
    for cert in certs_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, cert)
            .unwrap();
    }
    for ack in acks_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, ack)
            .unwrap();
    }

    // Now feed the Inputs that trigger WaitingForInputs -> WaitingForCertificates -> WaitingForAcks -> NeedsFinalize.
    let mut all_sends = Vec::new();
    for input in inputs_for_0 {
        let sends = run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, input)
            .expect("invalid buffered messages must not fail or discard phase-transition sends");
        all_sends.extend(sends);
    }

    let saw_certify_please = all_sends.iter().any(|s| {
        matches!(
            s,
            CoordinatorSend::ToDevice {
                message: CoordinatorToDeviceMessage::KeyGen(Keygen::CertifyPlease { .. }),
                ..
            }
        )
    });
    let saw_check_keygen = all_sends.iter().any(|s| {
        matches!(
            s,
            CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                inner: CoordinatorToUserKeyGenMessage::CheckKeyGen { .. },
                ..
            })
        )
    });
    assert!(
        saw_certify_please,
        "CertifyPlease must still be emitted when an invalid buffered Certification precedes valid ones"
    );
    assert!(
        saw_check_keygen,
        "CheckKeyGen must still be emitted when an invalid buffered Ack precedes valid ones"
    );

    run2.participants[0]
        .coordinator
        .finalize_remote_keygen(keygen_id, TEST_ENCRYPTION_KEY, &mut rng2)
        .expect("DKG must complete cleanly despite early invalid buffered messages");
}

#[test]
fn one_sender_cannot_crowd_out_other_early_messages() {
    use frostsnap_core::test::TEST_ENCRYPTION_KEY;
    use frostsnap_core::SessionHash;

    let mut rng1 = ChaCha20Rng::seed_from_u64(202);
    let mut run1 = Run::generate_remote(&[1, 1], &mut rng1);
    let begin1 = BeginKeygen::new(
        run1.all_device_ids(),
        2,
        "buffer cap".into(),
        KeyPurpose::Test,
        &mut rng1,
    );
    let keygen_id = begin1.keygen_id;
    run1.start_remote_keygen(begin1, &mut rng1);

    let mut all_broadcasts: Vec<RemoteKeygenMessage> = Vec::new();
    run1.run_until(&mut DefaultEnv, &mut rng1, |run| {
        for msg in &run.message_queue {
            if let Send::Broadcast {
                from,
                payload: BroadcastPayload::RemoteKeygen(payload),
                ..
            } = msg
            {
                let rk = RemoteKeygenMessage {
                    from: *from,
                    payload: payload.clone(),
                };
                if !all_broadcasts.contains(&rk) {
                    all_broadcasts.push(rk);
                }
            }
        }
        false
    })
    .unwrap();

    let coord0_id = run1.coordinator_ids()[0];
    let device0_id = run1.all_device_ids()[0];
    let mut inputs_for_0 = Vec::new();
    let mut certs_for_0 = Vec::new();
    let mut acks_for_0 = Vec::new();
    for msg in all_broadcasts {
        if msg.from == coord0_id {
            continue;
        }
        match msg.payload {
            RemoteKeygenPayload::Input(_) => inputs_for_0.push(msg),
            RemoteKeygenPayload::Certification(_) => certs_for_0.push(msg),
            RemoteKeygenPayload::Ack(_) => acks_for_0.push(msg),
        }
    }

    let mut rng2 = ChaCha20Rng::seed_from_u64(202);
    let mut run2 = Run::generate_remote(&[1, 1], &mut rng2);
    let begin2 = BeginKeygen::new(
        run2.all_device_ids(),
        2,
        "buffer cap".into(),
        KeyPurpose::Test,
        &mut rng2,
    );
    let coord_ids = run2.coordinator_ids();
    let local_devs = run2.participants[0].devices.keys().copied().collect();
    let kp0 = run2.participants[0].keypair;
    run2.participants[0]
        .coordinator
        .begin_remote_keygen(begin2, &coord_ids, &local_devs, kp0, &mut rng2)
        .unwrap();

    // One known device floods early Acks while coord 0 still waits for inputs.
    for _ in 0..256 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(
                keygen_id,
                RemoteKeygenMessage {
                    from: device0_id,
                    payload: RemoteKeygenPayload::Ack(SessionHash([0xCC; 32])),
                },
            )
            .unwrap();
    }

    // The other parties' early Certifications still fit in the buffer, so each one arrives once
    // and the keygen finishes without any message sent twice.
    for cert in certs_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, cert)
            .unwrap();
    }
    for input in inputs_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, input)
            .unwrap();
    }
    for ack in acks_for_0 {
        run2.participants[0]
            .coordinator
            .apply_keygen_message(keygen_id, ack)
            .unwrap();
    }
    run2.participants[0]
        .coordinator
        .finalize_remote_keygen(keygen_id, TEST_ENCRYPTION_KEY, &mut rng2)
        .expect("a flood from one sender must not drop anyone else's early Certification");
}
