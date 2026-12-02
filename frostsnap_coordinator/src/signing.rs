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
    pub outbox_to_devices: Vec<CoordinatorSendMessage>,
    /// When true, completion fires as soon as `got_signatures` covers every local target,
    /// without waiting for a combined `Signed` message.
    complete_on_all_shares: bool,
    commands: Receiver<DispatcherCommand>,
}

impl SigningDispatcher {
    pub fn new(
        targets: BTreeSet<DeviceId>,
        key_id: KeyId,
        session_id: SignSessionId,
        sink: Box<dyn crate::Sink<SigningState>>,
    ) -> (Self, Sender<DispatcherCommand>) {
        Self::with_progress(targets, Default::default(), key_id, session_id, sink, false)
    }

    /// Dispatcher for a remote signing session where other shares live on remote coordinators.
    /// Completes once every local target device has produced its share.
    pub fn new_remote(
        targets: BTreeSet<DeviceId>,
        key_id: KeyId,
        session_id: SignSessionId,
        got_signatures: BTreeSet<DeviceId>,
        sink: Box<dyn crate::Sink<SigningState>>,
    ) -> (Self, Sender<DispatcherCommand>) {
        Self::with_progress(targets, got_signatures, key_id, session_id, sink, true)
    }

    pub fn restore_signing_session(
        active_sign_session: &ActiveSignSession,
        sink: Box<dyn crate::Sink<SigningState>>,
    ) -> (Self, Sender<DispatcherCommand>) {
        Self::with_progress(
            active_sign_session
                .init
                .local_nonces
                .keys()
                .cloned()
                .collect(),
            active_sign_session.received_from().collect(),
            active_sign_session.key_id,
            active_sign_session.session_id(),
            sink,
            false,
        )
    }

    fn with_progress(
        targets: BTreeSet<DeviceId>,
        got_signatures: BTreeSet<DeviceId>,
        key_id: KeyId,
        session_id: SignSessionId,
        sink: Box<dyn crate::Sink<SigningState>>,
        complete_on_all_shares: bool,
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
            outbox_to_devices: Default::default(),
            complete_on_all_shares,
            commands,
        };
        (dispatcher, sender)
    }

    pub fn set_signature_received(&mut self, from: DeviceId) {
        self.got_signatures.insert(from);
    }

    pub fn emit_state(&mut self) {
        let state = SigningState {
            session_id: self.session_id,
            got_shares: self.got_signatures.iter().cloned().collect(),
            needed_from: self.targets.iter().cloned().collect(),
            finished_signatures: self.finished_signatures.clone(),
            aborted: self.aborted.clone(),
            connected_but_need_request: match self.is_complete() {
                Some(_) => vec![],
                None => self.connected_but_need_request.iter().cloned().collect(),
            },
        };
        self.sink.send(state);
    }

    fn send_sign_request(&mut self, sign_req: RequestDeviceSign) {
        if self.connected_but_need_request.remove(&sign_req.device_id) {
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
    fn abort_with(&mut self, reason: &str) {
        self.outbox_to_devices.clear();
        if self.abort(reason) {
            self.emit_state();
        }
    }

    fn process_to_user_message(&mut self, message: CoordinatorToUserMessage) -> bool {
        if let CoordinatorToUserMessage::Signing(message) = message {
            match message {
                CoordinatorToUserSigningMessage::GotShare {
                    from, session_id, ..
                } => {
                    if session_id != self.session_id {
                        return false;
                    }
                    if self.got_signatures.insert(from) {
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
        if self.finished_signatures.is_some()
            || (self.complete_on_all_shares
                && !self.targets.is_empty()
                && self.targets.is_subset(&self.got_signatures))
        {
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

    /// These tests cover the dispatcher's bookkeeping of which devices answered. Core checks
    /// every share before the dispatcher sees it (`recv_remote_signature_share`) and again when
    /// combining, so the shares here are placeholders.
    fn dummy_shares() -> frostsnap_core::coordinator::ParticipantSignatureShares {
        frostsnap_core::coordinator::ParticipantSignatureShares {
            share_index: frostsnap_core::schnorr_fun::frost::ShareIndex::from(
                core::num::NonZeroU32::new(1).unwrap(),
            ),
            signature_shares: vec![],
        }
    }

    #[test]
    fn remote_session_completes_when_all_target_shares_arrive() {
        let device_a = DeviceId([2; 33]);
        let device_b = DeviceId([3; 33]);
        let recorded = Recorded::default();
        let (mut dispatcher, commands) = SigningDispatcher::new_remote(
            [device_a, device_b].into(),
            KeyId([0; 32]),
            SESSION,
            Default::default(),
            Box::new(recorded.clone()),
        );

        dispatcher.connected(device_a, DeviceMode::Ready);
        dispatcher.connected(device_b, DeviceMode::Ready);
        assert!(dispatcher.is_complete().is_none());

        dispatcher.process_to_user_message(CoordinatorToUserMessage::Signing(
            CoordinatorToUserSigningMessage::GotShare {
                session_id: SESSION,
                from: device_a,
                shares: dummy_shares(),
            },
        ));
        assert!(dispatcher.is_complete().is_none());

        dispatcher.process_to_user_message(CoordinatorToUserMessage::Signing(
            CoordinatorToUserSigningMessage::GotShare {
                session_id: SESSION,
                from: device_b,
                shares: dummy_shares(),
            },
        ));
        assert!(matches!(
            dispatcher.is_complete(),
            Some(Completion::Success)
        ));
        assert!(recorded.last().finished_signatures.is_none());
        assert!(recorded.last().connected_but_need_request.is_empty());

        commands.send(DispatcherCommand::Cancel).unwrap();
        dispatcher.poll();
        assert!(matches!(
            dispatcher.is_complete(),
            Some(Completion::Success)
        ));
        assert!(recorded.last().aborted.is_none());
    }

    #[test]
    fn remote_session_with_empty_targets_does_not_complete() {
        let recorded = Recorded::default();
        let (dispatcher, _commands) = SigningDispatcher::new_remote(
            Default::default(),
            KeyId([0; 32]),
            SESSION,
            Default::default(),
            Box::new(recorded),
        );
        assert!(dispatcher.is_complete().is_none());
    }

    #[test]
    fn remote_session_pre_populated_shares_complete_immediately() {
        let recorded = Recorded::default();
        let (dispatcher, _commands) = SigningDispatcher::new_remote(
            [DEVICE].into(),
            KeyId([0; 32]),
            SESSION,
            [DEVICE].into(),
            Box::new(recorded),
        );
        assert!(matches!(
            dispatcher.is_complete(),
            Some(Completion::Success)
        ));
    }
}
