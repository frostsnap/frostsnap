use std::{collections::BTreeSet, sync};

use frostsnap_core::{coordinator::CoordinatorToUserMessage, DeviceId};

use crate::UiProtocol;

pub struct WaitForToUserMessage<F> {
    callback: F,
    cancel_on_disconnected: BTreeSet<DeviceId>,
    /// One of `cancel_on_disconnected` went. The wait only fails at the next `poll`, which the
    /// worker does after delivering the messages that arrived with the disconnect: one of them may
    /// be the message, sent just before the device went.
    disconnected: bool,
    finished: Option<bool>,
    sender: Option<sync::mpsc::SyncSender<bool>>,
}

pub type Waiter = sync::mpsc::Receiver<bool>;

impl<F> WaitForToUserMessage<F> {
    pub fn new(devices: impl IntoIterator<Item = DeviceId>, callback: F) -> (Self, Waiter) {
        let (sender, recv) = sync::mpsc::sync_channel(1);
        (
            Self {
                callback,
                cancel_on_disconnected: devices.into_iter().collect(),
                disconnected: false,
                finished: None,
                sender: Some(sender),
            },
            recv,
        )
    }

    fn finish(&mut self, found: bool) {
        if let Some(sender) = self.sender.take() {
            self.finished = Some(found);
            sender.send(found).unwrap();
        }
    }
}

impl<F> UiProtocol for WaitForToUserMessage<F>
where
    F: FnMut(CoordinatorToUserMessage) -> bool + Send + 'static,
{
    fn is_complete(&self) -> Option<crate::Completion> {
        match self.finished {
            Some(false) => Some(crate::Completion::Abort {
                send_cancel_to_all_devices: false,
            }),
            Some(true) => Some(crate::Completion::Success),
            None => None,
        }
    }

    fn disconnected(&mut self, id: frostsnap_core::DeviceId) {
        if self.cancel_on_disconnected.contains(&id) {
            self.disconnected = true;
        }
    }

    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        let res = (self.callback)(message);
        if res {
            self.finish(true);
        }
        res
    }

    fn poll(&mut self) -> Vec<frostsnap_comms::CoordinatorSendMessage> {
        if self.disconnected {
            self.finish(false);
        }
        vec![]
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_core::{
        coordinator::restoration::ToUserRestoration, schnorr_fun::frost::ShareIndex, RestorationId,
    };

    const TARGET: DeviceId = DeviceId([1; 33]);

    fn saved(device_id: DeviceId) -> CoordinatorToUserMessage {
        CoordinatorToUserMessage::Restoration(ToUserRestoration::PhysicalBackupSaved {
            device_id,
            restoration_id: RestorationId([2; 16]),
            share_index: ShareIndex::try_from(1u32).unwrap(),
        })
    }

    fn waiter() -> (impl UiProtocol, Waiter) {
        WaitForToUserMessage::new([TARGET], |message| {
            matches!(
                message,
                CoordinatorToUserMessage::Restoration(ToUserRestoration::PhysicalBackupSaved {
                    device_id,
                    ..
                }) if device_id == TARGET
            )
        })
    }

    #[test]
    fn confirmation_ends_the_wait() {
        let (mut waiting, result) = waiter();
        waiting.process_to_user_message(saved(TARGET));
        assert_eq!(result.try_recv(), Ok(true));
        assert!(matches!(
            waiting.is_complete(),
            Some(crate::Completion::Success)
        ));
    }

    #[test]
    fn disconnect_ends_the_wait_once_the_poll_is_done() {
        let (mut waiting, result) = waiter();
        waiting.disconnected(DeviceId([3; 33]));
        waiting.poll();
        assert!(
            result.try_recv().is_err(),
            "another device's disconnect ended it"
        );

        waiting.disconnected(TARGET);
        waiting.poll();
        assert_eq!(result.try_recv(), Ok(false));
        assert!(matches!(
            waiting.is_complete(),
            Some(crate::Completion::Abort { .. })
        ));
    }

    /// The worker hands over disconnects as it reads them but device messages only after, so a
    /// confirmation sent just before the device went arrives after its disconnect (#661).
    #[test]
    fn confirmation_from_the_same_poll_as_the_disconnect_counts() {
        let (mut waiting, result) = waiter();
        waiting.disconnected(TARGET);
        waiting.process_to_user_message(saved(TARGET));
        waiting.poll();
        assert_eq!(result.try_recv(), Ok(true));
    }
}
