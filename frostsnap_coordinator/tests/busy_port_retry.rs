mod common;

use common::FakeSerial;
use frostsnap_coordinator::frostsnap_core::schnorr_fun::fun::Point;
use frostsnap_coordinator::frostsnap_core::DeviceId;
use frostsnap_coordinator::{DeviceChange, UsbSerialManager, BUSY_PORT_RETRY_PERIOD};
use std::sync::atomic::Ordering;

fn poll(manager: &mut UsbSerialManager) -> Vec<DeviceChange> {
    (0..5).flat_map(|_| manager.poll_ports()).collect()
}

fn connected(changes: &[DeviceChange], device_id: DeviceId) -> bool {
    changes
        .iter()
        .any(|c| matches!(c, DeviceChange::Connected { id, .. } if *id == device_id))
}

#[test]
fn busy_port_is_retried_after_release() {
    let device_id = DeviceId::new(Point::random(&mut rand::thread_rng()));
    let serial = FakeSerial::new(device_id);
    let (opens, busy) = (serial.opens.clone(), serial.busy.clone());
    busy.store(true, Ordering::SeqCst);
    let mut manager = UsbSerialManager::new(Box::new(serial));

    let changes = poll(&mut manager);
    assert!(!connected(&changes, device_id));
    assert_eq!(opens.load(Ordering::SeqCst), 1);

    busy.store(false, Ordering::SeqCst);
    let changes = poll(&mut manager);
    assert!(!connected(&changes, device_id));
    assert_eq!(
        opens.load(Ordering::SeqCst),
        1,
        "a busy port must not be retried on every poll"
    );

    std::thread::sleep(BUSY_PORT_RETRY_PERIOD);
    let changes = poll(&mut manager);
    assert!(connected(&changes, device_id));
    assert_eq!(opens.load(Ordering::SeqCst), 2);

    let changes = poll(&mut manager);
    assert!(changes.is_empty());
    assert_eq!(
        opens.load(Ordering::SeqCst),
        2,
        "an opened port must leave the retry schedule"
    );
}
