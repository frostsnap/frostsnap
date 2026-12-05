use std::{collections::BTreeSet, sync};

use frostsnap_core::{coordinator::CoordinatorToUserMessage, DeviceId};

use crate::UiProtocol;

pub struct WaitForToUserMessage<F> {
    callback: F,
    cancel_on_disconnected: BTreeSet<DeviceId>,
    finished: Option<bool>,
    sender: Option<sync::mpsc::SyncSender<bool>>,
}

pub type Waiter = sync::mpsc::Receiver<bool>;

impl<F> WaitForToUserMessage<F> {
    /// Ends the wait without the message and tells the waiting caller.
    fn stop(&mut self) {
        self.finished.get_or_insert(false);
        if let Some(sender) = self.sender.take() {
            // The caller may have stopped waiting already.
            let _ = sender.send(false);
        }
    }

    pub fn new(devices: impl IntoIterator<Item = DeviceId>, callback: F) -> (Self, Waiter) {
        let (sender, recv) = sync::mpsc::sync_channel(1);
        (
            Self {
                callback,
                cancel_on_disconnected: devices.into_iter().collect(),
                finished: None,
                sender: Some(sender),
            },
            recv,
        )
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
            self.stop();
        }
    }

    /// A cancel, such as the one after a failed write, wakes the waiting caller.
    fn cancel(&mut self) {
        self.stop();
    }

    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        let res = (self.callback)(message);
        if res {
            self.finished.get_or_insert(true);
            if let Some(sender) = self.sender.take() {
                sender.send(true).unwrap();
            }
        }
        res
    }

    fn poll(&mut self) -> Vec<frostsnap_comms::CoordinatorSendMessage> {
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
mod tests {
    use super::*;
    use crate::UiStack;

    #[test]
    fn aborting_the_stack_wakes_the_waiting_caller() {
        let (wait, waiter) = WaitForToUserMessage::new([], |_| false);
        let mut stack = UiStack::default();
        stack.push(wait);
        let _ = stack.abort_all("Saving failed");
        assert_eq!(waiter.try_recv(), Ok(false));
    }
}
