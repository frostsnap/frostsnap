// USB CDC vid and pid
const USB_VID: u16 = 12346;
const USB_PID: u16 = 4097;

use crate::firmware::ValidatedFirmwareBin;
use crate::PortOpenError;
use crate::{FramedSerialPort, Serial};
use anyhow::anyhow;
use frostsnap_comms::genuine_check;
use frostsnap_comms::DeviceName;
use frostsnap_comms::{CommsMisc, ReceiveSerial};
use frostsnap_comms::{
    CoordinatorSendBody, CoordinatorUpgradeMessage, Destination, DeviceSendBody, Sha256Digest,
    FIRMWARE_NEXT_CHUNK_READY_SIGNAL, FIRMWARE_UPGRADE_CHUNK_LEN,
};
use frostsnap_comms::{CoordinatorSendMessage, MAGIC_BYTES_PERIOD};
use frostsnap_core::message::DeviceToCoordinatorMessage;
use frostsnap_core::{DeviceId, Gist};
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
    /// Matches VID and PID
    connected: HashSet<String>,
    /// Initial state
    pending: HashSet<String>,
    /// After opening port and awaiting magic bytes
    awaiting_magic: HashMap<String, AwaitingMagic>,
    /// Read magic magic bytes
    ready: HashMap<String, FramedSerialPort>,
    /// Ports we've already warned about, so we only log each problem once until it disconnects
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
}

pub struct DevicePort {
    port: String,
    firmware_digest: Sha256Digest,
}

const COORDINATOR_MAGIC_BYTES_PERDIOD: std::time::Duration =
    std::time::Duration::from_millis(MAGIC_BYTES_PERIOD);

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
        let busy_before = self.busy_ports();

        // Disabled USB looks like every port was unplugged so the ports get closed and another
        // process on this host can open them.
        let connected_now: HashSet<String> = if self.usb_enabled.load(Ordering::Relaxed) {
            self.serial_impl
                .available_ports()
                .into_iter()
                .filter(|desc| desc.vid == USB_VID && desc.pid == USB_PID)
                .map(|desc| desc.id)
                .collect()
        } else {
            HashSet::new()
        };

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
                                Level::WARN,
                                port = port_name,
                                "Could not open port because it's being used by another process, will keep retrying"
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

        // Read all messages from ready devices
        for port_name in self.ready.keys().cloned().collect::<Vec<_>>() {
            let frame = {
                let device_port = self.ready.get_mut(&port_name).expect("must exist");
                match device_port.try_read_message() {
                    Err(e) => {
                        event!(
                            Level::ERROR,
                            port = port_name,
                            error = e.to_string(),
                            "failed to read message from port"
                        );
                        self.disconnect(&port_name, &mut device_changes);
                        continue;
                    }
                    Ok(None) => continue,
                    Ok(Some(message)) => message,
                }
            };

            match frame {
                ReceiveSerial::MagicBytes(_) => {
                    event!(Level::ERROR, port = port_name, "Unexpected magic bytes");
                    self.disconnect(&port_name, &mut device_changes);
                }
                ReceiveSerial::Message(message) => {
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

                            match decoded {
                                DeviceSendBody::NeedName => device_changes
                                    .push(DeviceChange::NeedsName { id: message.from }),
                                DeviceSendBody::DisconnectDownstream => {
                                    if let Some(device_list) =
                                        self.reverse_device_ports.get_mut(&port_name)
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
                                                device_changes.push(DeviceChange::Disconnected {
                                                    id: device_id,
                                                });
                                            }
                                        }
                                    }
                                }
                                DeviceSendBody::SetName { name } => {
                                    let name_string = name.to_string();
                                    let existing_name = self.device_names.get(&message.from);
                                    if existing_name != Some(&name_string) {
                                        device_changes.push(DeviceChange::NameChange {
                                            id: message.from,
                                            name: name_string,
                                        });
                                    }
                                }
                                DeviceSendBody::Announce { firmware_digest } => {
                                    self.handle_announce(
                                        &port_name,
                                        message.from,
                                        firmware_digest,
                                        &mut device_changes,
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
                            }
                        }
                    }
                }
                ReceiveSerial::Reset => {
                    event!(Level::DEBUG, port = port_name, "Read reset downstream!");
                    self.disconnect(&port_name, &mut device_changes);
                }
                _ => { /* unused */ }
            }
        }

        for device_id in self.device_ports.keys() {
            if self.registered_devices.contains(device_id) {
                continue;
            }

            if let Some(device_label) = self.device_names.get(device_id) {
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
            let wire_destinations = match &mut send.target_destinations {
                Destination::All => {
                    ports_to_send_on.extend(
                        self.device_ports
                            .values()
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
                        Some(device_port) => {
                            ports_to_send_on.insert(device_port.port.clone());
                            destinations_available_now.insert(*destination);
                            false
                        }
                        None => true,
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
        for port_name in self.ready.keys().cloned().collect::<Vec<_>>() {
            let port = self.ready.get_mut(&port_name).expect("must exist");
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

        let busy_now = self.busy_ports();
        if busy_now != busy_before {
            device_changes.push(DeviceChange::BusyPorts {
                ports: busy_now.into_iter().collect(),
            });
        }

        device_changes
    }

    /// Ports with a Frostsnap device on them that we can't open because another process (e.g.
    /// another instance of the app) is using them.
    pub fn busy_ports(&self) -> BTreeSet<String> {
        self.busy_retry_at.keys().cloned().collect()
    }

    fn handle_announce(
        &mut self,
        port_name: &str,
        from: DeviceId,
        firmware_digest: Sha256Digest,
        device_changes: &mut Vec<DeviceChange>,
    ) {
        // A device announces once per handshake, so this is a new connection even under a known
        // id: whatever the old connection proved, this one has to prove again.
        if let Some(old_port) = self.device_ports.insert(
            from,
            DevicePort {
                port: port_name.to_string(),
                firmware_digest,
            },
        ) {
            self.reverse_device_ports
                .entry(old_port.port)
                .or_default()
                .retain(|device_id| *device_id != from);
            self.registered_devices.remove(&from);
            device_changes.push(DeviceChange::Disconnected { id: from });
        }
        device_changes.push(DeviceChange::Connected {
            id: from,
            firmware_digest,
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

    /// The firmware digest the device has declared it has
    pub fn firmware_digest_for_device(&self, device_id: DeviceId) -> Option<Sha256Digest> {
        self.device_ports
            .get(&device_id)
            .map(|device_port| device_port.firmware_digest)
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
        let n_chunks = firmware_bin.size().div_ceil(FIRMWARE_UPGRADE_CHUNK_LEN);
        let total_chunks = n_chunks * self.ready.len() as u32;

        let mut iters = vec![];

        for (port_index, (port, io)) in self.ready.iter_mut().enumerate() {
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
}

impl UsbSender {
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
        firmware_digest: Sha256Digest,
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
    /// The set of ports we can't open because another process is using them has changed. Holds
    /// the full new set, which is empty once none are busy.
    BusyPorts {
        ports: Vec<String>,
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
    use crate::firmware::FirmwareVersion;
    use crate::genuine_check::test::{self as genuine_test, TestDevice, FACTORY};
    use crate::genuine_check::GenuineCheck;
    use crate::PortDesc;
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
                    firmware_digest,
                    ..
                } => {
                    let mut next = check.connected(id, FirmwareVersion::new(firmware_digest), rng);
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
        let digest = genuine_test::supported().digest;

        let mut changes = vec![];
        manager.handle_announce("port-1", device.id, digest, &mut changes);
        apply(&mut check, changes, Some(&device), &mut rng);
        assert!(genuine_test::is_genuine(&check, device.id));

        let mut changes = vec![];
        manager.handle_announce("port-2", device.id, digest, &mut changes);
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

    /// Plugged-in Frostsnap ports, each either held by another process or free. A free port fails
    /// to open with some other error because there's no real device behind it.
    #[derive(Clone, Default)]
    struct FakePorts {
        ports: std::sync::Arc<std::sync::Mutex<HashMap<String, bool>>>,
        open_attempts: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl FakePorts {
        fn set(&self, port: &str, busy: Option<bool>) {
            let mut ports = self.ports.lock().unwrap();
            match busy {
                Some(busy) => ports.insert(port.to_string(), busy),
                None => ports.remove(port),
            };
        }

        fn open_attempts(&self) -> usize {
            *self.open_attempts.lock().unwrap()
        }
    }

    impl Serial for FakePorts {
        fn available_ports(&self) -> Vec<PortDesc> {
            self.ports
                .lock()
                .unwrap()
                .keys()
                .map(|id| PortDesc {
                    id: id.clone(),
                    vid: USB_VID,
                    pid: USB_PID,
                })
                .collect()
        }

        fn open_device_port(&self, id: &str, _: u32) -> Result<crate::SerialPort, PortOpenError> {
            *self.open_attempts.lock().unwrap() += 1;
            if self.ports.lock().unwrap()[id] {
                Err(PortOpenError::DeviceBusy)
            } else {
                Err(PortOpenError::Other("no real device".into()))
            }
        }
    }

    fn busy_changes(changes: Vec<DeviceChange>) -> Vec<Vec<String>> {
        changes
            .into_iter()
            .filter_map(|change| match change {
                DeviceChange::BusyPorts { ports } => Some(ports),
                _ => None,
            })
            .collect()
    }

    /// A second instance of the app can't open ports the first one holds. It must tell the app
    /// which ports are busy, and keep retrying them so the device shows up once they're free.
    #[test]
    fn reports_busy_ports_and_retries_them() {
        let serial = FakePorts::default();
        let mut manager = UsbSerialManager::new(Box::new(serial.clone()));
        let make_retry_due = |manager: &mut UsbSerialManager| {
            for retry_at in manager.busy_retry_at.values_mut() {
                *retry_at -= BUSY_PORT_RETRY_PERIOD;
            }
        };

        serial.set("port-1", Some(true));
        assert_eq!(
            busy_changes(manager.poll_ports()),
            vec![vec!["port-1".to_string()]]
        );

        // Nothing new to report, and no retry before the retry period is up.
        let attempts = serial.open_attempts();
        assert!(busy_changes(manager.poll_ports()).is_empty());
        assert_eq!(serial.open_attempts(), attempts);

        // Once it's up we try again. Still busy, so still nothing new to report.
        make_retry_due(&mut manager);
        assert!(busy_changes(manager.poll_ports()).is_empty());
        assert_eq!(serial.open_attempts(), attempts + 1);

        // A second busy port is reported along with the first.
        serial.set("port-2", Some(true));
        assert_eq!(
            busy_changes(manager.poll_ports()),
            vec![vec!["port-1".to_string(), "port-2".to_string()]]
        );

        // The other process lets go of port-1.
        serial.set("port-1", Some(false));
        make_retry_due(&mut manager);
        assert_eq!(
            busy_changes(manager.poll_ports()),
            vec![vec!["port-2".to_string()]]
        );

        // Unplugging a busy port clears it.
        serial.set("port-2", None);
        assert_eq!(
            busy_changes(manager.poll_ports()),
            vec![Vec::<String>::new()]
        );
        assert!(manager.busy_ports().is_empty());
    }
}
