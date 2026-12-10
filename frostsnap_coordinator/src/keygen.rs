use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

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
    /// Devices told to finalize that haven't yet reported their share saved, and who to tell
    /// once they all have.
    awaiting_saved: Option<(BTreeSet<DeviceId>, SyncSender<BTreeSet<DeviceId>>)>,
}

impl KeyGen {
    /// Each device is sent its name before the keygen begins, because a device saves its name
    /// with its share and any earlier cancel will have cleared the name it was shown.
    pub fn new(
        keygen_sink: impl Sink<KeyGenState> + 'static,
        coordinator: &mut FrostCoordinator,
        currently_connected: BTreeSet<DeviceId>,
        begin_keygen: BeginKeygen,
        device_names: &BTreeMap<DeviceId, DeviceName>,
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
            awaiting_saved: None,
        };

        if !currently_connected.is_superset(&begin_keygen.devices()) {
            self_.abort("A selected device was disconnected".into(), false);
            return self_;
        }

        for &id in &begin_keygen.devices_in_order {
            let Some(name) = device_names.get(&id) else {
                self_.abort("A selected device has no name".into(), false);
                return self_;
            };
            self_.keygen_messages.push(CoordinatorSendMessage::to(
                id,
                CoordinatorSendBody::Naming(NameCommand::Preview(name.clone())),
            ));
        }

        match coordinator.begin_keygen(begin_keygen, rng) {
            Ok(messages) => {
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
        if let Some((waiting, sender)) = self.awaiting_saved.take() {
            // Nothing to report if every device had saved: the slot already holds that.
            let _ = sender.try_send(waiting);
        }
        self.state.aborted = Some(reason);
        self.send_cancel_to_all = send_cancel_to_all;
        self.emit_state();
    }

    /// The receiver gets the devices that haven't saved their share: none once every device has,
    /// or the ones still outstanding if the keygen aborts first.
    pub fn await_devices_saved(&mut self) -> Receiver<BTreeSet<DeviceId>> {
        let (sender, receiver) = sync_channel(1);
        self.awaiting_saved = Some((self.state.devices.iter().copied().collect(), sender));
        receiver
    }

    pub fn keygen_finalized(&mut self, as_ref: AccessStructureRef) {
        self.state.finished = Some(as_ref);
        self.emit_state()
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
        } else if self.state.aborted.is_some() {
            Some(Completion::Abort {
                send_cancel_to_all_devices: true,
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

    fn name_saved(&mut self, id: DeviceId) {
        if let Some((waiting, sender)) = &mut self.awaiting_saved {
            if waiting.remove(&id) && waiting.is_empty() {
                let _ = sender.try_send(BTreeSet::new());
            }
        }
    }

    fn disconnected(&mut self, id: frostsnap_core::DeviceId) {
        // A device that has saved its share can be unplugged while the others are still saving.
        let saved = matches!(&self.awaiting_saved, Some((waiting, _)) if !waiting.contains(&id));
        if self.state.devices.contains(&id) && !saved {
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
mod tests {
    use super::*;
    use frostsnap_comms::Destination;
    use frostsnap_core::{device::KeyPurpose, schnorr_fun::fun::Point};
    use rand::{rngs::StdRng, SeedableRng};
    use std::sync::mpsc::TryRecvError;

    fn name(i: usize) -> DeviceName {
        format!("device {i}").as_str().try_into().unwrap()
    }

    /// Starts a 2-of-2 keygen in which only the first `named` devices have a name and only the
    /// first `connected` are plugged in.
    fn keygen(named: usize, connected: usize) -> (KeyGen, Vec<DeviceId>) {
        let mut rng = StdRng::seed_from_u64(0);
        let devices: Vec<DeviceId> = (0..2)
            .map(|_| DeviceId::new(Point::random(&mut rng)))
            .collect();
        let names = devices
            .iter()
            .take(named)
            .enumerate()
            .map(|(i, id)| (*id, name(i)))
            .collect();
        let begin = BeginKeygen::new(
            devices.clone(),
            2,
            "test".into(),
            KeyPurpose::Test,
            &mut rng,
        );
        let keygen = KeyGen::new(
            (),
            &mut FrostCoordinator::new(),
            devices.iter().take(connected).copied().collect(),
            begin,
            &names,
            &mut rng,
        );
        (keygen, devices)
    }

    #[test]
    fn every_device_is_sent_its_name_before_the_keygen_begins() {
        let (mut keygen, devices) = keygen(2, 2);
        assert!(keygen.state.aborted.is_none());
        let messages = keygen.poll();
        for (i, id) in devices.iter().enumerate() {
            assert!(matches!(
                &messages[i],
                CoordinatorSendMessage {
                    target_destinations: Destination::Particular(to),
                    message_body: CoordinatorSendBody::Naming(NameCommand::Preview(sent)),
                } if to == &[*id].into() && sent == &name(i)
            ));
        }
        assert!(matches!(
            messages[devices.len()].message_body,
            CoordinatorSendBody::Core(_)
        ));
    }

    #[test]
    fn a_keygen_with_an_unnamed_device_does_not_begin() {
        let (mut keygen, _) = keygen(1, 2);
        assert!(keygen.state.aborted.is_some());
        assert!(!keygen
            .poll()
            .iter()
            .any(|message| matches!(message.message_body, CoordinatorSendBody::Core(_))));
    }

    #[test]
    fn a_keygen_with_a_disconnected_device_does_not_begin() {
        let (mut keygen, _) = keygen(2, 1);
        assert!(keygen.state.aborted.is_some());
        assert!(keygen.poll().is_empty());
    }

    #[test]
    fn waits_for_every_device_to_save_its_share() {
        let (mut keygen, devices) = keygen(2, 2);
        // devices also send their name on connecting, which says nothing about this keygen
        keygen.name_saved(devices[0]);
        let saved = keygen.await_devices_saved();
        keygen.name_saved(devices[1]);
        keygen.disconnected(devices[1]);
        assert_eq!(saved.try_recv(), Err(TryRecvError::Empty));
        keygen.name_saved(devices[0]);
        assert_eq!(saved.try_recv(), Ok(BTreeSet::new()));

        keygen.disconnected(devices[0]);
        assert!(keygen.is_complete().is_none());
    }

    #[test]
    fn a_disconnect_before_every_share_is_saved_aborts() {
        let (mut keygen, devices) = keygen(2, 2);
        let saved = keygen.await_devices_saved();
        keygen.name_saved(devices[0]);
        keygen.disconnected(devices[1]);
        assert_eq!(saved.try_recv(), Ok([devices[1]].into()));
        assert!(keygen.state.aborted.is_some());
    }
}
