use frostsnap_comms::{CoordinatorSendBody, CoordinatorSendMessage, DeviceName, NameCommand};
use frostsnap_core::{
    coordinator::{restoration, CoordinatorToUserMessage},
    message::{CoordinatorRestoration, CoordinatorToDeviceMessage},
    DeviceId, EnterPhysicalId,
};

use crate::{DeviceMode, Sink, UiProtocol};

pub struct EnterPhysicalBackup {
    sink: Box<dyn Sink<EnterPhysicalBackupState>>,
    enter_physical_id: EnterPhysicalId,
    chosen_device: DeviceId,
    device_name: DeviceName,
    sent_req: bool,
    connected: bool,
    entered: Option<restoration::PhysicalBackupPhase>,
    saved: bool,
    left: bool,
    abort: Option<String>,
}

impl EnterPhysicalBackup {
    pub fn new(
        sink: impl Sink<EnterPhysicalBackupState>,
        chosen_device: DeviceId,
        device_name: DeviceName,
    ) -> Self {
        let enter_physical_id = EnterPhysicalId::new(&mut rand::thread_rng());
        Self {
            sink: Box::new(sink),
            enter_physical_id,
            chosen_device,
            device_name,
            sent_req: false,
            connected: false,
            entered: None,
            saved: false,
            left: false,
            abort: None,
        }
    }

    /// Whether the device still holds `phase`: it entered the backup in this protocol, and
    /// nothing has ended the entry since. An unplug or reconnect ends it, and drops the backup on
    /// the device.
    pub fn holds(&self, phase: &restoration::PhysicalBackupPhase) -> bool {
        !self.left && self.abort.is_none() && self.entered.as_ref() == Some(phase)
    }

    pub fn enter_physical_id(&self) -> EnterPhysicalId {
        self.enter_physical_id
    }

    pub fn device_id(&self) -> DeviceId {
        self.chosen_device
    }

    /// The user left the entry before saving. The caller tells the device itself, so the entry
    /// ends without a Cancel to every device, and never sends its request if it hasn't yet.
    pub fn leave(&mut self) {
        self.left = true;
    }

    pub fn emit_state(&self) {
        self.sink.send(EnterPhysicalBackupState {
            device_id: self.chosen_device,
            entered: self.entered,
            saved: self.saved,
            abort: self.abort.clone(),
        })
    }
}

impl UiProtocol for EnterPhysicalBackup {
    fn cancel(&mut self) {
        self.abort = Some("entering backup canceled".into());
    }

    fn is_complete(&self) -> Option<crate::Completion> {
        if self.saved {
            Some(crate::Completion::Success)
        } else if self.left {
            Some(crate::Completion::Abort {
                send_cancel_to_all_devices: false,
            })
        } else if self.abort.is_some() {
            Some(crate::Completion::Abort {
                send_cancel_to_all_devices: true,
            })
        } else {
            None
        }
    }

    fn disconnected(&mut self, id: DeviceId) {
        if id == self.chosen_device {
            self.connected = false;
            self.abort = Some("device was unplugged".into());
        }
        self.emit_state();
    }

    fn poll(&mut self) -> Vec<frostsnap_comms::CoordinatorSendMessage> {
        if !self.sent_req && self.connected && !self.left {
            self.sent_req = true;
            // The device saves the name it was previewed once the backup is saved, and drops it
            // on any Cancel or reconnect. Sending it right before the request, in the same queue,
            // means the device holds it however long the protocol waited for the device.
            return vec![
                CoordinatorSendMessage::to(
                    self.chosen_device,
                    CoordinatorSendBody::Naming(NameCommand::Preview(self.device_name.clone())),
                ),
                CoordinatorSendMessage::to(
                    self.chosen_device,
                    CoordinatorSendBody::Core(CoordinatorToDeviceMessage::Restoration(
                        CoordinatorRestoration::EnterPhysicalBackup {
                            enter_physical_id: self.enter_physical_id,
                        },
                    )),
                ),
            ];
        }

        vec![]
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn connected(&mut self, id: DeviceId, _state: DeviceMode) {
        if id == self.chosen_device {
            self.connected = true;
        }
        self.emit_state();
    }

    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        match message {
            CoordinatorToUserMessage::Restoration(
                restoration::ToUserRestoration::PhysicalBackupEntered(physical_backup_phase),
            ) if physical_backup_phase.from == self.chosen_device
                && physical_backup_phase.backup.enter_physical_id == self.enter_physical_id =>
            {
                self.entered = Some(*physical_backup_phase);
                self.emit_state();
                true
            }
            CoordinatorToUserMessage::Restoration(
                restoration::ToUserRestoration::PhysicalBackupSaved { device_id, .. },
            ) if device_id == self.chosen_device => {
                self.saved = true;
                self.emit_state();
                true
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnterPhysicalBackupState {
    pub device_id: DeviceId,
    pub entered: Option<restoration::PhysicalBackupPhase>,
    pub saved: bool,
    pub abort: Option<String>,
}

#[cfg(test)]
mod test {
    use super::*;

    const CHOSEN: DeviceId = DeviceId([1; 33]);

    fn protocol() -> EnterPhysicalBackup {
        EnterPhysicalBackup::new((), CHOSEN, "frosty".try_into().unwrap())
    }

    /// What each message asks of the chosen device.
    fn asks(messages: Vec<CoordinatorSendMessage>) -> Vec<String> {
        messages
            .into_iter()
            .map(|message| {
                assert!(matches!(
                    message.target_destinations,
                    frostsnap_comms::Destination::Particular(ref ids) if ids == &[CHOSEN].into()
                ));
                match message.message_body {
                    CoordinatorSendBody::Naming(NameCommand::Preview(name)) => {
                        format!("preview {name}")
                    }
                    CoordinatorSendBody::Core(CoordinatorToDeviceMessage::Restoration(
                        CoordinatorRestoration::EnterPhysicalBackup { .. },
                    )) => "enter backup".into(),
                    _ => panic!("unexpected message"),
                }
            })
            .collect()
    }

    #[test]
    fn request_follows_the_name_preview() {
        let mut protocol = protocol();
        protocol.connected(CHOSEN, DeviceMode::Blank);

        assert_eq!(asks(protocol.poll()), ["preview frosty", "enter backup"]);
        assert!(protocol.poll().is_empty());
    }

    /// The protocol can't tell a device that was absent when it started from one that reconnected
    /// before its first poll. Either way the device may have soft-reset and dropped the name the
    /// app previewed before, so the request it sends once the device is there follows a preview.
    #[test]
    fn request_to_a_device_connected_after_the_start_follows_the_name_preview() {
        let mut protocol = protocol();
        assert!(protocol.poll().is_empty());

        protocol.connected(CHOSEN, DeviceMode::Blank);
        assert_eq!(asks(protocol.poll()), ["preview frosty", "enter backup"]);
    }

    /// Unplugging after the request ends the protocol for good, so a retry needs a fresh one,
    /// which previews the name again.
    #[test]
    fn a_disconnect_after_the_request_aborts_and_never_asks_again() {
        let mut protocol = protocol();
        protocol.connected(CHOSEN, DeviceMode::Blank);
        assert_eq!(asks(protocol.poll()), ["preview frosty", "enter backup"]);

        protocol.disconnected(CHOSEN);
        assert!(matches!(
            protocol.is_complete(),
            Some(crate::Completion::Abort { .. })
        ));
        protocol.connected(CHOSEN, DeviceMode::Blank);
        assert!(protocol.poll().is_empty());
    }

    /// A phase the device entered in this protocol, for the tests.
    fn entered_phase(protocol: &EnterPhysicalBackup) -> restoration::PhysicalBackupPhase {
        use frostsnap_core::schnorr_fun::{
            frost::ShareImage,
            fun::{marker::*, Point, Scalar},
        };
        restoration::PhysicalBackupPhase {
            backup: frostsnap_core::message::EnteredPhysicalBackup {
                enter_physical_id: protocol.enter_physical_id,
                share_image: ShareImage {
                    index: Scalar::<Secret, NonZero>::one().public(),
                    image: Point::random(&mut rand::thread_rng()).mark_zero(),
                },
            },
            from: CHOSEN,
        }
    }

    /// An unplug or reconnect drops the backup on the device, so the device holds the phase only
    /// from the entry until then.
    #[test]
    fn the_device_holds_the_phase_from_its_entry_until_it_goes() {
        let mut protocol = protocol();
        protocol.connected(CHOSEN, DeviceMode::Blank);
        protocol.poll();
        let phase = entered_phase(&protocol);
        assert!(!protocol.holds(&phase));

        protocol.process_to_user_message(CoordinatorToUserMessage::Restoration(
            restoration::ToUserRestoration::PhysicalBackupEntered(Box::new(phase)),
        ));
        assert!(protocol.holds(&phase));
        assert!(!protocol.holds(&entered_phase(&protocol)));

        protocol.disconnected(CHOSEN);
        assert!(!protocol.holds(&phase));
    }

    /// Leaving ends the entry. Only its own device needs a Cancel, which the caller sends, so
    /// the entry doesn't cancel every device.
    #[test]
    fn leaving_ends_the_entry_without_cancelling_every_device() {
        let mut protocol = protocol();
        protocol.connected(CHOSEN, DeviceMode::Blank);
        protocol.poll();
        assert!(protocol.is_complete().is_none());

        protocol.leave();
        assert!(matches!(
            protocol.is_complete(),
            Some(crate::Completion::Abort {
                send_cancel_to_all_devices: false
            })
        ));
    }

    /// An entry left before its first poll never asks the device, or the device would sit on an
    /// entry screen nothing waits for.
    #[test]
    fn an_entry_left_before_its_request_never_sends_it() {
        let mut protocol = protocol();
        protocol.connected(CHOSEN, DeviceMode::Blank);
        protocol.leave();
        assert!(protocol.poll().is_empty());
    }

    /// The Cancel sent on leaving drops the backup on the device, so nothing may save its phase.
    #[test]
    fn a_left_entry_no_longer_holds_its_phase() {
        let mut protocol = protocol();
        protocol.connected(CHOSEN, DeviceMode::Blank);
        protocol.poll();
        let phase = entered_phase(&protocol);
        protocol.process_to_user_message(CoordinatorToUserMessage::Restoration(
            restoration::ToUserRestoration::PhysicalBackupEntered(Box::new(phase)),
        ));
        assert!(protocol.holds(&phase));

        protocol.leave();
        assert!(!protocol.holds(&phase));
    }
}
