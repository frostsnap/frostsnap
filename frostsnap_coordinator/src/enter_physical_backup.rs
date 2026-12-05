use frostsnap_comms::{CoordinatorSendBody, CoordinatorSendMessage};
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
    sent_req: bool,
    connected: bool,
    entered: Option<restoration::PhysicalBackupPhase>,
    saved: bool,
    /// Set once another protocol took the device's save. A closed entry sends no more states.
    closed: bool,
    abort: Option<String>,
}

impl EnterPhysicalBackup {
    pub fn new(sink: impl Sink<EnterPhysicalBackupState>, chosen_device: DeviceId) -> Self {
        let enter_physical_id = EnterPhysicalId::new(&mut rand::thread_rng());
        Self {
            sink: Box::new(sink),
            enter_physical_id,
            chosen_device,
            sent_req: false,
            connected: false,
            entered: None,
            saved: false,
            closed: false,
            abort: None,
        }
    }

    /// Whether `device_id` entered a backup here that it still holds: the entry wasn't aborted, as
    /// on an unplug, which powers the device off and loses the backup.
    pub fn holds_entered_backup(&self, device_id: DeviceId) -> bool {
        device_id == self.chosen_device && self.entered.is_some() && self.abort.is_none()
    }

    /// Records that the chosen device saved its backup, when another protocol waited for the
    /// device's answer and took the message. Without this the entry stays open, and aborting it
    /// later sends every device a cancel. The caller acts on the save itself, and the entry sends
    /// no more states. A saved state makes the sink take the device list and the coordinator, and
    /// until the worker's next cleanup the entry can hear of a device or an abort from a caller
    /// that holds either lock.
    pub fn backup_saved(&mut self, device_id: DeviceId) {
        if device_id == self.chosen_device {
            self.saved = true;
            self.closed = true;
        }
    }

    pub fn emit_state(&self) {
        if self.closed {
            return;
        }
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

    fn abort_with(&mut self, reason: &str) {
        self.abort = Some(reason.into());
        self.emit_state();
    }

    fn is_complete(&self) -> Option<crate::Completion> {
        if self.saved {
            Some(crate::Completion::Success)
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
        if !self.sent_req && self.connected {
            self.sent_req = true;
            return vec![CoordinatorSendMessage::to(
                self.chosen_device,
                CoordinatorSendBody::Core(CoordinatorToDeviceMessage::Restoration(
                    CoordinatorRestoration::EnterPhysicalBackup {
                        enter_physical_id: self.enter_physical_id,
                    },
                )),
            )];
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
                restoration::ToUserRestoration::PhysicalBackupSaved { device_id, .. }
                | restoration::ToUserRestoration::RemotePhysicalBackupSaved { device_id, .. },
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
mod tests {
    use super::*;
    use crate::UiStack;
    use std::sync::{Arc, Mutex};

    #[test]
    fn aborting_the_stack_tells_the_user_why() {
        let states = Arc::new(Mutex::new(Vec::new()));
        let seen = states.clone();
        let sink = ().inspect(move |state: &EnterPhysicalBackupState| {
            seen.lock().unwrap().push(state.abort.clone())
        });
        let mut stack = UiStack::default();
        stack.push(EnterPhysicalBackup::new(sink, DeviceId([2; 33])));
        let _ = stack.abort_all("Saving failed");
        assert_eq!(
            states.lock().unwrap().last().cloned().flatten().as_deref(),
            Some("Saving failed")
        );
    }

    #[test]
    fn a_save_another_protocol_waited_for_completes_the_entry() {
        let states = Arc::new(Mutex::new(Vec::new()));
        let seen = states.clone();
        let sink = ().inspect(move |state: &EnterPhysicalBackupState| {
            seen.lock().unwrap().push(state.saved)
        });
        let mut entry = EnterPhysicalBackup::new(sink, DeviceId([2; 33]));

        entry.backup_saved(DeviceId([3; 33]));
        assert!(entry.is_complete().is_none(), "another device's save");

        entry.backup_saved(DeviceId([2; 33]));
        assert!(matches!(
            entry.is_complete(),
            Some(crate::Completion::Success)
        ));
        assert!(
            states.lock().unwrap().is_empty(),
            "the sink isn't called under the stack's lock"
        );
        entry.connected(DeviceId([3; 33]), crate::DeviceMode::Ready);
        entry.disconnected(DeviceId([2; 33]));
        entry.abort_with("Saving failed");
        assert!(
            states.lock().unwrap().is_empty(),
            "a saved entry calls no sink when it hears of a device or an abort"
        );
        assert!(matches!(
            entry.is_complete(),
            Some(crate::Completion::Success)
        ));
    }

    #[test]
    fn an_entry_holds_its_backup_until_the_device_is_unplugged() {
        use frostsnap_core::coordinator::restoration::PhysicalBackupPhase;
        use frostsnap_core::message::EnteredPhysicalBackup;
        use frostsnap_core::schnorr_fun::frost::ShareImage;
        use frostsnap_core::schnorr_fun::fun::{marker::*, Point};

        let device = DeviceId([2; 33]);
        let mut entry = EnterPhysicalBackup::new((), device);
        entry.connected(device, crate::DeviceMode::Ready);
        assert!(!entry.holds_entered_backup(device), "nothing entered yet");

        let phase = PhysicalBackupPhase {
            backup: EnteredPhysicalBackup {
                enter_physical_id: entry.enter_physical_id,
                share_image: ShareImage {
                    index: frostsnap_core::schnorr_fun::frost::ShareIndex::from(
                        core::num::NonZeroU32::new(1).unwrap(),
                    ),
                    image: Point::<Normal, Public, Zero>::zero(),
                },
            },
            from: device,
        };
        assert!(
            entry.process_to_user_message(CoordinatorToUserMessage::Restoration(
                restoration::ToUserRestoration::PhysicalBackupEntered(Box::new(phase)),
            ))
        );
        assert!(entry.holds_entered_backup(device));
        assert!(!entry.holds_entered_backup(DeviceId([3; 33])));

        entry.disconnected(device);
        assert!(
            !entry.holds_entered_backup(device),
            "an unplug loses the backup"
        );
    }
}
