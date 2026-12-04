// USB CDC vid and pid
const USB_VID: u16 = 12346;
const USB_PID: u16 = 4097;

use crate::firmware::{FirmwareVersion, ValidatedFirmwareBin};
use crate::firmware_upgrade::chained_signer_reason;
use crate::signer_identity::SignerIdentity;
use crate::PortOpenError;
use crate::{FramedSerialPort, PortDesc, Serial};
use anyhow::anyhow;
use frostsnap_comms::genuine_check;
use frostsnap_comms::signer_protocol::{
    name_as_sent, validate_signer_name, SignerAnnouncement, SUPPORTED_SIGNER_PROTOCOLS,
};
use frostsnap_comms::DeviceName;
use frostsnap_comms::{CommsMisc, Downstream, ReceiveSerial};
use frostsnap_comms::{
    CoordinatorSendBody, CoordinatorUpgradeMessage, Destination, DeviceSendBody, Sha256Digest,
    FIRMWARE_NEXT_CHUNK_READY_SIGNAL, FIRMWARE_UPGRADE_CHUNK_LEN,
};
use frostsnap_comms::{CoordinatorSendMessage, MAGIC_BYTES_PERIOD};
use frostsnap_core::message::DeviceToCoordinatorMessage;
use frostsnap_core::schnorr_fun::fun::{
    marker::{NonZero, Normal, Public},
    Point,
};
use frostsnap_core::{DeviceId, Gist};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{event, span, Level};

/// Manages the communication between coordinator and USB serial device ports given Some `S` serial
/// system API.
pub struct UsbSerialManager {
    serial_impl: Box<dyn Serial>,
    /// Ports that pass [`is_signer_port`]
    connected: HashSet<String>,
    /// Initial state
    pending: HashSet<String>,
    /// After opening port and awaiting magic bytes
    awaiting_magic: HashMap<String, AwaitingMagic>,
    /// Read magic magic bytes
    ready: HashMap<String, FramedSerialPort>,
    /// ports that seems to be busy
    ignored: HashSet<String>,
    /// When each busy port is next tried
    busy_retry_at: HashMap<String, std::time::Instant>,
    /// Devices who Announce'd, mappings to port serial numbers
    device_ports: HashMap<DeviceId, DevicePort>,
    /// Reverse lookup from ports to devices (daisy chaining)
    reverse_device_ports: HashMap<String, Vec<DeviceId>>,
    /// Devices we sent registration ACK to
    registered_devices: BTreeSet<DeviceId>,
    /// Device labels
    device_names: HashMap<DeviceId, String>,
    /// Messages to devices waiting to be sent
    port_outbox: std::sync::mpsc::Receiver<CoordinatorSendMessage>,
    /// sometimes we need to put things in the outbox internally
    outbox_sender: std::sync::mpsc::Sender<CoordinatorSendMessage>,
    /// The firmware binary provided to devices who are doing an upgrade
    firmware_bin: Option<ValidatedFirmwareBin>,
    usb_enabled: Arc<AtomicBool>,
    /// What [`Self::chained_signers`] said at the end of the last poll, for [`UsbSender`].
    chained_signers: Arc<std::sync::Mutex<Vec<String>>>,
    /// Every `AnnounceSigner` each port has carried, refused or not, by id. A refused signer is
    /// still on the wire, so a firmware upgrade has to know about it. A port's record is kept
    /// until the port goes, or a Frostsnap device on it reports its downstream gone: nothing
    /// said on another port shows what is behind this one.
    ports_with_signers: HashMap<String, BTreeMap<DeviceId, SignerAnnouncement>>,
    /// Connected ports with Frostsnap's USB ids. Only these can carry Frostsnap firmware; the
    /// others were opened for their product string.
    frostsnap_id_ports: HashSet<String>,
}

pub struct DevicePort {
    port: String,
    identity: SignerIdentity,
    /// The name the device gave with `SetName` on this connection, if it has.
    given_name: Option<String>,
}

/// Whether a port might carry a signer: Frostsnap's USB ids, or a product string that names the
/// signer protocol exactly. Nothing else is ever opened.
pub fn is_signer_port(desc: &PortDesc) -> bool {
    has_frostsnap_usb_id(desc)
        || desc.product.as_deref() == Some(frostsnap_comms::signer_protocol::SIGNER_USB_PRODUCT)
}

fn has_frostsnap_usb_id(desc: &PortDesc) -> bool {
    (desc.vid, desc.pid) == (USB_VID, USB_PID)
}

/// Why a signer's announcement is left unacked, if it is: its id isn't a public key, it breaks the
/// field rules, or it names a protocol version this app doesn't speak. An unsupported signer must
/// never reach Ready or be sent requests it might misread.
fn announcement_rejection(from: DeviceId, announcement: &SignerAnnouncement) -> Option<String> {
    if !is_public_key(from) {
        return Some("id is not a valid public key".into());
    }
    if let Err(e) = announcement.validate() {
        return Some(e.to_string());
    }
    (!SUPPORTED_SIGNER_PROTOCOLS.contains(&announcement.protocol))
        .then(|| format!("protocol {} is not supported", announcement.protocol))
}

/// Whether `id` is a compressed public key, as a device id must be. Keygen encrypts a device's
/// share to its id and checks its certificate against the id, and `DeviceId::pubkey` turns an id
/// that isn't a point into a stand-in key.
fn is_public_key(id: DeviceId) -> bool {
    Point::<Normal, Public, NonZero>::from_bytes(id.0).is_some()
}

const COORDINATOR_MAGIC_BYTES_PERDIOD: std::time::Duration =
    std::time::Duration::from_millis(MAGIC_BYTES_PERIOD);

/// The most signers one port's record keeps. A device announcing under many ids can't grow it
/// further, and a port with any recorded signer blocks firmware upgrades anyway.
const PORT_SIGNER_RECORD_LIMIT: usize = 16;

/// How often a port held by another process is retried. Every poll would mean a failed open per
/// poll for as long as the other process holds it.
pub const BUSY_PORT_RETRY_PERIOD: std::time::Duration = std::time::Duration::from_secs(2);

struct AwaitingMagic {
    port: FramedSerialPort,
    last_wrote_magic_bytes: Option<std::time::Instant>,
}

impl UsbSerialManager {
    /// Returns self and a `UsbSender` which can be used to queue messages
    pub fn new(serial_impl: Box<dyn Serial>) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            serial_impl,
            connected: Default::default(),
            pending: Default::default(),
            awaiting_magic: Default::default(),
            ready: Default::default(),
            ignored: Default::default(),
            busy_retry_at: Default::default(),
            device_ports: Default::default(),
            reverse_device_ports: Default::default(),
            registered_devices: Default::default(),
            device_names: Default::default(),
            port_outbox: receiver,
            outbox_sender: sender,
            firmware_bin: None,
            usb_enabled: Arc::new(AtomicBool::new(true)),
            chained_signers: Default::default(),
            ports_with_signers: Default::default(),
            frostsnap_id_ports: Default::default(),
        }
    }

    pub fn with_firmware_bin(mut self, firmware_bin: ValidatedFirmwareBin) -> Self {
        self.firmware_bin = Some(firmware_bin);
        self
    }

    pub fn usb_sender(&self) -> UsbSender {
        UsbSender {
            sender: self.outbox_sender.clone(),
            usb_enabled: self.usb_enabled.clone(),
            chained_signers: self.chained_signers.clone(),
        }
    }

    fn disconnect(&mut self, port: &str, changes: &mut Vec<DeviceChange>) {
        event!(Level::INFO, port = port, "disconnecting port");
        self.connected.remove(port);
        self.pending.remove(port);
        self.awaiting_magic.remove(port);
        self.ready.remove(port);
        self.ignored.remove(port);
        self.busy_retry_at.remove(port);
        self.ports_with_signers.remove(port);
        if let Some(device_ids) = self.reverse_device_ports.remove(port) {
            for device_id in device_ids {
                if self.device_ports.remove(&device_id).is_some() {
                    changes.push(DeviceChange::Disconnected { id: device_id });
                }
                self.registered_devices.remove(&device_id);
                event!(
                    Level::DEBUG,
                    port = port,
                    device_id = device_id.to_string(),
                    "removing device because of disconnected port"
                )
            }
        }
    }

    pub fn active_ports(&self) -> HashSet<String> {
        self.registered_devices
            .iter()
            .filter_map(|device_id| {
                self.device_ports
                    .get(device_id)
                    .map(|device_port| &device_port.port)
            })
            .cloned()
            .collect::<HashSet<_>>()
    }

    pub fn poll_ports(&mut self) -> Vec<DeviceChange> {
        let span = span!(Level::DEBUG, "poll_ports");
        let _enter = span.enter();
        let mut device_changes = vec![];

        // Disabled USB looks like every port was unplugged so the ports get closed and another
        // process on this host can open them.
        let ports_now: Vec<PortDesc> = if self.usb_enabled.load(Ordering::Relaxed) {
            self.serial_impl
                .available_ports()
                .into_iter()
                .filter(is_signer_port)
                .collect()
        } else {
            vec![]
        };
        self.frostsnap_id_ports = ports_now
            .iter()
            .filter(|desc| has_frostsnap_usb_id(desc))
            .map(|desc| desc.id.clone())
            .collect();
        let connected_now: HashSet<String> = ports_now.into_iter().map(|desc| desc.id).collect();

        let newly_connected_ports = connected_now
            .difference(&self.connected)
            .cloned()
            .collect::<Vec<_>>();
        for port in newly_connected_ports {
            event!(Level::INFO, port = port, "USB port connected");
            self.connected.insert(port.clone());
            self.pending.insert(port.clone());
        }

        let disconnected_ports = self
            .connected
            .difference(&connected_now)
            .cloned()
            .collect::<Vec<_>>();
        for port in disconnected_ports {
            event!(
                Level::DEBUG,
                port = port.to_string(),
                "USB port disconnected"
            );
            self.disconnect(&port, &mut device_changes);
        }

        let now = std::time::Instant::now();
        let busy_ports_due = self
            .busy_retry_at
            .iter()
            .filter(|(_, retry_at)| **retry_at <= now)
            .map(|(port, _)| port.clone())
            .collect::<Vec<_>>();
        for port in busy_ports_due {
            self.busy_retry_at.remove(&port);
            self.pending.insert(port);
        }

        for port_name in self.pending.drain().collect::<Vec<_>>() {
            let device_port = self
                .serial_impl
                .open_device_port(&port_name, frostsnap_comms::BAUDRATE)
                .map(FramedSerialPort::new);
            match device_port {
                Err(e) => match e {
                    PortOpenError::DeviceBusy => {
                        if !self.ignored.contains(&port_name) {
                            event!(
                                Level::ERROR,
                                port = port_name,
                                "Could not open port because it's being used by another process"
                            );
                            self.ignored.insert(port_name.clone());
                        }
                        self.busy_retry_at.insert(
                            port_name,
                            std::time::Instant::now() + BUSY_PORT_RETRY_PERIOD,
                        );
                    }
                    PortOpenError::PermissionDenied => {
                        if !self.ignored.contains(&port_name) {
                            event!(
                                Level::WARN,
                                port = port_name,
                                "Could not open port: permission denied, retrying (udev rules may not be installed)"
                            );
                            self.ignored.insert(port_name.clone());
                        }
                        // Always retry — the port often appears before udev has
                        // finished applying permission rules.
                        self.pending.insert(port_name);
                    }
                    PortOpenError::Other(e) => {
                        event!(
                            Level::ERROR,
                            port = port_name,
                            error = e.to_string(),
                            "Failed to open port"
                        );
                        self.pending.insert(port_name);
                    }
                },
                Ok(device_port) => {
                    event!(Level::DEBUG, port = port_name, "Opened port");
                    self.awaiting_magic.insert(
                        port_name.clone(),
                        AwaitingMagic {
                            port: device_port,
                            last_wrote_magic_bytes: None,
                        },
                    );
                }
            }
        }

        for (port_name, mut awaiting_magic) in self.awaiting_magic.drain().collect::<Vec<_>>() {
            let device_port = &mut awaiting_magic.port;
            match device_port.read_for_magic_bytes() {
                Ok(Some(supported_features)) => {
                    event!(Level::DEBUG, port = port_name, "Read magic bytes");
                    device_port.set_conch_enabled(supported_features.conch_enabled);
                    self.ready.insert(port_name, awaiting_magic.port);
                }
                Ok(None) => {
                    let time_since_last_wrote_magic = awaiting_magic
                        .last_wrote_magic_bytes
                        .as_ref()
                        .map(std::time::Instant::elapsed)
                        .unwrap_or(std::time::Duration::MAX);

                    if time_since_last_wrote_magic < COORDINATOR_MAGIC_BYTES_PERDIOD {
                        self.awaiting_magic.insert(port_name, awaiting_magic);
                        continue;
                    }

                    match device_port.write_magic_bytes() {
                        Ok(_) => {
                            event!(Level::DEBUG, port = port_name, "Wrote magic bytes");
                            awaiting_magic.last_wrote_magic_bytes = Some(std::time::Instant::now());
                            // we still need to read them so go again
                            self.awaiting_magic.insert(port_name, awaiting_magic);
                        }
                        Err(e) => {
                            event!(
                                Level::ERROR,
                                port = port_name,
                                e = e.to_string(),
                                "Failed to write magic bytes"
                            );
                            self.disconnect(&port_name, &mut device_changes);
                        }
                    }
                }
                Err(e) => {
                    event!(
                        Level::DEBUG,
                        port = port_name,
                        e = e.to_string(),
                        "failed to read magic bytes"
                    );
                    self.disconnect(&port_name, &mut device_changes);
                }
            }
        }

        // Read one frame from each ready port
        for port_name in self.ready.keys().cloned().collect::<Vec<_>>() {
            self.read_frame(&port_name, &mut device_changes);
        }

        for (device_id, device_port) in &self.device_ports {
            if self.registered_devices.contains(device_id) {
                continue;
            }
            let accepted_name = self.device_names.get(device_id);
            // A third-party signer is registered only once the app has accepted the name it gave
            // on this connection. One kept from an earlier connection may be stale: the signer
            // could have been erased and reset under the same id, or renamed.
            if device_port.identity.is_third_party()
                && (device_port.given_name.is_none()
                    || device_port.given_name.as_ref() != accepted_name)
            {
                continue;
            }

            if let Some(device_label) = accepted_name {
                event!(
                    Level::INFO,
                    device_id = device_id.to_string(),
                    "Registered device"
                );
                self.registered_devices.insert(*device_id);
                device_changes.push(DeviceChange::Registered {
                    id: *device_id,
                    name: device_label.to_string(),
                });
            }
        }

        while let Ok(mut send) = self.port_outbox.try_recv() {
            let mut ports_to_send_on = HashSet::new();
            let frostsnap_only = send.message_body.is_frostsnap_only();
            let reachable = |device_port: &DevicePort| {
                !frostsnap_only || !device_port.identity.is_third_party()
            };
            let wire_destinations = match &mut send.target_destinations {
                Destination::All => {
                    ports_to_send_on.extend(
                        self.device_ports
                            .values()
                            .filter(|device_port| reachable(device_port))
                            .map(|device_port| &device_port.port)
                            .cloned(),
                    );
                    Destination::All
                }
                Destination::Particular(devices) => {
                    // You might be wondering why we bother to narrow down the wire destinations to
                    // those devices that are actually available. There is no good reason for this
                    // atm but it used to be necessary and it's nice to have only the devices that
                    // were actually visible to the coordinator on a particular port receive
                    // messages for sanity.
                    let mut destinations_available_now = BTreeSet::default();
                    devices.retain(|destination| match self.device_ports.get(destination) {
                        Some(device_port) if reachable(device_port) => {
                            ports_to_send_on.insert(device_port.port.clone());
                            destinations_available_now.insert(*destination);
                            false
                        }
                        _ => true,
                    });

                    if !devices.is_empty() {
                        event!(
                            Level::DEBUG,
                            kind = send.gist(),
                            "message not sent to all intended recipients"
                        );
                    }

                    Destination::Particular(destinations_available_now)
                }
            };

            let mut message = send.clone();
            message.target_destinations = wire_destinations;
            let dest_span = tracing::span!(
                Level::DEBUG,
                "",
                destinations = message.target_destinations.gist()
            );
            let _dest_enter = dest_span.enter();

            let gist = message.gist();

            for port_name in ports_to_send_on {
                let span =
                    tracing::span!(Level::INFO, "send on port", port = port_name, gist = gist);
                let _enter = span.enter();
                let port = match self.ready.get_mut(&port_name) {
                    Some(port) => port,
                    None => {
                        event!(
                            Level::DEBUG,
                            "not sending message because port was disconnected"
                        );
                        continue;
                    }
                };
                event!(Level::DEBUG, message = message.gist(), "queueing message");
                port.queue_send(message.clone().into());
            }
        }

        // poll the ports to send any messages we just queued (or queued from earlier!).
        // This is a separate step since we only send messages if we have the conch.
        let frostsnap_ports = self.frostsnap_ports();
        for port_name in self.ready.keys().cloned().collect::<Vec<_>>() {
            let port = self.ready.get_mut(&port_name).expect("must exist");
            // Checked again as messages go out, not only as they're queued: a message for every
            // device stays queued when the port's last Frostsnap device goes or announces again
            // as a third-party signer.
            if !frostsnap_ports.contains(&port_name) {
                port.unqueue_frostsnap_only();
            }
            match port.poll_send() {
                Err(e) => {
                    event!(
                        Level::ERROR,
                        port = port_name,
                        error = e.to_string(),
                        "Failed to poll sending",
                    );
                    self.disconnect(&port_name, &mut device_changes);
                }
                Ok(_) => { /* nothing to do */ }
            }
        }

        *self.chained_signers.lock().unwrap() = self.chained_signers();
        device_changes
    }

    /// Reads and handles one frame from `port_name`, if one is waiting.
    fn read_frame(&mut self, port_name: &str, device_changes: &mut Vec<DeviceChange>) {
        let Some(device_port) = self.ready.get_mut(port_name) else {
            return;
        };
        let frame = match device_port.try_read_message() {
            Err(e) => {
                event!(
                    Level::ERROR,
                    port = port_name,
                    error = e.to_string(),
                    "failed to read message from port"
                );
                self.disconnect(port_name, device_changes);
                return;
            }
            Ok(None) => return,
            Ok(Some(frame)) => frame,
        };
        self.handle_frame(port_name, frame, device_changes);
    }

    fn handle_frame(
        &mut self,
        port_name: &str,
        frame: ReceiveSerial<Downstream>,
        device_changes: &mut Vec<DeviceChange>,
    ) {
        match frame {
            ReceiveSerial::MagicBytes(_) => {
                event!(Level::ERROR, port = port_name, "Unexpected magic bytes");
                self.disconnect(port_name, device_changes);
            }
            ReceiveSerial::Message(message) => {
                let sent_name = name_as_sent(&message.body);
                match message.body.decode() {
                    Err(e) => {
                        event!(
                            Level::WARN,
                            from = message.from.to_string(),
                            error = e.to_string(),
                            "failed to decode encapsulated message - ignoring"
                        );
                    }
                    Ok(decoded) => {
                        event!(
                            Level::DEBUG,
                            from = message.from.to_string(),
                            port = port_name,
                            gist = decoded.gist(),
                            "decoded message"
                        );

                        // A frame is only believed from a device announced on the port it arrived
                        // on, or one device could answer for another and a signer the app
                        // refused could name itself. An announcement starts a connection, and
                        // Debug only reaches the log, so those two are taken from anyone.
                        let speaks_for_itself = self
                            .device_ports
                            .get(&message.from)
                            .is_some_and(|device_port| device_port.port == port_name);
                        let from_anyone = matches!(
                            decoded,
                            DeviceSendBody::Announce { .. }
                                | DeviceSendBody::AnnounceSigner(_)
                                | DeviceSendBody::Debug { .. }
                        );
                        if !speaks_for_itself && !from_anyone {
                            event!(
                                Level::WARN,
                                from = message.from.to_string(),
                                port = port_name,
                                gist = decoded.gist(),
                                "dropping a message from a device not announced on this port"
                            );
                            return;
                        }

                        match decoded {
                            DeviceSendBody::NeedName => {
                                if let Some(device_port) = self.device_ports.get(&message.from) {
                                    if device_port.identity.is_third_party() {
                                        // A signer asks for a name only at the start of a
                                        // connection. Once it has given one, the manager, the
                                        // app's device list and its protocols all hold it, so a
                                        // NeedName now is ignored rather than undoing it in one
                                        // place.
                                        if device_port.given_name.is_some()
                                            || self.registered_devices.contains(&message.from)
                                        {
                                            event!(
                                                Level::WARN,
                                                from = message.from.to_string(),
                                                "ignoring NeedName from a signer that has a name"
                                            );
                                            return;
                                        }
                                        // Whatever it was called on an earlier connection, it has
                                        // no name now.
                                        self.device_names.remove(&message.from);
                                    }
                                    device_changes
                                        .push(DeviceChange::NeedsName { id: message.from })
                                }
                            }
                            DeviceSendBody::DisconnectDownstream => {
                                // This relies on v1: a third-party signer has no downstream
                                // port, so nothing on this port is behind one, and its report
                                // is ignored. Every signer on the port was behind the Frostsnap
                                // device that reports its downstream gone, and the whole record
                                // goes. A version that gives signers a downstream port must
                                // revisit this. It is how unplugging a chained signer, as a
                                // refused upgrade asks, shows up.
                                let from_frostsnap =
                                    self.device_ports.get(&message.from).is_some_and(
                                        |device_port| !device_port.identity.is_third_party(),
                                    );
                                if !from_frostsnap {
                                    event!(
                                        Level::WARN,
                                        from = message.from.to_string(),
                                        port = port_name,
                                        "ignoring DisconnectDownstream from a third-party signer"
                                    );
                                    return;
                                }
                                self.ports_with_signers.remove(port_name);
                                if let Some(device_list) =
                                    self.reverse_device_ports.get_mut(port_name)
                                {
                                    if let Some((i, _)) = device_list
                                        .iter()
                                        .enumerate()
                                        .find(|(_, device_id)| **device_id == message.from)
                                    {
                                        let index_of_disconnection = i + 1;
                                        while device_list.len() > index_of_disconnection {
                                            let device_id = device_list.pop().unwrap();
                                            self.device_ports.remove(&device_id);
                                            self.registered_devices.remove(&device_id);
                                            device_changes
                                                .push(DeviceChange::Disconnected { id: device_id });
                                        }
                                    }
                                }
                            }
                            DeviceSendBody::SetName { name } => {
                                let name_string = name.to_string();
                                let existing_name = self.device_names.get(&message.from);
                                let Some(device_port) = self.device_ports.get_mut(&message.from)
                                else {
                                    return;
                                };
                                // A third-party signer's name is shown beside what it announced
                                // and in messages to the user, so it follows the same rule.
                                // Decoding cut it to fit, so it's checked as the signer sent it:
                                // a name too long is refused, not registered cut.
                                if device_port.identity.is_third_party() {
                                    let checked = match &sent_name {
                                        Some(sent) => {
                                            validate_signer_name(sent).map_err(|e| e.to_string())
                                        }
                                        None => Err("it wasn't sent as EncapsV0".to_string()),
                                    };
                                    if let Err(error) = checked {
                                        event!(
                                            Level::WARN,
                                            from = message.from.to_string(),
                                            error,
                                            "ignoring a signer's name that can't be shown"
                                        );
                                        return;
                                    }
                                }
                                device_port.given_name = Some(name_string.clone());
                                if existing_name != Some(&name_string) {
                                    device_changes.push(DeviceChange::NameChange {
                                        id: message.from,
                                        name: name_string,
                                    });
                                }
                            }
                            DeviceSendBody::Announce { firmware_digest } => {
                                let rejection = if !self.frostsnap_id_ports.contains(port_name) {
                                    Some("the port doesn't have Frostsnap's USB ids")
                                } else if !is_public_key(message.from) {
                                    Some("id is not a valid public key")
                                } else {
                                    None
                                };
                                if let Some(reason) = rejection {
                                    event!(
                                        Level::WARN,
                                        port = port_name,
                                        from = message.from.to_string(),
                                        reason,
                                        "ignoring a Frostsnap announcement"
                                    );
                                    self.forget_device_on(port_name, message.from, device_changes);
                                    return;
                                }
                                self.handle_announce(
                                    port_name,
                                    message.from,
                                    SignerIdentity::Frostsnap(FirmwareVersion::new(
                                        firmware_digest,
                                    )),
                                    device_changes,
                                );
                            }
                            DeviceSendBody::Debug { message: _ } => {
                                // XXX: We don't need to debug log this because we already debug log the gist of every message
                                // event!(
                                //     Level::DEBUG,
                                //     port = port_name,
                                //     from = message.from.to_string(),
                                //     name = self
                                //         .device_names
                                //         .get(&message.from)
                                //         .cloned()
                                //         .unwrap_or("<unknown>".into()),
                                //     dbg_message
                                // );
                            }
                            DeviceSendBody::Core(core_msg) => {
                                device_changes.push(DeviceChange::AppMessage(AppMessage {
                                    from: message.from,
                                    body: AppMessageBody::Core(Box::new(core_msg)),
                                }));
                            }
                            DeviceSendBody::_LegacyAckUpgradeMode => {
                                device_changes.push(DeviceChange::AppMessage(AppMessage {
                                    from: message.from,
                                    body: AppMessageBody::Misc(CommsMisc::AckUpgradeMode),
                                }))
                            }
                            DeviceSendBody::Misc(inner) => {
                                device_changes.push(DeviceChange::AppMessage(AppMessage {
                                    from: message.from,
                                    body: AppMessageBody::Misc(inner),
                                }))
                            }
                            DeviceSendBody::_LegacySignedChallenge { .. } => {}
                            DeviceSendBody::GenuineCheck(genuine) => {
                                device_changes.push(DeviceChange::GenuineCheck {
                                    from: message.from,
                                    message: genuine,
                                })
                            }
                            DeviceSendBody::AnnounceSigner(announcement) => {
                                let record = self
                                    .ports_with_signers
                                    .entry(port_name.to_string())
                                    .or_default();
                                // Full already means the port is blocked, so nothing is lost by
                                // not growing it further.
                                if record.len() < PORT_SIGNER_RECORD_LIMIT
                                    || record.contains_key(&message.from)
                                {
                                    record.insert(message.from, announcement.clone());
                                }
                                match announcement_rejection(message.from, &announcement) {
                                    None => self.handle_announce(
                                        port_name,
                                        message.from,
                                        SignerIdentity::ThirdParty(announcement),
                                        device_changes,
                                    ),
                                    // Not acked, so the signer stays out and its own timeout
                                    // tells its user to update the app. An announcement
                                    // starts a new connection, so whatever this id had
                                    // registered before goes.
                                    Some(reason) => {
                                        event!(
                                            Level::WARN,
                                            port = port_name,
                                            from = message.from.to_string(),
                                            reason,
                                            "ignoring a signer announcement"
                                        );
                                        self.forget_device_on(
                                            port_name,
                                            message.from,
                                            device_changes,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ReceiveSerial::Reset => {
                event!(Level::DEBUG, port = port_name, "Read reset downstream!");
                self.disconnect(port_name, device_changes);
            }
            _ => { /* unused */ }
        }
    }

    fn handle_announce(
        &mut self,
        port_name: &str,
        from: DeviceId,
        identity: SignerIdentity,
        device_changes: &mut Vec<DeviceChange>,
    ) {
        // A device announces once per handshake, so this is a new connection even under a known
        // id: whatever the old connection proved, this one has to prove again.
        if let Some(old_port) = self.device_ports.insert(
            from,
            DevicePort {
                port: port_name.to_string(),
                identity: identity.clone(),
                given_name: None,
            },
        ) {
            if let Some(port) = self.ready.get_mut(&old_port.port) {
                port.unqueue_for(from);
            }
            self.reverse_device_ports
                .entry(old_port.port)
                .or_default()
                .retain(|device_id| *device_id != from);
            self.registered_devices.remove(&from);
            device_changes.push(DeviceChange::Disconnected { id: from });
        }
        device_changes.push(DeviceChange::Connected {
            id: from,
            identity,
            latest_firmware_digest: self.firmware_bin.map(|firmware_bin| firmware_bin.digest()),
        });

        self.outbox_sender
            .send(CoordinatorSendMessage::to(
                from,
                CoordinatorSendBody::AnnounceAck,
            ))
            .unwrap();

        self.reverse_device_ports
            .entry(port_name.to_string())
            .or_default()
            .push(from);

        event!(
            Level::DEBUG,
            port = port_name,
            id = from.to_string(),
            "Announced!"
        );
    }

    /// Drops `id`'s registration on `port`, as a disconnect of the port would. A registration on
    /// another port is left alone: anything can claim an id.
    fn forget_device_on(&mut self, port: &str, id: DeviceId, changes: &mut Vec<DeviceChange>) {
        if self
            .device_ports
            .get(&id)
            .is_none_or(|device_port| device_port.port != port)
        {
            return;
        }
        self.device_ports.remove(&id);
        if let Some(ready) = self.ready.get_mut(port) {
            ready.unqueue_for(id);
        }
        if let Some(ids) = self.reverse_device_ports.get_mut(port) {
            ids.retain(|device_id| *device_id != id);
        }
        self.registered_devices.remove(&id);
        changes.push(DeviceChange::Disconnected { id });
    }

    pub fn registered_devices(&self) -> &BTreeSet<DeviceId> {
        &self.registered_devices
    }

    pub fn accept_device_name(&mut self, id: DeviceId, name: String) {
        self.device_names.insert(id, name);
    }

    pub fn serial_impl(&self) -> &dyn Serial {
        &*self.serial_impl
    }

    pub fn serial_impl_mut(&mut self) -> &mut dyn Serial {
        &mut *self.serial_impl
    }

    pub fn devices_by_ports(&self) -> &HashMap<String, Vec<DeviceId>> {
        &self.reverse_device_ports
    }

    /// What the device announced itself as.
    pub fn identity_for_device(&self, device_id: DeviceId) -> Option<SignerIdentity> {
        self.device_ports
            .get(&device_id)
            .map(|device_port| device_port.identity.clone())
    }

    /// Ports with a Frostsnap device on them. Only these take part in firmware upgrades.
    fn frostsnap_ports(&self) -> HashSet<String> {
        self.device_ports
            .values()
            .filter(|device_port| !device_port.identity.is_third_party())
            .map(|device_port| device_port.port.clone())
            .collect()
    }

    /// Names of the signers, registered or refused, that share a port with a Frostsnap device. An
    /// upgrade would stream firmware through the chain to them, so it can't go ahead while they
    /// are there.
    pub fn chained_signers(&self) -> Vec<String> {
        let frostsnap_ports = self.frostsnap_ports();
        let mut chained: Vec<String> = self
            .ports_with_signers
            .iter()
            .filter(|(port, _)| frostsnap_ports.contains(*port))
            .flat_map(|(_, signers)| signers)
            .map(|(id, announcement)| self.signer_label(*id, announcement))
            .collect();
        chained.sort();
        chained
    }

    /// What to call a signer to the user: its name once registered, else what it announced if
    /// that can be shown.
    fn signer_label(&self, id: DeviceId, announcement: &SignerAnnouncement) -> String {
        let name = self
            .registered_devices
            .contains(&id)
            .then(|| self.device_names.get(&id))
            .flatten();
        match (name, announcement.validate()) {
            (Some(name), _) => name.clone(),
            (None, Ok(())) => format!("{} {}", announcement.maker, announcement.model),
            (None, Err(_)) => "an unsupported signer".to_string(),
        }
    }

    pub fn upgrade_bin(&self) -> Option<ValidatedFirmwareBin> {
        self.firmware_bin
    }

    pub fn run_firmware_upgrade(
        &mut self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<f32>> + '_> {
        let firmware_bin = self.firmware_bin.ok_or(anyhow!(
            "App wasn't compiled with BUNDLE_FIRMWARE=1 so it can't do firmware upgrades"
        ))?;
        // Checked again here: a signer could have been chained on since the upgrade was confirmed.
        if let Some(name) = self.chained_signers().first() {
            return Err(anyhow!(chained_signer_reason(name)));
        }
        let frostsnap_ports = self.frostsnap_ports();
        let ports = self
            .ready
            .iter_mut()
            .filter(|(port, _)| frostsnap_ports.contains(*port))
            .collect::<Vec<_>>();
        let n_chunks = firmware_bin.size().div_ceil(FIRMWARE_UPGRADE_CHUNK_LEN);
        let total_chunks = n_chunks * ports.len() as u32;

        let mut iters = vec![];

        for (port_index, (port, io)) in ports.into_iter().enumerate() {
            let res = io.raw_send(ReceiveSerial::Message(CoordinatorSendMessage {
                target_destinations: Destination::All,
                message_body: CoordinatorSendBody::Upgrade(
                    CoordinatorUpgradeMessage::EnterUpgradeMode,
                )
                .into(),
            }));

            // give some time for devices to forward things and enter upgrade mode
            std::thread::sleep(Duration::from_millis(100));

            if let Err(e) = res {
                event!(
                    Level::ERROR,
                    port = port,
                    error = e.to_string(),
                    "unable to send firmware upgrade initialiazation message"
                );
                continue;
            }

            io.wait_for_conch()?;

            event!(Level::INFO, port = port, "starting writing firmware");
            let mut chunks = firmware_bin
                .as_bytes()
                .chunks(FIRMWARE_UPGRADE_CHUNK_LEN as usize)
                .enumerate();

            iters.push(core::iter::from_fn(move || {
                let (i, chunk) = chunks.next()?;
                if let Err(e) = io.raw_write(chunk) {
                    event!(
                        Level::ERROR,
                        port = port,
                        error = e.to_string(),
                        "writing firmware failed"
                    );
                    return Some(Err(e.into()));
                }
                let mut byte = [0u8; 1];

                match io.raw_read(&mut byte[..]) {
                    Ok(_) => {
                        if byte[0] != FIRMWARE_NEXT_CHUNK_READY_SIGNAL {
                            event!(
                                Level::DEBUG,
                                byte = byte[0].to_string(),
                                "downstream device wrote invalid signal byte"
                            );
                        }
                    }
                    Err(e) => {
                        event!(
                            Level::ERROR,
                            port = port,
                            error = e.to_string(),
                            "reading firmware progress signaling byte failed"
                        );
                        return Some(Err(e.into()));
                    }
                }

                Some(Ok(
                    ((port_index as u32 * n_chunks) + i as u32) as f32 / (total_chunks - 1) as f32
                ))
            }));
        }

        Ok(iters.into_iter().flatten())
    }
}

#[derive(Clone)]
pub struct UsbSender {
    sender: std::sync::mpsc::Sender<CoordinatorSendMessage>,
    usb_enabled: Arc<AtomicBool>,
    chained_signers: Arc<std::sync::Mutex<Vec<String>>>,
}

impl UsbSender {
    /// [`UsbSerialManager::chained_signers`] as of the manager's last poll.
    pub fn chained_signers(&self) -> Vec<String> {
        self.chained_signers.lock().unwrap().clone()
    }

    pub fn set_usb_enabled(&self, enabled: bool) {
        self.usb_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn usb_enabled(&self) -> bool {
        self.usb_enabled.load(Ordering::Relaxed)
    }

    pub fn send_cancel_all(&self) {
        self.sender
            .send(CoordinatorSendMessage {
                target_destinations: frostsnap_comms::Destination::All,
                message_body: frostsnap_comms::CoordinatorSendBody::Cancel,
            })
            .expect("receiver exists");
    }

    pub fn send_cancel(&self, device_id: DeviceId) {
        self.sender
            .send(CoordinatorSendMessage::to(
                device_id,
                frostsnap_comms::CoordinatorSendBody::Cancel,
            ))
            .expect("receiver exists");
    }

    pub fn update_name_preview(&self, device_id: DeviceId, name: DeviceName) {
        self.sender
            .send(CoordinatorSendMessage::to(
                device_id,
                CoordinatorSendBody::Naming(frostsnap_comms::NameCommand::Preview(name)),
            ))
            .expect("receiver exists");
    }

    pub fn send(&self, message: CoordinatorSendMessage) {
        self.sender.send(message).expect("receiver exists")
    }

    pub fn erase_device_data(&self, device_id: DeviceId) {
        event!(
            Level::INFO,
            device_id = device_id.to_string(),
            "Wiping device"
        );
        self.sender
            .send(CoordinatorSendMessage::to(
                device_id,
                CoordinatorSendBody::DataErase,
            ))
            .expect("receiver exists");
    }

    pub fn erase_all(&self) {
        self.sender
            .send(CoordinatorSendMessage {
                target_destinations: Destination::All,
                message_body: CoordinatorSendBody::DataErase,
            })
            .expect("receiver exists");
    }

    pub fn send_from_core(
        &self,
        messages: impl IntoIterator<Item = frostsnap_core::coordinator::CoordinatorSend>,
    ) {
        for message in messages {
            match CoordinatorSendMessage::try_from(message) {
                Ok(m) => {
                    self.sender.send(m).expect("receiver exists");
                }
                Err(e) => {
                    event!(
                        Level::WARN,
                        error = e.to_string(),
                        "tried to send a non-usb message over usb"
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum DeviceChange {
    Connected {
        id: DeviceId,
        identity: SignerIdentity,
        latest_firmware_digest: Option<Sha256Digest>,
    },
    NeedsName {
        id: DeviceId,
    },
    NameChange {
        id: DeviceId,
        name: String,
    },
    Registered {
        id: DeviceId,
        name: String,
    },
    Disconnected {
        id: DeviceId,
    },
    AppMessage(AppMessage),
    GenuineCheck {
        from: DeviceId,
        message: genuine_check::DeviceMessage,
    },
}

#[derive(Debug, Clone)]
pub struct AppMessage {
    pub from: DeviceId,
    pub body: AppMessageBody,
}

#[derive(Debug, Clone)]
pub enum AppMessageBody {
    Core(Box<DeviceToCoordinatorMessage>),
    Misc(CommsMisc),
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::genuine_check::test::{self as genuine_test, TestDevice, FACTORY};
    use crate::genuine_check::GenuineCheck;
    use rand::{rngs::StdRng, SeedableRng};
    use std::collections::VecDeque;

    struct NoPorts;

    impl Serial for NoPorts {
        fn available_ports(&self) -> Vec<PortDesc> {
            vec![]
        }

        fn open_device_port(&self, _: &str, _: u32) -> Result<crate::SerialPort, PortOpenError> {
            Err(PortOpenError::DeviceBusy)
        }
    }

    fn port(id: &str, vid: u16, pid: u16, product: Option<&str>) -> PortDesc {
        PortDesc {
            id: id.into(),
            vid,
            pid,
            product: product.map(Into::into),
        }
    }

    const OTHER_VID: u16 = 0x1209;
    const OTHER_PID: u16 = 0x0001;

    #[test]
    fn is_signer_port_cases() {
        let cases = [
            (port("a", USB_VID, USB_PID, None), true),
            (port("b", OTHER_VID, OTHER_PID, Some("FROST Signer")), true),
            (port("c", OTHER_VID, OTHER_PID, Some("FROST signer")), false),
            (
                port("d", OTHER_VID, OTHER_PID, Some("FROST Signer ")),
                false,
            ),
            (
                port("e", OTHER_VID, OTHER_PID, Some("My FROST Signer")),
                false,
            ),
            (port("f", OTHER_VID, OTHER_PID, None), false),
        ];
        for (desc, expected) in cases {
            assert_eq!(is_signer_port(&desc), expected, "{desc:?}");
        }
    }

    /// Lists `ports` and records which ones the manager tries to open.
    struct ListedPorts {
        ports: Vec<PortDesc>,
        opened: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Serial for ListedPorts {
        fn available_ports(&self) -> Vec<PortDesc> {
            self.ports.clone()
        }

        fn open_device_port(&self, id: &str, _: u32) -> Result<crate::SerialPort, PortOpenError> {
            self.opened.lock().unwrap().push(id.to_string());
            Err(PortOpenError::DeviceBusy)
        }
    }

    #[test]
    fn discovery_opens_only_signer_ports() {
        let opened = Arc::new(std::sync::Mutex::new(vec![]));
        let mut manager = UsbSerialManager::new(Box::new(ListedPorts {
            ports: vec![
                port("frostsnap", USB_VID, USB_PID, None),
                port("signer", OTHER_VID, OTHER_PID, Some("FROST Signer")),
                port("keyboard", OTHER_VID, OTHER_PID, Some("Keyboard")),
                port("nameless", OTHER_VID, OTHER_PID, None),
            ],
            opened: opened.clone(),
        }));
        manager.poll_ports();
        let mut opened = opened.lock().unwrap().clone();
        opened.sort();
        assert_eq!(opened, ["frostsnap", "signer"]);
    }

    /// What the app's coordinator loop does with each change. `None` is a device that never answers.
    fn apply(
        check: &mut GenuineCheck,
        changes: Vec<DeviceChange>,
        device: Option<&TestDevice>,
        rng: &mut StdRng,
    ) {
        for change in changes {
            match change {
                DeviceChange::Connected {
                    id,
                    identity: SignerIdentity::Frostsnap(firmware),
                    ..
                } => {
                    let mut next = check.connected(id, firmware, rng);
                    while let (Some(request), Some(device)) = (next, device) {
                        next = check
                            .recv(id, device.answer(&request), &mut VecDeque::new(), rng)
                            .unwrap();
                    }
                }
                DeviceChange::Disconnected { id } => check.disconnected(id),
                _ => {}
            }
        }
    }

    #[test]
    fn re_announcing_an_id_on_another_port_starts_a_new_connection() {
        let device = TestDevice::new(50);
        let mut manager = UsbSerialManager::new(Box::new(NoPorts));
        let mut check = GenuineCheck::new(FACTORY.public_key());
        let mut rng = StdRng::seed_from_u64(0);
        let identity = SignerIdentity::Frostsnap(genuine_test::supported());

        let mut changes = vec![];
        manager.handle_announce("port-1", device.id, identity.clone(), &mut changes);
        apply(&mut check, changes, Some(&device), &mut rng);
        assert!(genuine_test::is_genuine(&check, device.id));

        let mut changes = vec![];
        manager.handle_announce("port-2", device.id, identity, &mut changes);
        assert!(matches!(
            changes.as_slice(),
            [
                DeviceChange::Disconnected { id: gone },
                DeviceChange::Connected { id: back, .. },
            ] if *gone == device.id && *back == device.id
        ));
        apply(&mut check, changes, None, &mut rng);
        assert!(!genuine_test::is_genuine(&check, device.id));

        let mut changes = vec![];
        manager.disconnect("port-1", &mut changes);
        assert!(changes.is_empty());
        assert_eq!(manager.device_ports[&device.id].port, "port-2");

        manager.disconnect("port-2", &mut changes);
        assert!(matches!(
            changes.as_slice(),
            [DeviceChange::Disconnected { id }] if *id == device.id
        ));
        assert!(manager.device_ports.is_empty());
        assert!(manager.reverse_device_ports.is_empty());
        assert!(manager.registered_devices.is_empty());
    }
}
