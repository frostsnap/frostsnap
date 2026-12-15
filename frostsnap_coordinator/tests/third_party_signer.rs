mod fake_ports;

use fake_ports::{FakeDevice, FakePorts};
use frostsnap_coordinator::firmware_upgrade::{
    FirmwareUpgradeConfirmState, FirmwareUpgradeProtocol,
};
use frostsnap_coordinator::frostsnap_comms::signer_protocol::{
    SignerAnnouncement, SignerProtocolVersion, SIGNER_PROTOCOL_V1,
};
use frostsnap_coordinator::frostsnap_comms::{
    genuine_check, CommsMisc, CoordinatorSendBody, CoordinatorSendMessage,
    CoordinatorUpgradeMessage, Destination, DeviceName, DeviceSendBody, GenuineChallenge,
    Sha256Digest, WireDeviceSendBody, BINCODE_CONFIG,
};
use frostsnap_coordinator::frostsnap_core::schnorr_fun::fun::{
    marker::{NonZero, Normal, Public},
    Point,
};
use frostsnap_coordinator::frostsnap_core::DeviceId;
use frostsnap_coordinator::signer_identity::SignerIdentity;
use frostsnap_coordinator::{
    Completion, DeviceChange, FirmwareBin, PortDesc, Sink, UiProtocol, UsbSerialManager,
    ValidatedFirmwareBin,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

const FROSTSNAP_VID: u16 = 12346;
const FROSTSNAP_PID: u16 = 4097;
const DEV_DIGEST: Sha256Digest = Sha256Digest([0xab; 32]);
const CHAINED: &str = "Unplug Acme S1 before upgrading: it is chained behind a Frostsnap device.";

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

fn upgrade_messages(ports: &FakePorts, port: &str) -> Vec<CoordinatorUpgradeMessage> {
    ports
        .received(port)
        .into_iter()
        .filter_map(|body| match body {
            Some(CoordinatorSendBody::Upgrade(message)) => Some(message),
            _ => None,
        })
        .collect()
}

/// A build of firmware no release names, so the app counts as a dev build that can upgrade a
/// device on other dev firmware.
fn dev_firmware() -> ValidatedFirmwareBin {
    let mut bytes = include_bytes!("v0.0.1-firmware-unsigned.bin").to_vec();
    *bytes.last_mut().unwrap() ^= 0xff;
    let firmware = FirmwareBin::new(Box::leak(bytes.into_boxed_slice()))
        .validate()
        .unwrap();
    assert_eq!(firmware.version(), None);
    firmware
}

#[derive(Clone, Default)]
struct States(Arc<Mutex<Vec<FirmwareUpgradeConfirmState>>>);

impl Sink<FirmwareUpgradeConfirmState> for States {
    fn send(&self, state: FirmwareUpgradeConfirmState) {
        self.0.lock().unwrap().push(state);
    }
}

impl States {
    fn last(&self) -> FirmwareUpgradeConfirmState {
        self.0.lock().unwrap().last().cloned().unwrap()
    }
}

fn upgrade(
    manager: &UsbSerialManager,
    devices: &[DeviceId],
    need_upgrade: &[DeviceId],
    firmware_bin: ValidatedFirmwareBin,
) -> (FirmwareUpgradeProtocol, States) {
    let identities: HashMap<_, _> = devices
        .iter()
        .map(|id| (*id, manager.identity_for_device(*id).unwrap()))
        .collect();
    let states = States::default();
    let usb_sender = manager.usb_sender();
    let protocol = FirmwareUpgradeProtocol::new(
        identities,
        need_upgrade.iter().copied().collect::<BTreeSet<_>>(),
        move || usb_sender.chained_signers(),
        firmware_bin,
        states.clone(),
    );
    protocol.emit_state();
    (protocol, states)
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

/// Ids that aren't compressed public keys: a zero id, an x off the curve, an x above p and a wrong
/// prefix.
fn ids_that_arent_public_keys() -> [DeviceId; 4] {
    // 5³ + 7 isn't a square mod p, so no point has x = 5.
    let mut off_curve = [0; 33];
    off_curve[0] = 0x02;
    off_curve[32] = 5;
    // x = 2²⁵⁶ - 1 is above p. Reduced mod p it lands on the curve, so only the range check
    // refuses the id.
    let mut x_too_big = [0xff; 33];
    x_too_big[0] = 0x02;
    let mut x_reduced = [0; 33];
    x_reduced[0] = 0x02;
    x_reduced[28..].copy_from_slice(&[0x01, 0x00, 0x00, 0x03, 0xd0]); // 2²⁵⁶ - 1 - p
    assert!(Point::<Normal, Public, NonZero>::from_bytes(x_reduced).is_some());
    // A real point's x, behind the prefix of an uncompressed key.
    let mut uncompressed_prefix = new_id().0;
    uncompressed_prefix[0] = 0x04;
    [[0; 33], off_curve, x_too_big, uncompressed_prefix].map(DeviceId)
}

/// Keygen encrypts a signer's share to the signer's id, so the id must be a public key. An
/// announcement from an id that isn't a valid public key is refused like any other bad
/// announcement.
#[test]
fn an_id_that_isnt_a_public_key_is_not_acked() {
    let bad = ids_that_arent_public_keys();
    let ports = FakePorts::default();
    for (i, id) in bad.iter().enumerate() {
        // Doesn't wait for an ack before asking for a name, so a name request that slips
        // through would show.
        let impatient = FakeDevice {
            id: *id,
            says_first: vec![
                DeviceSendBody::AnnounceSigner(acme(SIGNER_PROTOCOL_V1)),
                DeviceSendBody::NeedName,
            ],
            says_after_ack: vec![DeviceSendBody::NeedName],
        };
        ports.plug(signer_port(&format!("signer-{i}")), vec![impatient]);
    }
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));

    let changes = poll(&mut manager);
    assert!(changes.is_empty(), "{changes:?}");
    for (i, id) in bad.into_iter().enumerate() {
        assert_eq!(acks(&ports, &format!("signer-{i}")), 0, "{id}");
        assert_eq!(manager.identity_for_device(id), None, "{id}");
    }
}

/// Keygen uses a Frostsnap device's id the same way, so an `Announce` from an id that isn't a valid
/// public key is refused too, even on a port with Frostsnap's USB ids.
#[test]
fn a_frostsnap_announcement_from_an_id_that_isnt_a_public_key_is_ignored() {
    let bad = ids_that_arent_public_keys();
    let ports = FakePorts::default();
    for (i, id) in bad.iter().enumerate() {
        ports.plug(
            frostsnap_port(&format!("frostsnap-{i}")),
            vec![frostsnap(*id)],
        );
    }
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));

    let changes = poll(&mut manager);
    assert!(changes.is_empty(), "{changes:?}");
    for (i, id) in bad.into_iter().enumerate() {
        assert_eq!(acks(&ports, &format!("frostsnap-{i}")), 0, "{id}");
        assert_eq!(manager.identity_for_device(id), None, "{id}");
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

#[test]
fn third_party_gets_no_genuine_challenge() {
    let ports = FakePorts::default();
    let (device, signer_id) = (new_id(), new_id());
    ports.plug(frostsnap_port("frostsnap"), vec![frostsnap(device)]);
    ports.plug(
        signer_port("signer"),
        vec![signer(signer_id, acme(SIGNER_PROTOCOL_V1))],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    let changes = poll(&mut manager);
    let identity = connected(&changes, signer_id).unwrap();
    assert!(!identity.features().genuine_check);

    for id in [device, signer_id] {
        let challenge = genuine_check::CoordinatorMessage::RequestFactoryAttestation {
            challenge: GenuineChallenge([1; 32]),
        };
        manager
            .usb_sender()
            .send(CoordinatorSendMessage::to(id, challenge.into()));
    }
    poll(&mut manager);

    let challenged = |port| {
        ports
            .received(port)
            .iter()
            .any(|body| matches!(body, Some(CoordinatorSendBody::GenuineCheck(_))))
    };
    assert!(challenged("frostsnap"));
    assert!(!challenged("signer"));
}

#[test]
fn upgrade_skips_third_party_port() {
    let firmware_bin = dev_firmware();
    let ports = FakePorts::default();
    let (device, supported, unsupported) = (new_id(), new_id(), new_id());
    ports.plug(frostsnap_port("frostsnap"), vec![frostsnap(device)]);
    ports.plug(
        signer_port("signer"),
        vec![signer(supported, acme(SIGNER_PROTOCOL_V1))],
    );
    // Never acked, so its port is open but carries no device.
    ports.plug(
        signer_port("unsupported-signer"),
        vec![signer(unsupported, acme(SignerProtocolVersion(2)))],
    );
    let mut manager =
        UsbSerialManager::new(Box::new(ports.clone())).with_firmware_bin(firmware_bin);
    poll(&mut manager);
    assert!(manager.usb_sender().chained_signers().is_empty());

    assert_eq!(manager.identity_for_device(unsupported), None);
    let (mut protocol, states) = upgrade(&manager, &[device, supported], &[device], firmware_bin);
    let state = states.last();
    assert_eq!(state.abort, None);
    assert_eq!(state.devices, [device]);
    assert_eq!(state.need_upgrade, [device]);

    // The signer's v1 features lack upgrade_digest_no_sig, which would force the legacy message.
    let messages = protocol.poll();
    assert!(matches!(
        messages.as_slice(),
        [CoordinatorSendMessage {
            message_body: CoordinatorSendBody::Upgrade(
                CoordinatorUpgradeMessage::PrepareUpgrade2 { .. }
            ),
            ..
        }]
    ));
    for message in messages {
        manager.usb_sender().send(message);
    }
    poll(&mut manager);
    assert_eq!(upgrade_messages(&ports, "frostsnap").len(), 1);
    assert!(upgrade_messages(&ports, "signer").is_empty());
    assert!(upgrade_messages(&ports, "unsupported-signer").is_empty());

    assert!(!protocol.process_comms_message(supported, CommsMisc::AckUpgradeMode));
    assert!(protocol.process_comms_message(device, CommsMisc::AckUpgradeMode));
    assert!(matches!(protocol.is_complete(), Some(Completion::Success)));

    let progress: Vec<f32> = manager
        .run_firmware_upgrade()
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(progress.last(), Some(&1.0));
    assert_eq!(
        ports.firmware_bytes("frostsnap"),
        Some(firmware_bin.size() as usize)
    );
    assert_eq!(ports.firmware_bytes("signer"), None);
    assert_eq!(ports.firmware_bytes("unsupported-signer"), None);
}

#[test]
fn upgrade_refuses_when_signer_is_chained() {
    let firmware_bin = dev_firmware();
    let ports = FakePorts::default();
    let (device, signer_id) = (new_id(), new_id());
    ports.plug(
        frostsnap_port("chain"),
        vec![
            frostsnap(device),
            signer(signer_id, acme(SIGNER_PROTOCOL_V1)),
        ],
    );
    let mut manager =
        UsbSerialManager::new(Box::new(ports.clone())).with_firmware_bin(firmware_bin);
    poll(&mut manager);
    assert_eq!(manager.usb_sender().chained_signers(), ["Acme S1"]);

    let (mut protocol, states) = upgrade(&manager, &[device, signer_id], &[device], firmware_bin);
    assert_eq!(states.last().abort.as_deref(), Some(CHAINED));
    assert!(protocol.poll().is_empty());
    assert!(matches!(
        protocol.is_complete(),
        Some(Completion::Abort { .. })
    ));

    match manager.run_firmware_upgrade() {
        Ok(_) => panic!("an upgrade must not stream firmware past a chained signer"),
        Err(e) => assert_eq!(e.to_string(), CHAINED),
    }
    assert!(upgrade_messages(&ports, "chain").is_empty());
    assert_eq!(ports.firmware_bytes("chain"), None);

    name_it(&ports, &mut manager, "chain", signer_id, "Bob");
    assert_eq!(manager.usb_sender().chained_signers(), ["Bob"]);
}

/// A refused signer behind a Frostsnap device would still be sent the image, and Frostsnap
/// firmware waits for every downstream device's ready byte, so the upgrade would hang.
#[test]
fn a_refused_signer_chained_behind_frostsnap_blocks_the_upgrade() {
    let firmware_bin = dev_firmware();
    let ports = FakePorts::default();
    let (device, unsupported, invalid) = (new_id(), new_id(), new_id());
    let not_a_key = ids_that_arent_public_keys()[0];
    let unreadable = SignerAnnouncement {
        maker: "".into(),
        ..acme(SIGNER_PROTOCOL_V1)
    };
    ports.plug(
        frostsnap_port("chain"),
        vec![
            frostsnap(device),
            signer(unsupported, acme(SignerProtocolVersion(2))),
            signer(invalid, unreadable),
            signer(not_a_key, acme(SIGNER_PROTOCOL_V1)),
        ],
    );
    let mut manager =
        UsbSerialManager::new(Box::new(ports.clone())).with_firmware_bin(firmware_bin);
    poll(&mut manager);
    assert_eq!(manager.identity_for_device(unsupported), None);
    assert_eq!(manager.identity_for_device(not_a_key), None);
    assert_eq!(
        manager.usb_sender().chained_signers(),
        ["Acme S1", "Acme S1", "an unsupported signer"]
    );

    let (_protocol, states) = upgrade(&manager, &[device], &[device], firmware_bin);
    assert_eq!(states.last().abort.as_deref(), Some(CHAINED));
    match manager.run_firmware_upgrade() {
        Ok(_) => panic!("an upgrade must not stream firmware past a refused signer"),
        Err(e) => assert_eq!(e.to_string(), CHAINED),
    }
    assert_eq!(ports.firmware_bytes("chain"), None);
}

#[test]
fn a_refused_signer_is_forgotten_when_its_port_goes() {
    let ports = FakePorts::default();
    let (device, unsupported) = (new_id(), new_id());
    let chain = || {
        vec![
            frostsnap(device),
            signer(unsupported, acme(SignerProtocolVersion(2))),
        ]
    };
    ports.plug(frostsnap_port("chain"), chain());
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    assert_eq!(manager.usb_sender().chained_signers(), ["Acme S1"]);

    ports.unplug("chain");
    poll(&mut manager);
    ports.plug(frostsnap_port("chain"), vec![frostsnap(device)]);
    poll(&mut manager);
    assert_eq!(
        manager
            .identity_for_device(device)
            .map(|i| i.is_third_party()),
        Some(false)
    );
    assert!(manager.usb_sender().chained_signers().is_empty());

    // The same again, but the Frostsnap device reports its downstream gone.
    ports.say(
        "chain",
        unsupported,
        DeviceSendBody::AnnounceSigner(acme(SignerProtocolVersion(2))),
    );
    poll(&mut manager);
    assert_eq!(manager.usb_sender().chained_signers(), ["Acme S1"]);
    ports.say("chain", device, DeviceSendBody::DisconnectDownstream);
    poll(&mut manager);
    assert!(manager.usb_sender().chained_signers().is_empty());
}

/// What a port has carried stays on that port's record until the port goes. The same id
/// announcing somewhere else, refused or not, says nothing about what is still behind the
/// Frostsnap device.
#[test]
fn a_chained_signer_stays_on_its_port_record() {
    let ports = FakePorts::default();
    let (device, refused, accepted) = (new_id(), new_id(), new_id());
    ports.plug(
        frostsnap_port("chain"),
        vec![
            frostsnap(device),
            signer(refused, acme(SignerProtocolVersion(2))),
            signer(accepted, acme(SIGNER_PROTOCOL_V1)),
        ],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    assert_eq!(
        manager.usb_sender().chained_signers(),
        ["Acme S1", "Acme S1"]
    );

    ports.plug(
        signer_port("standalone"),
        vec![
            signer(refused, acme(SignerProtocolVersion(2))),
            signer(accepted, acme(SIGNER_PROTOCOL_V1)),
        ],
    );
    poll(&mut manager);
    assert_eq!(
        manager
            .identity_for_device(accepted)
            .map(|i| i.is_third_party()),
        Some(true)
    );
    assert_eq!(
        manager.usb_sender().chained_signers(),
        ["Acme S1", "Acme S1"]
    );
}

/// Only a Frostsnap device has a downstream port, so only its report that the downstream is gone
/// clears the record.
#[test]
fn only_a_frostsnap_device_can_clear_its_port_record() {
    let ports = FakePorts::default();
    let (device, signer_id) = (new_id(), new_id());
    ports.plug(
        frostsnap_port("chain"),
        vec![
            frostsnap(device),
            signer(signer_id, acme(SIGNER_PROTOCOL_V1)),
        ],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    ports.say("chain", signer_id, DeviceSendBody::DisconnectDownstream);
    poll(&mut manager);
    assert_eq!(manager.usb_sender().chained_signers(), ["Acme S1"]);
}

/// A v1 signer has no downstream port, so no device on its port is chained behind the signer. Its
/// report that its downstream is gone is ignored, and the devices after it on the port stay
/// connected. A report from the Frostsnap device still drops every chained signer.
#[test]
fn a_signer_cant_drop_the_devices_after_it() {
    let ports = FakePorts::default();
    let (device, first, second) = (new_id(), new_id(), new_id());
    ports.plug(
        frostsnap_port("chain"),
        vec![
            frostsnap(device),
            signer(first, acme(SIGNER_PROTOCOL_V1)),
            signer(second, acme(SIGNER_PROTOCOL_V1)),
        ],
    );
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);
    assert!(registered(
        &name_it(&ports, &mut manager, "chain", second, "Bob"),
        second
    ));

    ports.say("chain", first, DeviceSendBody::DisconnectDownstream);
    let changes = poll(&mut manager);
    assert!(!disconnected(&changes, second), "{changes:?}");
    assert!(manager.identity_for_device(second).is_some());
    assert!(manager.registered_devices().contains(&second));

    ports.say("chain", device, DeviceSendBody::DisconnectDownstream);
    let changes = poll(&mut manager);
    for gone in [first, second] {
        assert!(disconnected(&changes, gone), "{changes:?}");
        assert_eq!(manager.identity_for_device(gone), None);
    }
    assert!(manager.identity_for_device(device).is_some());
}

/// The check at the start isn't enough: a signer can be chained on while the user confirms.
#[test]
fn upgrade_aborts_when_a_signer_is_chained_during_it() {
    let firmware_bin = dev_firmware();
    let ports = FakePorts::default();
    let (device, signer_id) = (new_id(), new_id());
    ports.plug(frostsnap_port("chain"), vec![frostsnap(device)]);
    let mut manager =
        UsbSerialManager::new(Box::new(ports.clone())).with_firmware_bin(firmware_bin);
    poll(&mut manager);
    let (mut protocol, states) = upgrade(&manager, &[device], &[device], firmware_bin);
    assert_eq!(protocol.poll().len(), 1, "PrepareUpgrade");
    assert_eq!(states.last().abort, None);

    ports.say(
        "chain",
        signer_id,
        DeviceSendBody::AnnounceSigner(acme(SIGNER_PROTOCOL_V1)),
    );
    poll(&mut manager);
    assert!(protocol.poll().is_empty());
    assert_eq!(states.last().abort.as_deref(), Some(CHAINED));
    assert!(matches!(
        protocol.is_complete(),
        Some(Completion::Abort {
            send_cancel_to_all_devices: true
        })
    ));
}

/// Frames waiting when the upgrade starts are left for the next poll. Reading them first could
/// drop a target port, a reset for instance, and report the upgrade done without it.
#[test]
fn upgrade_leaves_waiting_frames_for_the_next_poll() {
    let firmware_bin = dev_firmware();
    let ports = FakePorts::default();
    let (first, second) = (new_id(), new_id());
    ports.plug(frostsnap_port("first"), vec![frostsnap(first)]);
    ports.plug(frostsnap_port("second"), vec![frostsnap(second)]);
    let mut manager =
        UsbSerialManager::new(Box::new(ports.clone())).with_firmware_bin(firmware_bin);
    poll(&mut manager);

    ports.say(
        "second",
        second,
        DeviceSendBody::Misc(CommsMisc::AckUpgradeMode),
    );
    ports.say(
        "second",
        second,
        DeviceSendBody::Debug {
            message: "after the ack".into(),
        },
    );
    ports.reset("second");

    let progress: Vec<f32> = manager
        .run_firmware_upgrade()
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(progress.last(), Some(&1.0));
    for port in ["first", "second"] {
        assert_eq!(
            ports.firmware_bytes(port),
            Some(firmware_bin.size() as usize),
            "{port}"
        );
    }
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

/// A device announcing under many ids can't grow a port's record without bound. The record stops
/// growing, and the port stays blocked.
#[test]
fn a_port_record_stops_growing_but_still_blocks() {
    let ports = FakePorts::default();
    let device = new_id();
    let mut chain = vec![frostsnap(device)];
    chain.extend((0..20).map(|_| signer(new_id(), acme(SignerProtocolVersion(2)))));
    ports.plug(frostsnap_port("chain"), chain);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    for _ in 0..3 {
        poll(&mut manager);
    }
    assert_eq!(manager.usb_sender().chained_signers().len(), 16);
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

/// `SetName` as wire bytes, so the name can be too long for a `DeviceName`. `EncapsV0` is the form a
/// signer must send. The bare form is older Frostsnap firmware's.
fn set_name_bytes(name: &str, encapsulated: bool) -> Vec<u8> {
    const SET_NAME: u32 = 3; // in both DeviceSendBody and WireDeviceSendBody
    const ENCAPS_V0: u32 = 7;
    let set_name = bincode::encode_to_vec((SET_NAME, name), BINCODE_CONFIG).unwrap();
    if encapsulated {
        bincode::encode_to_vec((ENCAPS_V0, set_name), BINCODE_CONFIG).unwrap()
    } else {
        set_name
    }
}

/// Decoding cuts a name too long for a `DeviceName` to fit, and Frostsnap firmware's names keep
/// that cut. A third-party signer's name is checked as it was sent, so a long one is refused rather
/// than registered under a name the signer never gave. A name sent outside `EncapsV0` can't be
/// checked that way, so it's refused as well.
#[test]
fn a_signer_name_too_long_is_refused_not_cut() {
    let ports = FakePorts::default();
    let (signer_id, device) = (new_id(), new_id());
    ports.plug(
        signer_port("signer"),
        vec![signer(signer_id, acme(SIGNER_PROTOCOL_V1))],
    );
    ports.plug(frostsnap_port("frostsnap"), vec![frostsnap(device)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    let set_bob = WireDeviceSendBody::from(DeviceSendBody::SetName { name: bob() });
    assert_eq!(
        set_name_bytes("Bob", true),
        bincode::encode_to_vec(set_bob, BINCODE_CONFIG).unwrap()
    );

    for (name, encapsulated) in [
        ("Vault Master 3000", true),
        ("Vault Master 3000", false),
        ("Bob", false),
    ] {
        ports.say_bytes("signer", signer_id, &set_name_bytes(name, encapsulated));
        let changes = poll(&mut manager);
        assert!(
            !name_change(&changes, signer_id),
            "{name:?}, encapsulated {encapsulated}: {changes:?}"
        );
    }
    assert!(registered(
        &name_it(&ports, &mut manager, "signer", signer_id, "Bob"),
        signer_id
    ));

    ports.say_bytes(
        "frostsnap",
        device,
        &set_name_bytes("Vault Master 3000", true),
    );
    let changes = poll(&mut manager);
    assert!(
        changes.iter().any(|c| matches!(
            c,
            DeviceChange::NameChange { id, name } if *id == device && name == "Vault Master 3"
        )),
        "{changes:?}"
    );
}

/// A message for every device waits in the queue like any other. If the port's only Frostsnap
/// device announces again as a third-party signer meanwhile, what only Frostsnap firmware may be
/// sent mustn't go out to the signer. The rest still goes.
#[test]
fn a_reannouncement_drops_queued_frostsnap_only_messages_for_every_device() {
    let ports = FakePorts::default();
    let id = new_id();
    ports.plug(frostsnap_port("port"), vec![frostsnap(id)]);
    let mut manager = UsbSerialManager::new(Box::new(ports.clone()));
    poll(&mut manager);

    let sender = manager.usb_sender();
    // The message for the device goes out first and holds the rest in the queue.
    sender.send(CoordinatorSendMessage::to(id, CoordinatorSendBody::Cancel));
    let prepare = CoordinatorSendBody::Upgrade(CoordinatorUpgradeMessage::PrepareUpgrade2 {
        size: 1,
        firmware_digest: DEV_DIGEST,
    });
    for body in [prepare, challenge(), CoordinatorSendBody::Cancel] {
        sender.send(CoordinatorSendMessage {
            target_destinations: Destination::All,
            message_body: body,
        });
    }
    manager.poll_ports();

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

    let received = ports.received("port");
    assert!(
        !received
            .iter()
            .flatten()
            .any(CoordinatorSendBody::is_frostsnap_only),
        "{received:?}"
    );
    let cancels = received
        .iter()
        .filter(|body| matches!(body, Some(CoordinatorSendBody::Cancel)))
        .count();
    assert_eq!(cancels, 2, "{received:?}");
}
