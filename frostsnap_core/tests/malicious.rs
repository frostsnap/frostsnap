//! Tests for a malicious actions. A malicious coordinator, a malicious device or both.
use common::TEST_ENCRYPTION_KEY;
use env::TestEnv;
use frostsnap_core::coordinator::{BeginKeygen, CoordinatorSend};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::message::{
    keygen::{self, DeviceKeygen},
    CoordinatorToDeviceMessage, DeviceSend, DeviceToCoordinatorMessage, Keygen,
};
use frostsnap_core::{DeviceId, KeygenId, WireSignTask};
use rand_chacha::rand_core::SeedableRng;
use rand_chacha::ChaCha20Rng;

use crate::common::{Run, Send};
mod common;
mod env;

/// An id with a valid prefix whose x coordinate (zero) isn't on the curve. Only a broken or
/// malicious device can announce an id like this.
fn invalid_device_id() -> DeviceId {
    let mut bytes = [0u8; 33];
    bytes[0] = 0x02;
    let device_id = DeviceId(bytes);
    assert!(device_id.try_pubkey().is_none());
    device_id
}

/// No key exists to encrypt the invalid device's share to, so the coordinator must refuse to start
/// rather than encrypt the share to a key anyone can read.
#[test]
fn coordinator_refuses_keygen_with_invalid_device_id() {
    let mut test_rng = ChaCha20Rng::from_seed([45u8; 32]);
    let mut run = Run::generate(2, &mut test_rng);
    let mut devices = run.device_vec();
    devices.push(invalid_device_id());
    let begin = BeginKeygen::new(devices, 2, "test".into(), KeyPurpose::Test, &mut test_rng);
    let keygen_id = begin.keygen_id;

    let error = run
        .coordinator
        .begin_keygen(begin, &mut test_rng)
        .expect_err("a keygen with an invalid device id must not start")
        .to_string();
    assert!(error.contains("is not a valid point"), "{error}");

    // Nothing was left pending, so the same keygen id starts cleanly with only the real devices.
    let begin = BeginKeygen::new_with_id(
        run.device_vec(),
        2,
        "test".into(),
        KeyPurpose::Test,
        keygen_id,
    );
    let send = run.coordinator.begin_keygen(begin, &mut test_rng).unwrap();
    run.extend(send);
    run.run_until_finished(&mut TestEnv::default(), &mut test_rng)
        .unwrap();
    assert_eq!(run.coordinator.iter_keys().count(), 1);
}

/// A device must not answer a keygen that lists an invalid id, because its answer would carry a
/// share for that id encrypted to a key anyone can read.
#[test]
fn device_refuses_keygen_with_invalid_device_id() {
    use schnorr_fun::fun::{KeyPair, Scalar};
    let mut test_rng = ChaCha20Rng::from_seed([46u8; 32]);
    let mut run = Run::generate(1, &mut test_rng);
    let device_id = run.device_vec()[0];
    let begin = keygen::Begin {
        keygen_id: KeygenId::from_bytes([7u8; 16]),
        devices: vec![device_id, invalid_device_id()],
        threshold: 2,
        key_name: "test".into(),
        purpose: KeyPurpose::Test,
        coordinator_public_keys: vec![KeyPair::new(Scalar::random(&mut test_rng)).public_key()],
    };

    let error = run
        .device(device_id)
        .recv_coordinator_message(begin.into(), &mut test_rng)
        .expect_err("a device must not answer a keygen with an invalid device id")
        .to_string();
    assert!(error.contains("is not a valid point"), "{error}");
}

/// A certificate from an id that isn't a point gets refused without a panic, and the keygen it
/// names carries on.
#[test]
fn coordinator_refuses_keygen_certificate_from_invalid_device_id() {
    let mut test_rng = ChaCha20Rng::from_seed([47u8; 32]);
    let mut run = Run::generate(2, &mut test_rng);
    let begin = BeginKeygen::new(
        run.device_vec(),
        2,
        "test".into(),
        KeyPurpose::Test,
        &mut test_rng,
    );
    let send = run.coordinator.begin_keygen(begin, &mut test_rng).unwrap();
    run.extend(send);

    let mut refused = None;
    run.run_until(&mut TestEnv::default(), &mut test_rng, |run| {
        let certify = run.message_queue.iter().find_map(|send| match send {
            Send::DeviceToCoordinator {
                message: message @ DeviceToCoordinatorMessage::KeyGen(DeviceKeygen::Certify { .. }),
                ..
            } => Some(message.clone()),
            _ => None,
        });
        if let (None, Some(certify)) = (&refused, certify) {
            refused = Some(
                run.coordinator
                    .recv_device_message(invalid_device_id(), certify),
            );
        }
        false
    })
    .unwrap();

    let error = refused
        .expect("the devices sent certificates")
        .expect_err("a certificate from an invalid device id must be refused")
        .to_string();
    assert!(error.contains("is not a valid point"), "{error}");
    assert_eq!(run.coordinator.iter_keys().count(), 1);
}

/// Models a coordinator maliciously replacing a public polynomial contribution and providing a
/// correct share under that malicious polynomial. The device that has had their share replaced
/// should notice it and abort.
#[test]
fn keygen_maliciously_replace_public_poly() {
    let mut test_rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut other_rng = ChaCha20Rng::from_seed([21u8; 32]);
    let mut run = Run::generate(1, &mut test_rng);
    let device_set = run.device_set();
    let mut shadow_device = run.devices.values().next().unwrap().clone();

    use rand_chacha::rand_core::{RngCore, SeedableRng};
    let mut seed = [0u8; 32];
    test_rng.fill_bytes(&mut seed);
    let mut coordinator_rng = ChaCha20Rng::from_seed(seed);

    let keygen_init = run
        .coordinator
        .begin_keygen(
            BeginKeygen::new(
                device_set.into_iter().collect(),
                1,
                "test".into(),
                KeyPurpose::Test,
                &mut test_rng,
            ),
            &mut coordinator_rng,
        )
        .unwrap();
    let do_keygen = keygen_init
        .clone()
        .into_iter()
        .find_map(|msg| match msg {
            CoordinatorSend::ToDevice {
                message: dokeygen @ CoordinatorToDeviceMessage::KeyGen(Keygen::Begin(_)),
                ..
            } => Some(dokeygen),
            _ => None,
        })
        .unwrap();

    run.extend(keygen_init.clone());

    let result = run.run_until(&mut TestEnv::default(), &mut test_rng, move |run| {
        for send in run.message_queue.iter_mut() {
            if let Send::DeviceToCoordinator {
                from: _,
                message: DeviceToCoordinatorMessage::KeyGen(DeviceKeygen::Response(input)),
            } = send
            {
                // A "man in the middle" replace the polynomial the coordinator actually
                // receives with a different one generated with different randomness. This should
                // cause the device to detect the switch and abort.
                let malicious_messages = shadow_device
                    .recv_coordinator_message(do_keygen.clone(), &mut other_rng)
                    .unwrap();
                let malicious_keygen_response = malicious_messages
                    .into_iter()
                    .find_map(|send| match send {
                        DeviceSend::ToCoordinator(boxed) => match *boxed {
                            DeviceToCoordinatorMessage::KeyGen(DeviceKeygen::Response(
                                response,
                            )) => Some(response),
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap();
                *input = malicious_keygen_response;
            }
        }
        run.message_queue.is_empty()
    });

    assert!(result.is_err());
}

/// Send different signing requests with the same nonces twice.
/// The device should reject signing the second request.
#[test]
#[should_panic(expected = "Attempt to reuse nonces")]
fn send_sign_req_with_same_nonces_but_different_message() {
    let mut test_rng = ChaCha20Rng::from_seed([42u8; 32]);
    let mut run = Run::start_after_keygen_and_nonces(
        1,
        1,
        &mut TestEnv::default(),
        &mut test_rng,
        1,
        KeyPurpose::Test,
    );
    let device_set = run.device_set();
    let key_data = run.coordinator.iter_keys().next().unwrap();
    let task1 = WireSignTask::Test {
        message: "utxo.club!".into(),
    };
    let access_structure_ref = key_data
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let session_id = run
        .coordinator
        .start_sign(access_structure_ref, task1, &device_set, &mut test_rng)
        .unwrap();

    let mut sign_req = None;
    for device_id in &device_set {
        sign_req = Some(run.coordinator.request_device_sign(
            session_id,
            *device_id,
            TEST_ENCRYPTION_KEY,
        ));
        run.extend(sign_req.clone().unwrap());
    }
    run.run_until_finished(&mut TestEnv::default(), &mut test_rng)
        .unwrap();

    let mut sign_req = sign_req.unwrap();
    sign_req.request_sign.group_sign_req.sign_task = WireSignTask::Test {
        message: "we lost track of first FROST txn on bitcoin mainnet @ bushbash 2022".into(),
    };

    run.extend(sign_req);
    // This will panic when sign_ack tries to reuse nonces
    run.run_until_finished(&mut TestEnv::default(), &mut test_rng)
        .unwrap();
}

/// Test that a malicious coordinator providing wrong root_shared_key during consolidation
/// is detected by the polynomial checksum validation
#[test]
fn malicious_consolidation_wrong_root_shared_key() {
    use schnorr_fun::fun::{poly, prelude::*};

    let mut test_rng = ChaCha20Rng::from_seed([44u8; 32]);
    let mut env = TestEnv::default();

    // Do a 3-of-3 keygen to have enough degrees of freedom for the attack
    let mut run =
        Run::start_after_keygen_and_nonces(3, 3, &mut env, &mut test_rng, 3, KeyPurpose::Test);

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

    // We should have backups in the env
    assert_eq!(env.backups.len(), 3);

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

    // Get the PhysicalBackupPhase from the env that was populated when the device responded
    let physical_backup_phase = *env
        .physical_backups_entered
        .last()
        .expect("Should have a physical backup phase");

    // Get the proper consolidation message from the coordinator
    let mut consolidate_message = run
        .coordinator
        .tell_device_to_consolidate_physical_backup(
            physical_backup_phase,
            access_structure_ref,
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();

    // Create a malicious root_shared_key that:
    // 1. Has the same public key (first coefficient)
    // 2. Evaluates to the correct share for this device
    // 3. But is a different polynomial overall
    // This is the most pernicious attack - everything the device can verify looks correct!

    let device_share_image = physical_backup_phase.backup.share_image;

    // Create a malicious polynomial by interpolating through:
    // - The device's correct share point
    // - One other correct point from the polynomial
    // - One malicious point that's NOT on the correct polynomial

    let other_index = if consolidate_message.share_index == s!(2).public() {
        s!(3).public()
    } else {
        s!(2).public()
    };

    let malicious_share_images = [
        device_share_image,
        // Use a point that's on the correct polynomial
        consolidate_message.root_shared_key.share_image(other_index),
        // Create a malicious point that's NOT on the correct polynomial
        schnorr_fun::frost::ShareImage {
            index: s!(99).public(),
            image: g!(77 * G).normalize().mark_zero(),
        },
    ];

    // Interpolate to get the malicious polynomial
    let malicious_shares: Vec<(schnorr_fun::frost::ShareIndex, Point<Normal, Public, Zero>)> =
        malicious_share_images
            .iter()
            .map(|img| (img.index, img.image))
            .collect();
    let malicious_interpolated = poly::point::interpolate(&malicious_shares);
    let malicious_poly_points: Vec<Point<Normal, Public, Zero>> =
        poly::point::normalize(malicious_interpolated).collect();

    let malicious_shared_key =
        schnorr_fun::frost::SharedKey::from_poly(malicious_poly_points.clone());

    // Verify it evaluates to the correct share for this device
    assert_eq!(
        malicious_shared_key.share_image(consolidate_message.share_index),
        device_share_image,
        "Malicious key should evaluate to correct share for device"
    );

    // But it's a different polynomial overall
    assert_ne!(
        malicious_shared_key.point_polynomial(),
        consolidate_message.root_shared_key.point_polynomial(),
        "Malicious key should be a different polynomial"
    );

    // Mutate the consolidation message to have the malicious root_shared_key
    consolidate_message.root_shared_key =
        malicious_shared_key.non_zero().expect("Should be non-zero");

    // Send the malicious consolidation to the device
    run.extend(consolidate_message);
    let result = run.run_until_finished(&mut env, &mut test_rng);

    // The device should reject this because the polynomial checksum doesn't match
    assert!(
        result.is_err(),
        "Device should reject consolidation with wrong root_shared_key"
    );
    let error_msg = result.unwrap_err().to_string();
    assert!(
        error_msg.contains("polynomial checksum validation failed"),
        "Should fail to consolidate due to checksum mismatch, got: {}",
        error_msg
    );
}
