mod common;

use common::FakeSerial;
use frostsnap_coordinator::enter_physical_backup::EnterPhysicalBackup;
use frostsnap_coordinator::frostsnap_comms::{
    CoordinatorSendBody, CoordinatorSendMessage, NameCommand, ReceiveSerial, Upstream,
    BINCODE_CONFIG,
};
use frostsnap_coordinator::frostsnap_core::coordinator::{BeginKeygen, FrostCoordinator};
use frostsnap_coordinator::frostsnap_core::device::KeyPurpose;
use frostsnap_coordinator::frostsnap_core::message::CoordinatorRestoration;
use frostsnap_coordinator::frostsnap_core::message::CoordinatorToDeviceMessage;
use frostsnap_coordinator::frostsnap_core::schnorr_fun::fun::Point;
use frostsnap_coordinator::frostsnap_core::DeviceId;
use frostsnap_coordinator::{
    keygen::KeyGen, DeviceChange, DeviceMode, UiProtocol, UsbSerialManager,
};
use std::sync::Mutex;

/// Keygen's batch reaches the device whole, in order, between what was sent before and after it.
#[test]
fn keygen_reaches_the_device_right_after_its_name() {
    let mut rng = rand::thread_rng();
    let device_id = DeviceId::new(Point::random(&mut rng));
    let mut keygen = KeyGen::new(
        (),
        &mut FrostCoordinator::new(),
        [device_id].into(),
        BeginKeygen::new(
            vec![device_id],
            1,
            "wallet".into(),
            KeyPurpose::Test,
            &mut rng,
        ),
        [(device_id, "Alpha".try_into().unwrap())].into(),
        &mut rng,
    );
    assert_eq!(
        sent_between_cancels(device_id, keygen.poll()),
        ["cancel", "preview Alpha", "start keygen", "cancel"]
    );
}

/// The same for a backup entry, whose name goes right before the request to enter the backup.
#[test]
fn backup_entry_reaches_the_device_right_after_its_name() {
    let device_id = DeviceId::new(Point::random(&mut rand::thread_rng()));
    let mut entry = EnterPhysicalBackup::new((), device_id, "Alpha".try_into().unwrap());
    entry.connected(device_id, DeviceMode::Blank);
    assert_eq!(
        sent_between_cancels(device_id, entry.poll()),
        ["cancel", "preview Alpha", "enter backup", "cancel"]
    );
}

/// Sends the device a cancel, `batch`, then another cancel, through the real manager, and returns
/// what reached the device.
fn sent_between_cancels(device_id: DeviceId, batch: Vec<CoordinatorSendMessage>) -> Vec<String> {
    let serial = FakeSerial::new(device_id);
    let writes = serial.writes.clone();
    let mut manager = UsbSerialManager::new(Box::new(serial));
    let changes: Vec<_> = (0..5).flat_map(|_| manager.poll_ports()).collect();
    assert!(changes
        .iter()
        .any(|c| matches!(c, DeviceChange::Connected { id, .. } if *id == device_id)));

    let sender = manager.usb_sender();
    sender.send_cancel(device_id);
    sender.send_batch(batch);
    sender.send_cancel(device_id);
    // One message goes out on the port per poll.
    for _ in 0..10 {
        manager.poll_ports();
    }
    received(&writes)
}

/// What each message written to the port asks of the device.
fn received(writes: &Mutex<Vec<u8>>) -> Vec<String> {
    let writes = writes.lock().unwrap();
    let mut unread = writes.as_slice();
    let mut received = vec![];
    while !unread.is_empty() {
        let (frame, used): (ReceiveSerial<Upstream>, usize) =
            bincode::decode_from_slice(unread, BINCODE_CONFIG).unwrap();
        unread = &unread[used..];
        if let ReceiveSerial::Message(message) = frame {
            received.push(match message.message_body.decode().unwrap() {
                CoordinatorSendBody::Naming(NameCommand::Preview(name)) => {
                    format!("preview {name}")
                }
                CoordinatorSendBody::Core(CoordinatorToDeviceMessage::KeyGen(_)) => {
                    "start keygen".into()
                }
                CoordinatorSendBody::Core(CoordinatorToDeviceMessage::Restoration(
                    CoordinatorRestoration::EnterPhysicalBackup { .. },
                )) => "enter backup".into(),
                CoordinatorSendBody::Cancel => "cancel".into(),
                CoordinatorSendBody::AnnounceAck => continue,
                _ => panic!("unexpected message"),
            });
        }
    }
    received
}
