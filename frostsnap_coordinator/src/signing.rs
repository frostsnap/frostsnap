use frostsnap_comms::CoordinatorSendMessage;
use frostsnap_core::{
    coordinator::{
        ActiveSignSession, CoordinatorSend, CoordinatorToUserMessage,
        CoordinatorToUserSigningMessage, RequestDeviceSign,
    },
    message::EncodedSignature,
    DeviceId, KeyId, SignSessionId,
};
use std::collections::BTreeSet;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use tracing::{event, Level};

use crate::{Completion, DeviceMode, UiProtocol};

/// What a signing session's owner can ask of its dispatcher. The owner keeps the `Sender`;
/// dropping it ends the session.
pub enum DispatcherCommand {
    SendSignRequest(Box<RequestDeviceSign>),
    Cancel,
}

pub struct SigningDispatcher {
    pub key_id: KeyId,
    pub session_id: SignSessionId,
    pub finished_signatures: Option<Vec<EncodedSignature>>,
    pub targets: BTreeSet<DeviceId>,
    pub got_signatures: BTreeSet<DeviceId>,
    pub sink: Box<dyn crate::Sink<SigningState>>,
    pub aborted: Option<String>,
    pub connected_but_need_request: BTreeSet<DeviceId>,
    /// Devices it waits to ask that haven't answered a nonce top-up in time
    not_responding: BTreeSet<DeviceId>,
    pub outbox_to_devices: Vec<CoordinatorSendMessage>,
    commands: Receiver<DispatcherCommand>,
}

impl SigningDispatcher {
    pub fn new(
        targets: BTreeSet<DeviceId>,
        key_id: KeyId,
        session_id: SignSessionId,
        sink: Box<dyn crate::Sink<SigningState>>,
    ) -> (Self, Sender<DispatcherCommand>) {
        Self::with_progress(targets, Default::default(), key_id, session_id, sink)
    }

    pub fn restore_signing_session(
        active_sign_session: &ActiveSignSession,
        sink: Box<dyn crate::Sink<SigningState>>,
    ) -> (Self, Sender<DispatcherCommand>) {
        Self::with_progress(
            active_sign_session.init.nonces.keys().cloned().collect(),
            active_sign_session.received_from().collect(),
            active_sign_session.key_id,
            active_sign_session.session_id(),
            sink,
        )
    }

    fn with_progress(
        targets: BTreeSet<DeviceId>,
        got_signatures: BTreeSet<DeviceId>,
        key_id: KeyId,
        session_id: SignSessionId,
        sink: Box<dyn crate::Sink<SigningState>>,
    ) -> (Self, Sender<DispatcherCommand>) {
        let (sender, commands) = channel();
        let dispatcher = Self {
            targets,
            key_id,
            session_id,
            got_signatures,
            finished_signatures: None,
            sink,
            aborted: None,
            connected_but_need_request: Default::default(),
            not_responding: Default::default(),
            outbox_to_devices: Default::default(),
            commands,
        };
        (dispatcher, sender)
    }

    pub fn set_signature_received(&mut self, from: DeviceId) {
        self.got_signatures.insert(from);
    }

    pub fn emit_state(&mut self) {
        let waiting = |devices: &BTreeSet<DeviceId>| match self.is_complete() {
            Some(_) => vec![],
            None => devices.iter().cloned().collect(),
        };
        let state = SigningState {
            session_id: self.session_id,
            got_shares: self.got_signatures.iter().cloned().collect(),
            needed_from: self.targets.iter().cloned().collect(),
            finished_signatures: self.finished_signatures.clone(),
            aborted: self.aborted.clone(),
            connected_but_need_request: waiting(&self.connected_but_need_request),
            not_responding: waiting(&self.not_responding),
        };
        self.sink.send(state);
    }

    /// Takes in the devices that haven't answered a nonce top-up in time. It can't ask them to
    /// sign until they answer or are plugged back in. Returns whether that changed which of the
    /// devices it waits to ask are stuck, so the state needs sending again.
    pub fn set_not_responding(&mut self, devices: BTreeSet<DeviceId>) -> bool {
        let stuck: BTreeSet<_> = devices
            .intersection(&self.connected_but_need_request)
            .copied()
            .collect();
        let changed = stuck != self.not_responding;
        self.not_responding = stuck;
        changed
    }

    fn send_sign_request(&mut self, sign_req: RequestDeviceSign) {
        if self.connected_but_need_request.remove(&sign_req.device_id) {
            self.not_responding.remove(&sign_req.device_id);
            self.outbox_to_devices.push(
                CoordinatorSend::from(sign_req)
                    .try_into()
                    .expect("sign_req goes to devices"),
            );
            self.emit_state();
        }
    }

    /// Returns whether this changed anything: a session that already finished keeps its
    /// outcome.
    fn abort(&mut self, reason: &str) -> bool {
        let changed = self.is_complete().is_none();
        if changed {
            self.aborted = Some(reason.into());
        }
        changed
    }
}

impl UiProtocol for SigningDispatcher {
    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        if let CoordinatorToUserMessage::Signing(message) = message {
            match message {
                CoordinatorToUserSigningMessage::GotShare { from, session_id } => {
                    if session_id != self.session_id {
                        return false;
                    }
                    if self.got_signatures.insert(from) {
                        // A share can come from a device that was waiting to be asked, such as
                        // one that signed before its session was reopened.
                        self.connected_but_need_request.remove(&from);
                        self.not_responding.remove(&from);
                        self.emit_state()
                    }
                }
                CoordinatorToUserSigningMessage::Signed {
                    signatures,
                    session_id,
                } => {
                    if session_id != self.session_id {
                        return false;
                    }
                    self.finished_signatures = Some(signatures);
                    event!(Level::INFO, "received signatures from all devices");
                    self.emit_state();
                }
            }
            true
        } else {
            false
        }
    }

    fn disconnected(&mut self, device_id: DeviceId) {
        self.connected_but_need_request.remove(&device_id);
        self.not_responding.remove(&device_id);
        self.emit_state();
    }

    fn connected(&mut self, device_id: DeviceId, state: DeviceMode) {
        if !self.got_signatures.contains(&device_id)
            && self.targets.contains(&device_id)
            && state == DeviceMode::Ready
        {
            self.connected_but_need_request.insert(device_id);
            self.emit_state();
        }
    }

    fn is_complete(&self) -> Option<Completion> {
        if self.finished_signatures.is_some() {
            Some(Completion::Success)
        } else if self.aborted.is_some() {
            Some(Completion::Abort {
                send_cancel_to_all_devices: true,
            })
        } else {
            None
        }
    }

    fn poll(&mut self) -> Vec<CoordinatorSendMessage> {
        // A cancel drops requests queued ahead of it in the same poll: the devices are about to
        // be told to cancel, and a request sent first would only flash up on them.
        loop {
            match self.commands.try_recv() {
                Ok(DispatcherCommand::SendSignRequest(sign_req)) => {
                    self.send_sign_request(*sign_req)
                }
                Ok(DispatcherCommand::Cancel) => {
                    self.outbox_to_devices.clear();
                    if self.abort("Signing canceled") {
                        self.emit_state();
                    }
                    break;
                }
                // The owner is gone, so there is nobody to tell.
                Err(TryRecvError::Disconnected) => {
                    self.outbox_to_devices.clear();
                    self.abort("signing session handle dropped");
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        core::mem::take(&mut self.outbox_to_devices)
    }

    fn cancel(&mut self) {
        if self.abort("Signing canceled") {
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

#[derive(Clone, Debug)]
pub struct SigningState {
    pub session_id: SignSessionId,
    pub got_shares: Vec<DeviceId>,
    pub needed_from: Vec<DeviceId>,
    pub finished_signatures: Option<Vec<EncodedSignature>>,
    pub aborted: Option<String>,
    pub connected_but_need_request: Vec<DeviceId>,
    /// Devices it waits to ask that haven't answered a nonce top-up in time. Unplugging one and
    /// plugging it back in lets it be asked.
    pub not_responding: Vec<DeviceId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Sink, UiStack};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Recorded(Arc<Mutex<Vec<SigningState>>>);

    impl Sink<SigningState> for Recorded {
        fn send(&self, state: SigningState) {
            self.0.lock().unwrap().push(state);
        }
    }

    impl Recorded {
        fn last(&self) -> SigningState {
            self.0
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("emitted a state")
        }

        fn count(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    const DEVICE: DeviceId = DeviceId([2; 33]);
    const SESSION: SignSessionId = SignSessionId([1; 32]);

    fn dispatcher() -> (SigningDispatcher, Sender<DispatcherCommand>, Recorded) {
        let recorded = Recorded::default();
        let (dispatcher, commands) = SigningDispatcher::new(
            [DEVICE].into(),
            KeyId([0; 32]),
            SESSION,
            Box::new(recorded.clone()),
        );
        (dispatcher, commands, recorded)
    }

    #[test]
    fn a_device_that_signed_is_no_longer_waited_on() {
        let (mut dispatcher, _commands, states) = dispatcher();
        dispatcher.connected(DEVICE, DeviceMode::Ready);
        assert!(dispatcher.set_not_responding([DEVICE].into()));

        dispatcher.process_to_user_message(CoordinatorToUserMessage::Signing(
            CoordinatorToUserSigningMessage::GotShare {
                from: DEVICE,
                session_id: SESSION,
            },
        ));

        let state = states.last();
        assert_eq!(state.got_shares, [DEVICE]);
        assert!(state.connected_but_need_request.is_empty());
        assert!(state.not_responding.is_empty());
    }

    #[test]
    fn dropping_the_sender_aborts_the_session_without_emitting() {
        let (dispatcher, commands, states) = dispatcher();
        let mut stack = UiStack::default();
        stack.push(dispatcher);
        stack.connected(DEVICE, DeviceMode::Ready);
        let emitted = states.count();

        drop(commands);
        stack.poll();

        assert!(stack.clean_finished());
        assert_eq!(states.count(), emitted);
        assert!(stack.get_mut::<SigningDispatcher>().is_none());
    }

    #[test]
    fn an_aborted_session_asks_for_no_requests() {
        let (mut dispatcher, _commands, states) = dispatcher();
        dispatcher.connected(DEVICE, DeviceMode::Ready);
        assert_eq!(states.last().connected_but_need_request, vec![DEVICE]);

        dispatcher.cancel();

        assert!(states.last().aborted.is_some());
        assert!(states.last().connected_but_need_request.is_empty());
    }

    #[test]
    fn cancel_after_signing_keeps_the_success() {
        let (mut dispatcher, commands, states) = dispatcher();
        dispatcher.process_to_user_message(CoordinatorToUserMessage::Signing(
            CoordinatorToUserSigningMessage::Signed {
                signatures: vec![],
                session_id: SESSION,
            },
        ));

        commands.send(DispatcherCommand::Cancel).unwrap();
        dispatcher.poll();

        assert!(matches!(
            dispatcher.is_complete(),
            Some(Completion::Success)
        ));
        assert!(states.last().aborted.is_none());
    }
}
