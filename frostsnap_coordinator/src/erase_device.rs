use frostsnap_comms::{CommsMisc, CoordinatorSendBody, CoordinatorSendMessage};
use frostsnap_core::DeviceId;
use std::borrow::BorrowMut;

use crate::{Completion, DeviceMode, Sink, UiProtocol};

#[derive(Clone, Debug, PartialEq)]
pub enum EraseDeviceState {
    /// Waiting for user to confirm erase on device
    WaitingForConfirmation,
    /// Device confirmed erase has started (first sector erased)
    Confirmed,
    /// Device disconnected before confirming. It may have started erasing all the same: its
    /// confirmation can be lost on the way out. A device that started finishes the erase when it
    /// next powers on, and comes back blank.
    Disconnected,
    /// Device wasn't connected when the request was due, so the request never went out and
    /// nothing was erased.
    NotConnected,
}

pub struct EraseDevice {
    target_device: DeviceId,
    target: Presence,
    sent_request: bool,
    confirmed: bool,
    /// Cancelled by the user.
    aborted: bool,
    /// Ended because the target wasn't there.
    ended: bool,
    sink: Box<dyn Sink<EraseDeviceState>>,
}

/// What the protocol has heard about the target device.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Presence {
    NotSeen,
    Connected,
    /// It disconnected, and that sticks even if it reconnects: a device that rebooted has lost the
    /// erase prompt, so it will never confirm.
    Left,
}

impl EraseDevice {
    pub fn new(target_device: DeviceId, sink: impl Sink<EraseDeviceState> + 'static) -> Self {
        Self {
            target_device,
            target: Presence::NotSeen,
            sent_request: false,
            confirmed: false,
            aborted: false,
            ended: false,
            sink: Box::new(sink),
        }
    }
}

impl UiProtocol for EraseDevice {
    fn cancel(&mut self) {
        self.aborted = true;
    }

    fn is_complete(&self) -> Option<Completion> {
        if self.confirmed {
            Some(Completion::Success)
        } else if self.aborted {
            // The user cancelled in the app, so the device's prompt has to go too.
            Some(Completion::Abort {
                send_cancel_to_all_devices: true,
            })
        } else if self.ended {
            Some(Completion::Abort {
                send_cancel_to_all_devices: false,
            })
        } else {
            None
        }
    }

    fn connected(&mut self, id: DeviceId, _state: DeviceMode) {
        if id == self.target_device && self.target == Presence::NotSeen {
            self.target = Presence::Connected;
        }
    }

    fn disconnected(&mut self, id: DeviceId) {
        if id == self.target_device {
            self.target = Presence::Left;
        }
    }

    fn poll(&mut self) -> Vec<CoordinatorSendMessage> {
        if self.is_complete().is_some() {
            return vec![];
        }
        // Acted on here rather than in `disconnected`: the messages that came in with a disconnect
        // are handled before this poll, so a confirmation among them has already won.
        if self.target != Presence::Connected {
            self.ended = true;
            self.sink.send(if self.sent_request {
                EraseDeviceState::Disconnected
            } else {
                EraseDeviceState::NotConnected
            });
            return vec![];
        }
        if self.sent_request {
            return vec![];
        }
        self.sent_request = true;
        self.sink.send(EraseDeviceState::WaitingForConfirmation);
        vec![CoordinatorSendMessage::to(
            self.target_device,
            CoordinatorSendBody::DataErase,
        )]
    }

    fn process_comms_message(&mut self, from: DeviceId, message: CommsMisc) -> bool {
        if from == self.target_device && matches!(message, CommsMisc::EraseConfirmed) {
            if self.is_complete().is_some() {
                return true;
            }
            self.confirmed = true;
            self.sink.send(EraseDeviceState::Confirmed);
            true
        } else {
            false
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self.borrow_mut()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::UiStack;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<EraseDeviceState>>>);

    impl Sink<EraseDeviceState> for Recorder {
        fn send(&self, state: EraseDeviceState) {
            self.0.lock().unwrap().push(state);
        }
    }

    impl Recorder {
        fn states(&self) -> Vec<EraseDeviceState> {
            self.0.lock().unwrap().clone()
        }
    }

    const TARGET: DeviceId = DeviceId([1; 33]);
    const OTHER: DeviceId = DeviceId([2; 33]);

    /// The protocol as `start_protocol` sets it up while the target is connected.
    fn started_erase() -> (EraseDevice, Recorder) {
        let recorder = Recorder::default();
        let mut erase = EraseDevice::new(TARGET, recorder.clone());
        erase.connected(TARGET, DeviceMode::Ready);
        (erase, recorder)
    }

    fn requested_erase() -> (EraseDevice, Recorder) {
        let (mut erase, recorder) = started_erase();
        let sent = erase.poll();
        assert_eq!(sent.len(), 1);
        (erase, recorder)
    }

    /// The device can start erasing and reset before its confirmation gets out. The app must hear
    /// that the erase may have started rather than wait for a confirmation that never comes.
    #[test]
    fn target_disconnecting_before_confirming_ends_the_erase() {
        let (mut erase, recorder) = requested_erase();

        erase.disconnected(TARGET);
        assert!(erase.poll().is_empty());

        assert_eq!(
            recorder.states(),
            [
                EraseDeviceState::WaitingForConfirmation,
                EraseDeviceState::Disconnected
            ]
        );
        assert!(matches!(
            erase.is_complete(),
            Some(Completion::Abort {
                send_cancel_to_all_devices: false
            })
        ));
    }

    /// The coordinator hears of a disconnect before it handles the messages that came in with it.
    /// A confirmation among them means the erase started, so it must win.
    #[test]
    fn confirmation_arriving_with_the_disconnect_wins() {
        let (mut erase, recorder) = requested_erase();

        erase.disconnected(TARGET);
        assert!(erase.process_comms_message(TARGET, CommsMisc::EraseConfirmed));
        assert!(erase.poll().is_empty());

        assert_eq!(
            recorder.states(),
            [
                EraseDeviceState::WaitingForConfirmation,
                EraseDeviceState::Confirmed
            ]
        );
        assert!(matches!(erase.is_complete(), Some(Completion::Success)));
    }

    #[test]
    fn target_not_connected_at_the_start_ends_the_erase_unsent() {
        let recorder = Recorder::default();
        let mut erase = EraseDevice::new(TARGET, recorder.clone());

        assert!(
            erase.poll().is_empty(),
            "nothing to send to a device that isn't there"
        );

        assert_eq!(recorder.states(), [EraseDeviceState::NotConnected]);
        assert!(erase.is_complete().is_some());
    }

    #[test]
    fn target_disconnecting_before_the_request_goes_out_ends_the_erase_unsent() {
        let (mut erase, recorder) = started_erase();

        erase.disconnected(TARGET);

        assert!(
            erase.poll().is_empty(),
            "nothing to send to a device that's gone"
        );
        assert_eq!(recorder.states(), [EraseDeviceState::NotConnected]);
        assert!(erase.is_complete().is_some());
    }

    /// A device that rebooted lost the erase prompt, so it will never confirm.
    #[test]
    fn target_coming_back_before_the_poll_still_ends_the_erase() {
        let (mut erase, recorder) = requested_erase();

        erase.disconnected(TARGET);
        erase.connected(TARGET, DeviceMode::Ready);
        assert!(erase.poll().is_empty());

        assert_eq!(
            recorder.states(),
            [
                EraseDeviceState::WaitingForConfirmation,
                EraseDeviceState::Disconnected
            ]
        );
    }

    #[test]
    fn another_device_disconnecting_changes_nothing() {
        let (mut erase, recorder) = requested_erase();

        erase.disconnected(OTHER);
        assert!(erase.poll().is_empty());

        assert_eq!(
            recorder.states(),
            [EraseDeviceState::WaitingForConfirmation]
        );
        assert!(erase.is_complete().is_none());
    }

    fn is_request(message: &CoordinatorSendMessage) -> bool {
        matches!(message.message_body, CoordinatorSendBody::DataErase)
    }

    /// The app's Cancel goes through `cancel_protocol`, which cancels the stack. The erase must
    /// leave the stack, dropping its sink so the app's stream ends, and the device must be told to
    /// cancel too.
    #[test]
    fn cancelling_ends_the_erase_and_cancels_the_device() {
        let (erase, recorder) = requested_erase();
        let mut stack = UiStack::default();
        stack.push(erase);

        assert!(stack.cancel_all(), "the device must still get its Cancel");
        assert_eq!(
            Arc::strong_count(&recorder.0),
            1,
            "the sink must be dropped, which ends the app's stream"
        );

        stack.disconnected(TARGET);
        assert!(stack.poll().is_empty());
        assert_eq!(
            recorder.states(),
            [EraseDeviceState::WaitingForConfirmation],
            "a cancelled erase must not report a disconnect"
        );
    }

    /// `cancel_protocol` sends the Cancel when `cancel_all` asks for it, before it returns, so it
    /// goes out ahead of anything an erase the user starts next sends. Nothing of the cancelled
    /// erase may follow, or it would dismiss the new prompt.
    #[test]
    fn nothing_of_a_cancelled_erase_follows_a_new_request() {
        let (first, _first_recorder) = requested_erase();
        let mut stack = UiStack::default();
        stack.push(first);

        assert!(stack.cancel_all(), "the Cancel must go out straight away");
        let (second, second_recorder) = started_erase();
        stack.push(second);
        let sent = stack.poll();

        assert!(
            matches!(sent.as_slice(), [request] if is_request(request)),
            "only the new request may go out after the Cancel"
        );
        stack.process_comms_message(TARGET, CommsMisc::EraseConfirmed);
        assert_eq!(
            second_recorder.states(),
            [
                EraseDeviceState::WaitingForConfirmation,
                EraseDeviceState::Confirmed
            ]
        );
    }

    #[test]
    fn a_confirmation_after_cancelling_and_starting_again_reaches_only_the_new_erase() {
        let (first, first_recorder) = requested_erase();
        let mut stack = UiStack::default();
        stack.push(first);
        assert!(stack.cancel_all());

        let (second, second_recorder) = requested_erase();
        stack.push(second);
        stack.process_comms_message(TARGET, CommsMisc::EraseConfirmed);
        stack.disconnected(TARGET);
        assert!(stack.poll().is_empty());

        assert_eq!(
            first_recorder.states(),
            [EraseDeviceState::WaitingForConfirmation]
        );
        assert_eq!(
            second_recorder.states(),
            [
                EraseDeviceState::WaitingForConfirmation,
                EraseDeviceState::Confirmed
            ]
        );
    }

    /// A confirmed device disconnects when it resets at the end of the erase. That is the erase
    /// finishing, not an interruption.
    #[test]
    fn disconnecting_after_confirming_changes_nothing() {
        let (mut erase, recorder) = requested_erase();
        assert!(erase.process_comms_message(TARGET, CommsMisc::EraseConfirmed));

        erase.disconnected(TARGET);
        assert!(erase.poll().is_empty());

        assert_eq!(
            recorder.states(),
            [
                EraseDeviceState::WaitingForConfirmation,
                EraseDeviceState::Confirmed
            ]
        );
        assert!(matches!(erase.is_complete(), Some(Completion::Success)));
    }
}
