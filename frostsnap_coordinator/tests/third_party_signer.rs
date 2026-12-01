mod fake_ports;

use fake_ports::{FakeDevice, FakePorts};
use frostsnap_coordinator::frostsnap_comms::signer_protocol::{
    SignerAnnouncement, SignerProtocolVersion, SIGNER_PROTOCOL_V1,
};
use frostsnap_coordinator::frostsnap_comms::{
    genuine_check, CommsMisc, CoordinatorSendBody, CoordinatorSendMessage, DeviceName,
    DeviceSendBody, GenuineChallenge, Sha256Digest,
};
use frostsnap_coordinator::frostsnap_core::schnorr_fun::fun::Point;
use frostsnap_coordinator::frostsnap_core::DeviceId;
use frostsnap_coordinator::signer_identity::SignerIdentity;
use frostsnap_coordinator::{DeviceChange, PortDesc, UsbSerialManager};

const FROSTSNAP_VID: u16 = 12346;
const FROSTSNAP_PID: u16 = 4097;
const DEV_DIGEST: Sha256Digest = Sha256Digest([0xab; 32]);

fn frostsnap_port(id: &str) -> PortDesc {
    PortDesc {
        id: id.into(),
        vid: FROSTSNAP_VID,
        pid: FROSTSNAP_PID,
        product: None,
    }
}

fn signer_port(id: &str) -> PortDesc {
    PortDesc {
        id: id.into(),
        vid: 0x1209,
        pid: 0x0001,
        product: Some("FROST Signer".into()),
    }
}

fn new_id() -> DeviceId {
    DeviceId::new(Point::random(&mut rand::thread_rng()))
}

fn acme(protocol: SignerProtocolVersion) -> SignerAnnouncement {
    SignerAnnouncement {
        protocol,
        maker: "Acme".into(),
        model: "S1".into(),
        software_version: "0.1.0".into(),
    }
}

/// Announces, waits for the ack, then asks for a name, as a v1 signer must.
fn signer(id: DeviceId, announcement: SignerAnnouncement) -> FakeDevice {
    FakeDevice {
        id,
        says_first: vec![DeviceSendBody::AnnounceSigner(announcement)],
        says_after_ack: vec![DeviceSendBody::NeedName],
    }
}

fn frostsnap(id: DeviceId) -> FakeDevice {
    FakeDevice {
        id,
        says_first: vec![
            DeviceSendBody::Announce {
                firmware_digest: DEV_DIGEST,
            },
            DeviceSendBody::NeedName,
        ],
        says_after_ack: vec![],
    }
}

fn poll(manager: &mut UsbSerialManager) -> Vec<DeviceChange> {
    (0..10).flat_map(|_| manager.poll_ports()).collect()
}

fn connected(changes: &[DeviceChange], device: DeviceId) -> Option<SignerIdentity> {
    changes.iter().find_map(|change| match change {
        DeviceChange::Connected { id, identity, .. } if *id == device => Some(identity.clone()),
        _ => None,
    })
}

fn position(changes: &[DeviceChange], wanted: impl Fn(&DeviceChange) -> bool) -> Option<usize> {
    changes.iter().position(wanted)
}

fn acks(ports: &FakePorts, port: &str) -> usize {
    ports
        .received(port)
        .iter()
        .filter(|body| matches!(body, Some(CoordinatorSendBody::AnnounceAck)))
        .count()
}

#[test]
fn third_party_signer_registers_after_ack() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));

    let changes = poll(&mut manager);
    let identity = SignerIdentity::ThirdParty(acme(SIGNER_PROTOCOL_V1));
    assert_eq!(connected(&changes, id), Some(identity.clone()));
    assert_eq!(acks(&ports, "signer"), 1);
    let connected_at = position(&changes, |c| matches!(c, DeviceChange::Connected { .. }));
    let needs_name_at = position(
        &changes,
        |c| matches!(c, DeviceChange::NeedsName { id: n } if *n == id),
    );
    assert!(connected_at < needs_name_at && needs_name_at.is_some());
    assert_eq!(manager.identity_for_device(id), Some(identity));

    let changes = name_it(&ports, &mut manager, "signer", id, "Bob");
    assert!(changes.iter().any(
        |c| matches!(c, DeviceChange::Registered { id: r, name } if *r == id && name == "Bob")
    ));
}

/// Has `id` name itself `name`, as a signer does when keygen finalizes, and has the app accept
/// the name as it does on `NameChange`. Returns the changes that follow.
fn name_it(
    ports: &FakePorts,
    manager: &mut UsbSerialManager,
    port: &str,
    id: DeviceId,
    name: &str,
) -> Vec<DeviceChange> {
    let name = DeviceName::try_from(name).unwrap();
    ports.say(port, id, DeviceSendBody::SetName { name: name.clone() });
    let mut changes = poll(manager);
    if changes
        .iter()
        .any(|c| matches!(c, DeviceChange::NameChange { id: n, .. } if *n == id))
    {
        manager.accept_device_name(id, name.to_string());
        changes.extend(poll(manager));
    }
    changes
}

fn needs_name(changes: &[DeviceChange], device: DeviceId) -> bool {
    changes
        .iter()
        .any(|c| matches!(c, DeviceChange::NeedsName { id } if *id == device))
}

fn name_change(changes: &[DeviceChange], device: DeviceId) -> bool {
    changes
        .iter()
        .any(|c| matches!(c, DeviceChange::NameChange { id, .. } if *id == device))
}

/// The app keeps the names it has accepted, but a signer is only registered under the name it
/// gives on this connection: it may have been erased and reset under the same id.
#[test]
fn a_returning_signer_isnt_registered_under_its_old_name() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    assert!(registered(
        &name_it(&ports, &mut manager, "signer", id, "Bob"),
        id
    ));

    ports.unplug("signer");
    poll(&mut manager);
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let changes = poll(&mut manager);
    assert!(needs_name(&changes, id));
    assert!(!registered(&changes, id), "{changes:?}");

    // Its NeedName cleared the old name, so the same name given again is news to the app.
    let changes = name_it(&ports, &mut manager, "signer", id, "Bob");
    assert!(name_change(&changes, id));
    assert!(registered(&changes, id));
}

/// A returning signer that gives a new name is registered under that name once the app accepts
/// it, never under the one kept from before.
#[test]
fn a_returning_signer_is_registered_under_its_new_name() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    name_it(&ports, &mut manager, "signer", id, "Bob");

    ports.unplug("signer");
    poll(&mut manager);
    let eve = DeviceName::try_from("Eve").unwrap();
    let renamed = FakeDevice {
        id,
        says_first: vec![DeviceSendBody::AnnounceSigner(acme(SIGNER_PROTOCOL_V1))],
        says_after_ack: vec![DeviceSendBody::SetName { name: eve }],
    };
    ports.plug(signer_port("signer"), vec![renamed]);
    let changes = poll(&mut manager);
    assert!(name_change(&changes, id));
    assert!(!registered(&changes, id), "{changes:?}");

    manager.accept_device_name(id, "Eve".into());
    let changes = poll(&mut manager);
    assert!(changes.iter().any(
        |c| matches!(c, DeviceChange::Registered { id: r, name } if *r == id && name == "Eve")
    ));
}

#[test]
fn a_returning_signer_that_names_itself_is_registered() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    name_it(&ports, &mut manager, "signer", id, "Bob");

    ports.unplug("signer");
    poll(&mut manager);
    let named = FakeDevice {
        id,
        says_first: vec![DeviceSendBody::AnnounceSigner(acme(SIGNER_PROTOCOL_V1))],
        says_after_ack: vec![DeviceSendBody::SetName { name: bob() }],
    };
    ports.plug(signer_port("signer"), vec![named]);
    let changes = poll(&mut manager);
    assert!(!name_change(&changes, id));
    assert!(changes.iter().any(
        |c| matches!(c, DeviceChange::Registered { id: r, name } if *r == id && name == "Bob")
    ));
}

#[test]
fn invalid_announcement_is_not_acked() {
    let bad = [
        SignerAnnouncement {
            maker: "".into(),
            ..acme(SIGNER_PROTOCOL_V1)
        },
        SignerAnnouncement {
            model: "a".repeat(33),
            ..acme(SIGNER_PROTOCOL_V1)
        },
        SignerAnnouncement {
            software_version: "a\nb".into(),
            ..acme(SIGNER_PROTOCOL_V1)
        },
    ];
    let ports = FakePorts::default();
    let mut ids = vec![];
    for (i, announcement) in bad.into_iter().enumerate() {
        let id = new_id();
        // Doesn't wait for an ack before asking for a name, which a v1 signer must not do.
        let impatient = FakeDevice {
            id,
            says_first: vec![
                DeviceSendBody::AnnounceSigner(announcement),
                DeviceSendBody::NeedName,
            ],
            says_after_ack: vec![],
        };
        ports.plug(signer_port(&format!("signer-{i}")), vec![impatient]);
        ids.push(id);
    }
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));

    let changes = poll(&mut manager);
    assert!(changes.is_empty(), "{changes:?}");
    for (i, id) in ids.into_iter().enumerate() {
        assert_eq!(acks(&ports, &format!("signer-{i}")), 0);
        assert_eq!(manager.identity_for_device(id), None);
    }
}

/// An app that doesn't speak the signer's version leaves it out, as an older app does, so it never
/// reaches Ready or gets a request it might misread. The signer's own timeout tells its user.
#[test]
fn unsupported_protocol_is_not_acked() {
    let ports = FakePorts::default();
    let id = new_id();
    // Names itself without waiting, so a name that slips through would show.
    let impatient = FakeDevice {
        id,
        says_first: vec![
            DeviceSendBody::AnnounceSigner(acme(SignerProtocolVersion(2))),
            DeviceSendBody::NeedName,
            DeviceSendBody::SetName { name: bob() },
        ],
        says_after_ack: vec![DeviceSendBody::NeedName],
    };
    ports.plug(signer_port("signer"), vec![impatient]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));

    let changes = poll(&mut manager);
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(acks(&ports, "signer"), 0);
    assert_eq!(manager.identity_for_device(id), None);
}

fn registered(changes: &[DeviceChange], device: DeviceId) -> bool {
    changes
        .iter()
        .any(|c| matches!(c, DeviceChange::Registered { id, .. } if *id == device))
}

fn bob() -> DeviceName {
    DeviceName::try_from("Bob").unwrap()
}

/// A device that announces again starts a new connection. If that announcement is refused, the
/// old connection's registration must not carry on under the same id.
#[test]
fn a_refused_reannouncement_drops_the_old_registration() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    assert!(registered(
        &name_it(&ports, &mut manager, "signer", id, "Bob"),
        id
    ));

    let eve = DeviceName::try_from("Eve").unwrap();
    ports.say(
        "signer",
        id,
        DeviceSendBody::AnnounceSigner(acme(SignerProtocolVersion(2))),
    );
    ports.say("signer", id, DeviceSendBody::SetName { name: eve });
    let changes = poll(&mut manager);
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, DeviceChange::Disconnected { id: gone } if *gone == id)),
        "{changes:?}"
    );
    assert!(
        !changes
            .iter()
            .any(|c| matches!(c, DeviceChange::NameChange { .. })),
        "{changes:?}"
    );
    assert_eq!(manager.identity_for_device(id), None);
    assert!(!manager.registered_devices().contains(&id));
}

/// A port opened for its product string isn't Frostsnap hardware, so what it says can't make it a
/// Frostsnap device, which a dev build would offer to flash.
#[test]
fn a_signer_port_cant_announce_frostsnap_firmware() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(signer_port("signer"), vec![frostsnap(id)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));

    let changes = poll(&mut manager);
    assert!(connected(&changes, id).is_none(), "{changes:?}");
    assert_eq!(acks(&ports, "signer"), 0);
    assert_eq!(manager.identity_for_device(id), None);
}

fn app_messages_from(changes: &[DeviceChange], device: DeviceId) -> usize {
    changes
        .iter()
        .filter(|c| matches!(c, DeviceChange::AppMessage(message) if message.from == device))
        .count()
}

/// A frame's `from` is only believed on the port its device announced on, or one device could
/// answer a protocol for another.
#[test]
fn a_device_can_only_speak_for_itself_on_its_own_port() {
    let ports = FakePorts::default();
    let (device, signer_id) = (new_id(), new_id());
    ports.plug(frostsnap_port("frostsnap"), vec![frostsnap(device)]);
    ports.plug(
        signer_port("signer"),
        vec![signer(signer_id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    let recorded = || DeviceSendBody::Misc(CommsMisc::BackupRecorded);
    ports.say("signer", device, recorded());
    ports.say("signer", device, DeviceSendBody::SetName { name: bob() });
    ports.say("signer", device, DeviceSendBody::NeedName);
    let changes = poll(&mut manager);
    assert_eq!(app_messages_from(&changes, device), 0, "{changes:?}");
    assert!(!name_change(&changes, device));
    assert!(!needs_name(&changes, device));

    ports.say("frostsnap", device, recorded());
    assert_eq!(app_messages_from(&poll(&mut manager), device), 1);
}

fn disconnected(changes: &[DeviceChange], device: DeviceId) -> bool {
    changes
        .iter()
        .any(|c| matches!(c, DeviceChange::Disconnected { id } if *id == device))
}

/// A refused announcement ends a registration only on the port it arrived on: anything can claim
/// an id on another port.
#[test]
fn a_refused_signer_announcement_elsewhere_leaves_the_registration() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    name_it(&ports, &mut manager, "signer", id, "Bob");

    ports.plug(
        signer_port("impostor"),
        vec![signer(id, acme(SignerProtocolVersion(2)))],
    );
    let changes = poll(&mut manager);
    assert!(!disconnected(&changes, id), "{changes:?}");
    assert!(manager.identity_for_device(id).is_some());
    assert!(manager.registered_devices().contains(&id));
}

#[test]
fn an_ignored_frostsnap_announcement_elsewhere_leaves_the_registration() {
    let ports = FakePorts::default();
    let device = new_id();
    ports.plug(frostsnap_port("frostsnap"), vec![frostsnap(device)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    ports.plug(signer_port("impostor"), vec![frostsnap(device)]);
    let changes = poll(&mut manager);
    assert!(!disconnected(&changes, device), "{changes:?}");
    assert!(manager.identity_for_device(device).is_some());
}

fn challenge() -> CoordinatorSendBody {
    genuine_check::CoordinatorMessage::RequestFactoryAttestation {
        challenge: GenuineChallenge([1; 32]),
    }
    .into()
}

/// A port sends one queued message per poll. What was queued for an id's old connection mustn't
/// go out after the id announces again as something else.
#[test]
fn a_reannouncement_drops_what_was_queued_for_the_old_connection() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(frostsnap_port("port"), vec![frostsnap(id)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    for _ in 0..3 {
        manager
            .usb_sender()
            .send(CoordinatorSendMessage::to(id, challenge()));
    }
    manager.poll_ports();
    let challenged = |ports: &FakePorts| {
        ports
            .received_for("port", id)
            .iter()
            .filter(|body| matches!(body, Some(CoordinatorSendBody::GenuineCheck(_))))
            .count()
    };
    assert_eq!(
        challenged(&ports),
        1,
        "one queued message goes out per poll"
    );

    ports.say(
        "port",
        id,
        DeviceSendBody::AnnounceSigner(acme(SIGNER_PROTOCOL_V1)),
    );
    poll(&mut manager);
    assert_eq!(
        manager.identity_for_device(id).map(|i| i.is_third_party()),
        Some(true)
    );
    assert_eq!(challenged(&ports), 1);
}

#[test]
fn a_refused_reannouncement_drops_the_queued_ack() {
    let ports = FakePorts::default();
    let (device, signer_id) = (new_id(), new_id());
    ports.plug(frostsnap_port("chain"), vec![frostsnap(device)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    // Messages for the Frostsnap device ahead of it hold the signer's ack in the queue.
    for _ in 0..3 {
        manager.usb_sender().send(CoordinatorSendMessage::to(
            device,
            CoordinatorSendBody::Cancel,
        ));
    }
    ports.say(
        "chain",
        signer_id,
        DeviceSendBody::AnnounceSigner(acme(SIGNER_PROTOCOL_V1)),
    );
    ports.say(
        "chain",
        signer_id,
        DeviceSendBody::AnnounceSigner(acme(SignerProtocolVersion(2))),
    );
    poll(&mut manager);
    assert_eq!(manager.identity_for_device(signer_id), None);
    let acked = ports
        .received_for("chain", signer_id)
        .iter()
        .filter(|body| matches!(body, Some(CoordinatorSendBody::AnnounceAck)))
        .count();
    assert_eq!(acked, 0);
}

/// A signer asks for a name only at the start of a connection. Once it has given one, a NeedName
/// is ignored, so the manager, the app's device list and its protocols keep agreeing on its name.
#[test]
fn a_named_signer_cant_ask_for_a_name_again() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(
        signer_port("signer"),
        vec![signer(id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    assert!(needs_name(&poll(&mut manager), id));

    // Named, but not yet accepted by the app.
    ports.say("signer", id, DeviceSendBody::SetName { name: bob() });
    assert!(name_change(&poll(&mut manager), id));
    ports.say("signer", id, DeviceSendBody::NeedName);
    let changes = poll(&mut manager);
    assert!(!needs_name(&changes, id), "{changes:?}");
    manager.accept_device_name(id, "Bob".into());
    assert!(registered(&poll(&mut manager), id));

    // Named and registered.
    ports.say("signer", id, DeviceSendBody::NeedName);
    let changes = poll(&mut manager);
    assert!(!needs_name(&changes, id), "{changes:?}");
    assert!(manager.registered_devices().contains(&id));
}

/// A third-party signer's name is shown beside its maker and in the upgrade's refusal, so it is
/// held to the announcement's rule. A Frostsnap device's name isn't.
#[test]
fn a_signer_name_that_cant_be_shown_is_refused() {
    let ports = FakePorts::default();
    let (signer_id, device) = (new_id(), new_id());
    ports.plug(
        signer_port("signer"),
        vec![signer(signer_id, acme(SIGNER_PROTOCOL_V1))],
    );
    ports.plug(frostsnap_port("frostsnap"), vec![frostsnap(device)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    for bad in [" Bob", "B\u{202e}ob", "   "] {
        let name = DeviceName::try_from(bad).unwrap();
        ports.say("signer", signer_id, DeviceSendBody::SetName { name });
        let changes = poll(&mut manager);
        assert!(!name_change(&changes, signer_id), "{bad:?}: {changes:?}");
    }
    assert!(registered(
        &name_it(&ports, &mut manager, "signer", signer_id, "Bob"),
        signer_id
    ));

    let spaced = DeviceName::try_from(" Bob").unwrap();
    ports.say(
        "frostsnap",
        device,
        DeviceSendBody::SetName { name: spaced },
    );
    assert!(name_change(&poll(&mut manager), device));
}
