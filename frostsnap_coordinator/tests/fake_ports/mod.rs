//! Fake serial ports with scripted device chains behind them, for driving `UsbSerialManager`
//! through its public API.

use frostsnap_coordinator::frostsnap_comms::{
    CoordinatorSendBody, CoordinatorSendMessage, CoordinatorUpgradeMessage, Destination,
    DeviceSendBody, DeviceSendMessage, Downstream, MagicBytes, ReceiveSerial, Upstream,
    WireCoordinatorSendBody, BINCODE_CONFIG, FIRMWARE_NEXT_CHUNK_READY_SIGNAL,
};
use frostsnap_coordinator::frostsnap_core::DeviceId;
use frostsnap_coordinator::serialport::{
    self, ClearBuffer, DataBits, FlowControl, Parity, StopBits,
};
use frostsnap_coordinator::{PortDesc, PortOpenError, Serial, SerialPort};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

/// A device on a chain: what it says right after the magic bytes, and what it says once acked.
pub struct FakeDevice {
    pub id: DeviceId,
    pub says_first: Vec<DeviceSendBody>,
    pub says_after_ack: Vec<DeviceSendBody>,
}

#[derive(Default)]
struct PortState {
    to_read: VecDeque<u8>,
    /// Written bytes not yet decoded into a whole frame.
    unparsed: Vec<u8>,
    received: Vec<CoordinatorSendMessage<WireCoordinatorSendBody>>,
    after_ack: HashMap<DeviceId, Vec<DeviceSendBody>>,
    /// After `EnterUpgradeMode` every write is a firmware chunk.
    firmware_bytes: Option<usize>,
}

impl PortState {
    fn push_frame(&mut self, frame: ReceiveSerial<Downstream>) {
        let bytes = bincode::encode_to_vec(frame, BINCODE_CONFIG).unwrap();
        self.to_read.extend(bytes);
    }

    fn push_message(&mut self, from: DeviceId, body: DeviceSendBody) {
        self.push_frame(ReceiveSerial::Message(
            DeviceSendMessage { from, body }.into(),
        ));
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Some(firmware_bytes) = &mut self.firmware_bytes {
            *firmware_bytes += bytes.len();
            self.to_read.push_back(FIRMWARE_NEXT_CHUNK_READY_SIGNAL);
            return;
        }
        self.unparsed.extend_from_slice(bytes);
        loop {
            let decoded = bincode::decode_from_slice::<ReceiveSerial<Upstream>, _>(
                &self.unparsed,
                BINCODE_CONFIG,
            );
            match decoded {
                Ok((frame, len)) => {
                    self.unparsed.drain(..len);
                    if let ReceiveSerial::Message(message) = frame {
                        self.receive(message);
                    }
                }
                Err(bincode::error::DecodeError::UnexpectedEnd { .. }) => break,
                Err(e) => panic!("coordinator wrote something undecodable: {e}"),
            }
        }
    }

    fn receive(&mut self, message: CoordinatorSendMessage<WireCoordinatorSendBody>) {
        match (&message.message_body, &message.target_destinations) {
            (WireCoordinatorSendBody::AnnounceAck, Destination::Particular(acked)) => {
                for id in acked {
                    for body in self.after_ack.remove(id).unwrap_or_default() {
                        self.push_message(*id, body);
                    }
                }
            }
            (WireCoordinatorSendBody::Upgrade(CoordinatorUpgradeMessage::EnterUpgradeMode), _) => {
                self.firmware_bytes = Some(0)
            }
            _ => {}
        }
        self.received.push(message);
    }
}

type SharedPortState = Arc<Mutex<PortState>>;

/// Ports listed by their descriptions, each with a chain of fake devices behind it.
#[derive(Clone, Default)]
pub struct FakePorts {
    ports: Arc<Mutex<BTreeMap<String, (PortDesc, SharedPortState)>>>,
}

impl FakePorts {
    pub fn plug(&self, desc: PortDesc, chain: Vec<FakeDevice>) {
        let mut state = PortState::default();
        state.push_frame(ReceiveSerial::MagicBytes(MagicBytes::default()));
        for device in chain {
            for body in device.says_first {
                state.push_message(device.id, body);
            }
            state.after_ack.insert(device.id, device.says_after_ack);
        }
        self.ports
            .lock()
            .unwrap()
            .insert(desc.id.clone(), (desc, Arc::new(Mutex::new(state))));
    }

    /// Takes `port` out of the list, as unplugging it would.
    pub fn unplug(&self, port: &str) {
        self.ports.lock().unwrap().remove(port);
    }

    /// Has the device on `port` send the reset signal next.
    pub fn reset(&self, port: &str) {
        self.state(port)
            .lock()
            .unwrap()
            .push_frame(ReceiveSerial::Reset);
    }

    /// Has `from` on `port` send `body` next.
    pub fn say(&self, port: &str, from: DeviceId, body: DeviceSendBody) {
        self.state(port).lock().unwrap().push_message(from, body);
    }

    /// Has `from` on `port` send a body given as its wire bytes next, for one the typed messages
    /// can't hold.
    pub fn say_bytes(&self, port: &str, from: DeviceId, body: &[u8]) {
        const MESSAGE_FRAME: u8 = 0x01; // ReceiveSerial::Message
        let mut frame = vec![MESSAGE_FRAME];
        frame.extend(bincode::encode_to_vec(from, BINCODE_CONFIG).unwrap());
        frame.extend_from_slice(body);
        self.state(port).lock().unwrap().to_read.extend(frame);
    }

    fn state(&self, port: &str) -> SharedPortState {
        self.ports.lock().unwrap()[port].1.clone()
    }

    /// Every message the coordinator sent down `port`, decoded where it can be.
    pub fn received(&self, port: &str) -> Vec<Option<CoordinatorSendBody>> {
        let state = self.state(port);
        let state = state.lock().unwrap();
        state
            .received
            .iter()
            .map(|message| message.message_body.clone().decode())
            .collect()
    }

    /// Every message the coordinator sent down `port` addressed to `id` by name, decoded where it
    /// can be.
    pub fn received_for(&self, port: &str, id: DeviceId) -> Vec<Option<CoordinatorSendBody>> {
        let state = self.state(port);
        let state = state.lock().unwrap();
        state
            .received
            .iter()
            .filter(|message| {
                matches!(&message.target_destinations, Destination::Particular(ids) if ids.contains(&id))
            })
            .map(|message| message.message_body.clone().decode())
            .collect()
    }

    /// Firmware bytes written down `port` after `EnterUpgradeMode`, or `None` if it never came.
    pub fn firmware_bytes(&self, port: &str) -> Option<usize> {
        self.state(port).lock().unwrap().firmware_bytes
    }
}

impl Serial for FakePorts {
    fn available_ports(&self) -> Vec<PortDesc> {
        let ports = self.ports.lock().unwrap();
        ports.values().map(|(desc, _)| desc.clone()).collect()
    }

    fn open_device_port(&self, id: &str, _: u32) -> Result<SerialPort, PortOpenError> {
        Ok(Box::new(FakePort {
            name: id.to_string(),
            state: self.state(id),
        }))
    }
}

struct FakePort {
    name: String,
    state: SharedPortState,
}

impl io::Read for FakePort {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.state.lock().unwrap().to_read.read(buf)
    }
}

impl io::Write for FakePort {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.state.lock().unwrap().write(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl serialport::SerialPort for FakePort {
    fn name(&self) -> Option<String> {
        Some(self.name.clone())
    }
    fn baud_rate(&self) -> serialport::Result<u32> {
        Ok(frostsnap_coordinator::frostsnap_comms::BAUDRATE)
    }
    fn bytes_to_read(&self) -> serialport::Result<u32> {
        Ok(self.state.lock().unwrap().to_read.len() as u32)
    }
    fn data_bits(&self) -> serialport::Result<DataBits> {
        unimplemented!()
    }
    fn flow_control(&self) -> serialport::Result<FlowControl> {
        unimplemented!()
    }
    fn parity(&self) -> serialport::Result<Parity> {
        unimplemented!()
    }
    fn stop_bits(&self) -> serialport::Result<StopBits> {
        unimplemented!()
    }
    fn timeout(&self) -> std::time::Duration {
        unimplemented!()
    }
    fn set_baud_rate(&mut self, _: u32) -> serialport::Result<()> {
        unimplemented!()
    }
    fn set_data_bits(&mut self, _: DataBits) -> serialport::Result<()> {
        unimplemented!()
    }
    fn set_flow_control(&mut self, _: FlowControl) -> serialport::Result<()> {
        unimplemented!()
    }
    fn set_parity(&mut self, _: Parity) -> serialport::Result<()> {
        unimplemented!()
    }
    fn set_stop_bits(&mut self, _: StopBits) -> serialport::Result<()> {
        unimplemented!()
    }
    fn set_timeout(&mut self, _: std::time::Duration) -> serialport::Result<()> {
        unimplemented!()
    }
    fn write_request_to_send(&mut self, _: bool) -> serialport::Result<()> {
        unimplemented!()
    }
    fn write_data_terminal_ready(&mut self, _: bool) -> serialport::Result<()> {
        unimplemented!()
    }
    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        unimplemented!()
    }
    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        unimplemented!()
    }
    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        unimplemented!()
    }
    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        unimplemented!()
    }
    fn bytes_to_write(&self) -> serialport::Result<u32> {
        unimplemented!()
    }
    fn clear(&self, _: ClearBuffer) -> serialport::Result<()> {
        unimplemented!()
    }
    fn try_clone(&self) -> serialport::Result<Box<dyn serialport::SerialPort>> {
        unimplemented!()
    }
    fn set_break(&self) -> serialport::Result<()> {
        unimplemented!()
    }
    fn clear_break(&self) -> serialport::Result<()> {
        unimplemented!()
    }
}
