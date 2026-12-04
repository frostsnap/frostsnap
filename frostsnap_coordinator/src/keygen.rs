use std::collections::{BTreeMap, BTreeSet};

use crate::{Completion, Sink, UiProtocol};
use frostsnap_comms::{CoordinatorSendBody, CoordinatorSendMessage, DeviceName, NameCommand};
use frostsnap_core::{
    coordinator::{
        BeginKeygen, CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage, FrostCoordinator,
    },
    AccessStructureRef, DeviceId, KeygenId, SessionHash,
};
use tracing::{event, Level};

pub struct KeyGen {
    sink: Box<dyn Sink<KeyGenState>>,
    state: KeyGenState,
    keygen_messages: Vec<CoordinatorSendMessage>,
    send_cancel_to_all: bool,
    abandoned: bool,
}

impl KeyGen {
    /// Starts keygen, sending each device the name in `device_names` right before the request to
    /// begin.
    ///
    /// A device saves the name it was previewed when keygen finalizes, and panics if it has none.
    /// Any Cancel or reconnect on the way drops that name, so a preview sent earlier may be gone.
    /// Sent here, in the same batch as the request, the name is on the device when keygen starts.
    /// A device without a name would panic the same way, so keygen doesn't start without one.
    /// Keygen that doesn't start has sent the devices nothing, so it has nothing to cancel.
    pub fn new(
        keygen_sink: impl Sink<KeyGenState> + 'static,
        coordinator: &mut FrostCoordinator,
        currently_connected: BTreeSet<DeviceId>,
        begin_keygen: BeginKeygen,
        device_names: BTreeMap<DeviceId, DeviceName>,
        rng: &mut impl rand_core::RngCore,
    ) -> Self {
        let mut self_ = Self {
            sink: Box::new(keygen_sink),
            state: KeyGenState {
                devices: begin_keygen.devices_in_order.clone(),
                threshold: begin_keygen.threshold.into(),
                keygen_id: begin_keygen.keygen_id,
                ..Default::default()
            },
            keygen_messages: vec![],
            send_cancel_to_all: false,
            abandoned: false,
        };

        let previews: Option<Vec<_>> = begin_keygen
            .devices_in_order
            .iter()
            .map(|&id| {
                let name = device_names.get(&id)?.clone();
                Some(CoordinatorSendMessage::to(
                    id,
                    CoordinatorSendBody::Naming(NameCommand::Preview(name)),
                ))
            })
            .collect();
        let Some(previews) = previews else {
            self_.abort("Every device needs a name before keygen".into(), false);
            return self_;
        };

        if !currently_connected.is_superset(&begin_keygen.devices()) {
            self_.abort("A selected device was disconnected".into(), false);
            return self_;
        }

        match coordinator.begin_keygen(begin_keygen, rng) {
            Ok(messages) => {
                self_.keygen_messages = previews;
                for message in messages {
                    self_.keygen_messages.push(
                        message
                            .try_into()
                            .expect("will only send messages to device"),
                    );
                }
            }
            Err(e) => self_.abort(format!("couldn't start keygen: {e}"), false),
        }

        self_
    }

    pub fn emit_state(&self) {
        self.sink.send(self.state.clone());
    }

    fn abort(&mut self, reason: String, send_cancel_to_all: bool) {
        self.state.aborted = Some(reason);
        self.send_cancel_to_all = send_cancel_to_all;
        self.emit_state();
    }

    pub fn keygen_finalized(&mut self, as_ref: AccessStructureRef) {
        self.state.finished = Some(as_ref);
        self.emit_state()
    }

    /// Ends a keygen that won't be finalized. The caller cancels it on its own devices, so it
    /// ends without a Cancel to every device.
    pub fn abandon(&mut self) {
        self.abandoned = true;
        self.keygen_messages.clear();
    }

    pub fn keygen_id(&self) -> KeygenId {
        self.state.keygen_id
    }

    pub fn devices(&self) -> &[DeviceId] {
        &self.state.devices
    }
}

impl UiProtocol for KeyGen {
    fn cancel(&mut self) {
        self.abort("Key generation canceled".into(), true);
    }

    fn is_complete(&self) -> Option<Completion> {
        if self.state.finished.is_some() {
            Some(Completion::Success)
        } else if self.abandoned {
            Some(Completion::Abort {
                send_cancel_to_all_devices: false,
            })
        } else if self.state.aborted.is_some() {
            Some(Completion::Abort {
                send_cancel_to_all_devices: self.send_cancel_to_all,
            })
        } else {
            None
        }
    }

    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        if let CoordinatorToUserMessage::KeyGen { keygen_id, inner } = message {
            if keygen_id == self.state.keygen_id {
                match inner {
                    CoordinatorToUserKeyGenMessage::ReceivedShares { from } => {
                        self.state.got_shares.push(from);
                        if self.state.got_shares.len() == self.state.devices.len() {
                            self.state.all_shares = true;
                        }
                    }
                    CoordinatorToUserKeyGenMessage::CheckKeyGen { session_hash } => {
                        self.state.session_hash = Some(session_hash);
                    }
                    CoordinatorToUserKeyGenMessage::KeyGenAck {
                        from,
                        all_acks_received,
                    } => {
                        self.state.session_acks.push(from);
                        assert_eq!(
                            all_acks_received,
                            self.state.session_acks.len() == self.state.devices.len(),
                        );
                        self.state.all_acks = all_acks_received;
                    }
                }
            }
            self.emit_state();
            true
        } else {
            false
        }
    }

    fn poll(&mut self) -> Vec<CoordinatorSendMessage> {
        core::mem::take(&mut self.keygen_messages)
    }

    fn disconnected(&mut self, id: frostsnap_core::DeviceId) {
        if self.state.devices.contains(&id) {
            event!(
                Level::ERROR,
                id = id.to_string(),
                "Device disconnected during keygen"
            );
            self.abort(
                "Key generation failed because a device was disconnected".into(),
                true,
            );
            self.emit_state();
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct KeyGenState {
    pub threshold: usize,
    pub devices: Vec<DeviceId>, // not a set for frb compat
    pub got_shares: Vec<DeviceId>,
    pub all_shares: bool,
    pub session_acks: Vec<DeviceId>,
    pub all_acks: bool,
    pub session_hash: Option<SessionHash>,
    pub finished: Option<AccessStructureRef>,
    pub aborted: Option<String>,
    pub keygen_id: KeygenId,
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_comms::Destination;
    use frostsnap_core::{
        device::KeyPurpose,
        message::CoordinatorToDeviceMessage,
        schnorr_fun::fun::{g, Scalar, G},
    };
    use rand::{rngs::StdRng, SeedableRng};

    /// A device whose id is a valid key, as keygen needs.
    fn device(seed: u64) -> DeviceId {
        let secret = Scalar::random(&mut StdRng::seed_from_u64(seed));
        DeviceId::new(g!(secret * G).normalize())
    }

    fn keygen(devices: &[DeviceId], device_names: &[(DeviceId, &str)]) -> KeyGen {
        keygen_with_connected(devices, devices, device_names)
    }

    fn keygen_with_connected(
        devices: &[DeviceId],
        connected: &[DeviceId],
        device_names: &[(DeviceId, &str)],
    ) -> KeyGen {
        let mut rng = rand::thread_rng();
        let begin_keygen = BeginKeygen::new(
            devices.to_vec(),
            2,
            "wallet".into(),
            KeyPurpose::Test,
            &mut rng,
        );
        KeyGen::new(
            (),
            &mut FrostCoordinator::new(),
            connected.iter().copied().collect(),
            begin_keygen,
            device_names
                .iter()
                .map(|&(id, name)| (id, name.try_into().unwrap()))
                .collect(),
            &mut rng,
        )
    }

    /// What each message asks, and of which devices, each named by `label`.
    fn asks(messages: Vec<CoordinatorSendMessage>, label: &[(DeviceId, &str)]) -> Vec<String> {
        let label: BTreeMap<_, _> = label.iter().copied().collect();
        messages
            .into_iter()
            .map(|message| {
                let Destination::Particular(to) = message.target_destinations else {
                    panic!("keygen only sends to particular devices");
                };
                let mut to: Vec<_> = to.iter().map(|id| label[id]).collect();
                to.sort();
                let to = to.join(" and ");
                match message.message_body {
                    CoordinatorSendBody::Naming(NameCommand::Preview(name)) => {
                        format!("{to} named {name}")
                    }
                    CoordinatorSendBody::Core(CoordinatorToDeviceMessage::KeyGen(_)) => {
                        format!("{to} start keygen")
                    }
                    _ => panic!("unexpected message"),
                }
            })
            .collect()
    }

    #[test]
    fn each_device_gets_its_name_right_before_keygen() {
        let (alpha, bravo) = (device(1), device(2));
        let label = [(alpha, "alpha"), (bravo, "bravo")];
        let mut keygen = keygen(&[alpha, bravo], &[(alpha, "Alpha"), (bravo, "Bravo")]);

        assert!(keygen.is_complete().is_none());
        assert_eq!(
            asks(keygen.poll(), &label),
            [
                "alpha named Alpha",
                "bravo named Bravo",
                "alpha and bravo start keygen"
            ]
        );
        assert!(keygen.poll().is_empty());
    }

    /// A keygen that never started has nothing on the devices to cancel.
    fn never_started(keygen: &mut KeyGen) -> bool {
        let aborted_quietly = matches!(
            keygen.is_complete(),
            Some(Completion::Abort {
                send_cancel_to_all_devices: false
            })
        );
        aborted_quietly && keygen.poll().is_empty()
    }

    #[test]
    fn keygen_does_not_start_while_a_device_has_no_name() {
        let (alpha, bravo) = (device(1), device(2));
        let mut keygen = keygen(&[alpha, bravo], &[(alpha, "Alpha")]);
        assert!(never_started(&mut keygen));
    }

    #[test]
    fn keygen_does_not_start_while_a_device_is_disconnected() {
        let (alpha, bravo) = (device(1), device(2));
        let names = [(alpha, "Alpha"), (bravo, "Bravo")];
        let mut keygen = keygen_with_connected(&[alpha, bravo], &[alpha], &names);
        assert!(never_started(&mut keygen));
    }
}
