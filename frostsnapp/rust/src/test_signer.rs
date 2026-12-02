//! A coordinator holding a real 1-of-1 bitcoin key, generated with a simulated device that has
//! also given it nonces, so a test can start a signing session that core accepts.

use crate::api::coordinator::Coordinator;
use crate::coordinator::FfiCoordinator;
use bitcoin::hashes::{sha256, Hash, HashEngine};
use frostsnap_coordinator::{DesktopSerial, UsbSerialManager};
use frostsnap_core::coordinator::{
    BeginKeygen, CoordinatorSend, CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
    FrostCoordinator,
};
use frostsnap_core::device::{DevicePrf, DeviceToUserMessage, FrostSigner, KeyPurpose};
use frostsnap_core::message::{signing::DeviceSigning, DeviceSend, DeviceToCoordinatorMessage};
use frostsnap_core::{AccessStructureRef, DeviceId, MasterAppkey, SymmetricKey};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// The key the coordinator encrypts the device's share backup to.
const ENCRYPTION_KEY: SymmetricKey = SymmetricKey([42; 32]);
/// One stream is enough for a session of a few inputs.
const NONCE_STREAMS: usize = 1;
const NONCE_BATCH_SIZE: u32 = 10;

pub(crate) struct TestSigner {
    /// Never started, so no port is ever polled.
    pub(crate) coordinator: Coordinator,
    pub(crate) access_structure_ref: AccessStructureRef,
    pub(crate) master_appkey: MasterAppkey,
    pub(crate) device_id: DeviceId,
}

impl TestSigner {
    pub(crate) fn new(network: bitcoin::Network) -> Self {
        Self::with_streams(network, NONCE_STREAMS)
    }

    /// A signer whose device holds `streams` nonce streams, one for each signing session it can
    /// have open at once.
    pub(crate) fn with_streams(network: bitcoin::Network, streams: usize) -> Self {
        let ffi = FfiCoordinator::new(
            Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap())),
            UsbSerialManager::new(Box::new(DesktopSerial)),
            None,
        )
        .unwrap();
        let rng = &mut rand::thread_rng();
        let mut device =
            FrostSigner::new_random_with_nonce_batch_size(rng, streams, NONCE_BATCH_SIZE);
        let device_id = device.device_id();
        ffi.coordinator
            .lock()
            .unwrap()
            .staged_mutate(&mut *ffi.db.lock().unwrap(), |coordinator| {
                let purpose = KeyPurpose::Bitcoin(network);
                let begin = BeginKeygen::new(vec![device_id], 1, "test".into(), purpose, rng);
                let sends = coordinator.begin_keygen(begin, rng)?;
                deliver(coordinator, &mut device, sends);
                let sends = coordinator.maybe_request_nonce_replenishment(
                    &[device_id].into(),
                    streams,
                    rng,
                );
                deliver(coordinator, &mut device, sends);
                Ok(())
            })
            .unwrap();
        let access_structure = ffi.inner().iter_access_structures().next().unwrap();
        Self {
            access_structure_ref: access_structure.access_structure_ref(),
            master_appkey: access_structure.master_appkey(),
            coordinator: Coordinator(ffi),
            device_id,
        }
    }
}

// A queue of a few test messages, where boxing the big variant would only add noise.
#[allow(clippy::large_enum_variant)]
enum Message {
    FromCoordinator(CoordinatorSend),
    FromDevice(DeviceSend),
}

/// Passes messages between the coordinator and its one device, and plays the user, until nothing
/// is left to say.
fn deliver(
    coordinator: &mut FrostCoordinator,
    device: &mut FrostSigner,
    sends: impl IntoIterator<Item = CoordinatorSend>,
) {
    let rng = &mut rand::thread_rng();
    let mut queue: VecDeque<Message> = sends.into_iter().map(Message::FromCoordinator).collect();
    while let Some(message) = queue.pop_front() {
        match message {
            Message::FromCoordinator(CoordinatorSend::ToDevice { message, .. }) => {
                let replies = device.recv_coordinator_message(message, rng).unwrap();
                queue.extend(replies.into_iter().map(Message::FromDevice));
            }
            Message::FromCoordinator(CoordinatorSend::ToUser(message)) => {
                let replies = answer_coordinator(coordinator, message);
                queue.extend(replies.into_iter().map(Message::FromCoordinator));
            }
            Message::FromDevice(DeviceSend::ToCoordinator(message)) => {
                let replies = coordinator.recv_device_message(device.device_id(), *message);
                queue.extend(replies.unwrap().into_iter().map(Message::FromCoordinator));
            }
            Message::FromDevice(DeviceSend::ToUser(message)) => {
                queue.extend(
                    play_user(device, *message)
                        .into_iter()
                        .map(Message::FromDevice),
                );
            }
        }
    }
}

/// What the user answers the coordinator with: finishing the keygen once the device has acked.
fn answer_coordinator(
    coordinator: &mut FrostCoordinator,
    message: CoordinatorToUserMessage,
) -> Vec<CoordinatorSend> {
    match message {
        CoordinatorToUserMessage::KeyGen {
            keygen_id,
            inner:
                CoordinatorToUserKeyGenMessage::KeyGenAck {
                    all_acks_received: true,
                    ..
                },
        } => {
            let rng = &mut rand::thread_rng();
            let finalize = coordinator.finalize_keygen(keygen_id, ENCRYPTION_KEY, rng);
            finalize.unwrap().into_iter().collect()
        }
        _ => vec![],
    }
}

/// What the user, and the device's own background work, answer a device with.
fn play_user(device: &mut FrostSigner, message: DeviceToUserMessage) -> Vec<DeviceSend> {
    match message {
        DeviceToUserMessage::CheckKeyGen { phase } => {
            let rng = &mut rand::thread_rng();
            let ack = device.keygen_ack(*phase, &mut TestPrf, rng).unwrap();
            ack.into_iter().collect()
        }
        DeviceToUserMessage::NonceJobs(mut batch) => {
            batch.run_until_finished(&mut TestPrf);
            let segments = batch.into_segments();
            let response = DeviceSigning::NonceResponse { segments };
            vec![DeviceSend::ToCoordinator(Box::new(
                DeviceToCoordinatorMessage::Signing(response),
            ))]
        }
        _ => vec![],
    }
}

/// Stands in for the secret a real device derives its keys from.
struct TestPrf;

impl DevicePrf for TestPrf {
    fn prf(&mut self, message: &[&[u8]]) -> [u8; 32] {
        let mut engine = sha256::Hash::engine();
        engine.input(&ENCRYPTION_KEY.0);
        for part in message {
            engine.input(part);
        }
        sha256::Hash::from_engine(engine).to_byte_array()
    }
}
