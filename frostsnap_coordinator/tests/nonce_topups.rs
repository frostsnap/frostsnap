//! Nonce top-ups against core devices: topping up in the background, and "Preparing signature…"
//! when signing can't start without one.
//!
//! The rig plays the app's worker loop and the devices: it delivers messages, and a device's
//! nonce work finishes only when a test finishes it, so tests can act while it's still running.

use frostsnap_coordinator::{
    firmware::FirmwareFeatures,
    frostsnap_core::{
        coordinator::{
            BeginKeygen, CoordinatorSend, CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
            FrostCoordinator,
        },
        device::{
            DevicePrf, DeviceToUserMessage, FrostSigner, KeyPurpose, SignPhase1, NONCE_BATCH_SIZE,
        },
        device_nonces::NonceJobBatch,
        message::{
            signing::{CoordinatorSigning, DeviceSigning},
            CoordinatorToDeviceMessage, DeviceSend, DeviceToCoordinatorMessage,
        },
        nonce_stream::NonceStreamSegment,
        schnorr_fun::{binonce::NonceKeyPair, frost::Fingerprint},
        AccessStructureRef, DeviceId, SignSessionId, SymmetricKey, WireSignTask,
    },
    nonce_replenish::{NonceReplenishProtocol, NonceReplenishState, Standing},
    nonce_topup::{nonces_after_top_up, NonceTopups, ANSWER_TIMEOUT, IDLE_GRACE, N_NONCE_STREAMS},
    signing::{DispatcherCommand, SigningDispatcher, SigningState},
    wait_for_single_device::WaitForSingleDevice,
    Completion, DeviceMode, Sink, UiProtocol, UiStack,
};
use rand::{rngs::StdRng, SeedableRng};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{mpsc::Sender, Arc, Mutex},
    time::{Duration, Instant},
};

const WALLET_KEY: SymmetricKey = SymmetricKey([7; 32]);
const DEVICE_SLOTS: usize = 8;
/// A cheap keygen proof of work, as frostsnap_core's own tests use.
const FINGERPRINT: Fingerprint = Fingerprint {
    bits_per_coeff: 2,
    max_bits_total: 6,
    tag: "test",
};
/// Firmware older than v0.1.0 made nonces ten at a time.
const OLD_NONCE_BATCH_SIZE: u32 = 10;
/// How often the app's worker loop runs
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct Prf;

impl DevicePrf for Prf {
    fn prf(&mut self, message: &[&[u8]]) -> [u8; 32] {
        let mut hash = Sha256::new();
        for part in message {
            hash.update(part);
        }
        hash.finalize().into()
    }
}

#[derive(Clone)]
struct Collect<T>(Arc<Mutex<Vec<T>>>);

impl<T> Default for Collect<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T: Send + 'static> Sink<T> for Collect<T> {
    fn send(&self, state: T) {
        self.0.lock().unwrap().push(state);
    }
}

impl<T: Clone> Collect<T> {
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn last(&self) -> T {
        self.0
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a state was sent")
    }
}

enum Wire {
    ToDevice(DeviceId, CoordinatorToDeviceMessage),
    /// A device's message, and the port it arrives on
    ToApp(DeviceId, String, DeviceToCoordinatorMessage),
}

/// The port devices are plugged into unless a test moves them
const PORT: &str = "usb0";

struct Rig {
    coordinator: FrostCoordinator,
    devices: BTreeMap<DeviceId, FrostSigner>,
    plugged: BTreeSet<DeviceId>,
    /// Plugged in and named, so the app knows them
    registered: BTreeSet<DeviceId>,
    /// The port each device is plugged into
    ports: BTreeMap<DeviceId, String>,
    /// Devices the app asks without a request id, as it asks firmware from before request ids
    no_request_ids: BTreeSet<DeviceId>,
    /// The id of the last nonce request each device was sent, if it had one
    request_ids: BTreeMap<DeviceId, Option<u64>>,
    topups: NonceTopups,
    ui_stack: UiStack,
    wire: VecDeque<Wire>,
    /// Nonce work a device has taken on and not finished. A newer request replaces it, as on a
    /// device.
    jobs: BTreeMap<DeviceId, NonceJobBatch>,
    /// The signing request each device is showing
    prompts: BTreeMap<DeviceId, SignPhase1>,
    /// What the app holds of the signing session it started last. A session ends when this is
    /// dropped.
    signing: Option<Sender<DispatcherCommand>>,
    wallet: Option<AccessStructureRef>,
    now: Instant,
    rng: StdRng,
}

impl Rig {
    fn new(batch_sizes: &[u32]) -> Self {
        let mut rng = StdRng::seed_from_u64(42);
        let mut coordinator = FrostCoordinator::new();
        coordinator.keygen_fingerprint = FINGERPRINT;
        let mut no_request_ids = BTreeSet::new();
        let devices = batch_sizes
            .iter()
            .map(|&batch_size| {
                let mut device = FrostSigner::new_random_with_nonce_batch_size(
                    &mut rng,
                    DEVICE_SLOTS,
                    batch_size,
                );
                device.keygen_fingerprint = FINGERPRINT;
                // Firmware that makes smaller batches is from before request ids too.
                if batch_size < NONCE_BATCH_SIZE {
                    no_request_ids.insert(device.device_id());
                }
                (device.device_id(), device)
            })
            .collect::<BTreeMap<_, _>>();
        Self {
            coordinator,
            plugged: devices.keys().copied().collect(),
            registered: BTreeSet::new(),
            ports: BTreeMap::new(),
            no_request_ids,
            request_ids: BTreeMap::new(),
            devices,
            topups: NonceTopups::default(),
            ui_stack: UiStack::default(),
            wire: Default::default(),
            jobs: Default::default(),
            prompts: Default::default(),
            signing: None,
            wallet: None,
            now: Instant::now(),
            rng,
        }
    }

    fn ids(&self) -> Vec<DeviceId> {
        self.devices.keys().copied().collect()
    }

    /// Makes a 1-of-n wallet over `devices`, while they're plugged in but not yet named.
    fn keygen(&mut self, devices: &[DeviceId]) {
        let begin = BeginKeygen::new(
            devices.to_vec(),
            1,
            "wallet".into(),
            KeyPurpose::Test,
            &mut self.rng,
        );
        let sends = self.coordinator.begin_keygen(begin, &mut self.rng).unwrap();
        for send in sends {
            self.app_send(send);
        }
        self.deliver();
        assert!(self.wallet.is_some(), "keygen finished");
    }

    /// The device is named, so it registers with the app.
    fn register(&mut self, id: DeviceId, firmware_is_current: bool) {
        self.registered.insert(id);
        let port = self.port_of(id);
        let features = FirmwareFeatures {
            nonce_request_ids: !self.no_request_ids.contains(&id),
            ..FirmwareFeatures::all()
        };
        self.topups
            .connected(id, firmware_is_current, features, port);
        self.ui_stack.connected(id, DeviceMode::Ready);
    }

    fn plug(&mut self, id: DeviceId, firmware_is_current: bool) {
        self.plugged.insert(id);
        self.register(id, firmware_is_current);
    }

    fn plug_into(&mut self, id: DeviceId, port: &str, firmware_is_current: bool) {
        self.ports.insert(id, port.to_string());
        self.plug(id, firmware_is_current);
    }

    fn port_of(&self, id: DeviceId) -> String {
        self.ports
            .get(&id)
            .cloned()
            .unwrap_or_else(|| PORT.to_string())
    }

    /// The device resets: unfinished nonce work and the request on its screen are gone.
    fn unplug(&mut self, id: DeviceId) {
        self.plugged.remove(&id);
        self.registered.remove(&id);
        self.jobs.remove(&id);
        self.prompts.remove(&id);
        self.topups.disconnected(id);
        self.ui_stack.disconnected(id);
    }

    fn push(&mut self, mut protocol: impl UiProtocol) {
        for &id in &self.registered {
            protocol.connected(id, DeviceMode::Ready);
        }
        self.ui_stack.push(protocol);
    }

    fn wait(&mut self, time: Duration) {
        self.now += time;
    }

    /// One pass of the app's worker loop. Returns the devices asked for nonces.
    fn poll(&mut self) -> Vec<DeviceId> {
        self.wait(POLL_INTERVAL);
        let sends = self.topups.poll(
            &self.coordinator,
            &mut self.ui_stack,
            self.now,
            &mut self.rng,
        );
        let mut asked = vec![];
        for send in sends {
            if let CoordinatorSend::ToDevice {
                message: CoordinatorToDeviceMessage::Signing(request),
                destinations,
            } = &send
            {
                let (request_id, streams) = match request {
                    CoordinatorSigning::OpenNonceStreams(open) => (None, &open.streams),
                    CoordinatorSigning::OpenNonceStreams2 {
                        request_id,
                        streams,
                    } => (Some(*request_id), streams),
                    CoordinatorSigning::RequestSign(_) => unreachable!("top-ups don't sign"),
                };
                assert_eq!(streams.len(), 1, "one stream per request");
                for &id in destinations {
                    self.request_ids.insert(id, request_id);
                    asked.push(id);
                }
            }
            self.app_send(send);
        }
        let _ = self.ui_stack.clean_finished();
        asked
    }

    fn deliver(&mut self) {
        while let Some(wire) = self.wire.pop_front() {
            match wire {
                Wire::ToDevice(id, message) => {
                    if !self.plugged.contains(&id) {
                        continue;
                    }
                    assert!(
                        !(self.no_request_ids.contains(&id)
                            && matches!(
                                message,
                                CoordinatorToDeviceMessage::Signing(
                                    CoordinatorSigning::OpenNonceStreams2 { .. }
                                )
                            )),
                        "firmware from before request ids can't read one"
                    );
                    let device = self.devices.get_mut(&id).unwrap();
                    let sends = device
                        .recv_coordinator_message(message, &mut self.rng)
                        .unwrap();
                    for send in sends {
                        self.device_send(id, send);
                    }
                }
                Wire::ToApp(id, port, message) => {
                    if let DeviceToCoordinatorMessage::Signing(signing) = &message {
                        if let Some((request_id, segments)) = signing.as_nonce_response() {
                            if !self.topups.accept_answer(id, &port, request_id, segments) {
                                continue;
                            }
                        }
                    }
                    let sends = self.coordinator.recv_device_message(id, message).unwrap();
                    for send in sends {
                        self.app_send(send);
                    }
                }
            }
        }
        let _ = self.ui_stack.clean_finished();
    }

    fn device_send(&mut self, id: DeviceId, send: DeviceSend) {
        match send {
            DeviceSend::ToCoordinator(message) => {
                let port = self.port_of(id);
                self.wire.push_back(Wire::ToApp(id, port, *message))
            }
            DeviceSend::ToUser(message) => match *message {
                DeviceToUserMessage::CheckKeyGen { phase } => {
                    let device = self.devices.get_mut(&id).unwrap();
                    let ack = device.keygen_ack(*phase, &mut Prf, &mut self.rng).unwrap();
                    for send in ack {
                        self.device_send(id, send);
                    }
                }
                DeviceToUserMessage::NonceJobs(batch) => {
                    self.jobs.insert(id, batch);
                }
                DeviceToUserMessage::SignatureRequest { phase } => {
                    self.prompts.insert(id, *phase);
                }
                _ => {}
            },
        }
    }

    /// Routes what the core coordinator sends, like the app's worker loop.
    fn app_send(&mut self, send: CoordinatorSend) {
        match send {
            CoordinatorSend::ToDevice {
                message,
                destinations,
            } => {
                for id in destinations {
                    self.wire.push_back(Wire::ToDevice(id, message.clone()));
                }
            }
            CoordinatorSend::ToUser(CoordinatorToUserMessage::ReplenishedNonces { .. }) => {}
            CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                keygen_id,
                inner:
                    CoordinatorToUserKeyGenMessage::KeyGenAck {
                        all_acks_received: true,
                        ..
                    },
            }) => {
                let finalize = self
                    .coordinator
                    .finalize_keygen(keygen_id, WALLET_KEY, &mut self.rng)
                    .unwrap();
                self.wallet = Some(finalize.access_structure_ref);
                for send in finalize {
                    self.app_send(send);
                }
            }
            CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen { .. }) => {}
            CoordinatorSend::ToUser(message) => self.ui_stack.process_to_user_message(message),
        }
    }

    /// The device finishes its nonce work and answers.
    fn finish_nonces(&mut self, id: DeviceId) {
        let answer = self.answer_later(id);
        self.arrive(id, answer);
    }

    /// The device finishes its nonce work, and its answer is held up on the way, on the port it
    /// was plugged into then.
    fn answer_later(&mut self, id: DeviceId) -> (String, DeviceToCoordinatorMessage) {
        let mut batch = self.jobs.remove(&id).expect("device is making nonces");
        batch.run_until_finished(&mut Prf);
        (self.port_of(id), batch.into_response().into())
    }

    /// An answer with `segments` to the last request the device was sent, which echoes its id
    fn answer_with(
        &self,
        id: DeviceId,
        segments: Vec<NonceStreamSegment>,
    ) -> (String, DeviceToCoordinatorMessage) {
        let request_id = self.request_ids[&id];
        let answer = DeviceSigning::nonce_response(request_id, segments);
        (self.port_of(id), answer.into())
    }

    fn arrive(&mut self, id: DeviceId, (port, message): (String, DeviceToCoordinatorMessage)) {
        self.wire.push_back(Wire::ToApp(id, port, message));
        self.deliver();
    }

    /// Runs the worker loop and the devices, once the app is idle, until no one has anything
    /// left to do.
    fn settle(&mut self) {
        self.wait(IDLE_GRACE);
        for _ in 0..100 {
            let asked = self.poll();
            self.deliver();
            let working: Vec<_> = self.jobs.keys().copied().collect();
            if asked.is_empty() && working.is_empty() {
                return;
            }
            for id in working {
                self.finish_nonces(id);
            }
        }
        panic!("top-ups never settled");
    }

    /// Nonces on each stream signing may use, fullest first
    fn streams(&self, id: DeviceId) -> Vec<u32> {
        let mut streams: Vec<u32> = self
            .coordinator
            .nonces_available(id)
            .values()
            .copied()
            .collect();
        streams.sort_unstable_by(|a, b| b.cmp(a));
        streams
    }

    fn ready_to_sign(&self, id: DeviceId, nonces: u32) -> bool {
        self.topups.ready_to_sign(&self.coordinator, id, nonces)
    }

    fn prepare(&mut self, devices: &[DeviceId], nonces: u32) -> Collect<NonceReplenishState> {
        let states = Collect::default();
        let protocol =
            NonceReplenishProtocol::new(devices.iter().copied().collect(), nonces, states.clone());
        protocol.emit_state();
        self.push(protocol);
        states
    }

    /// Prepares `devices` and lets them answer until preparing ends. Returns its last state and
    /// how many requests went out.
    fn prepare_to_the_end(
        &mut self,
        devices: &[DeviceId],
        nonces: u32,
    ) -> (NonceReplenishState, usize) {
        let states = self.prepare(devices, nonces);
        let mut requests = 0;
        for _ in 0..100 {
            if self.ui_stack.is_empty() {
                return (states.last(), requests);
            }
            requests += self.poll().len();
            self.deliver();
            for id in self.jobs.keys().copied().collect::<Vec<_>>() {
                self.finish_nonces(id);
            }
        }
        panic!("preparing never ended");
    }

    fn start_signing(&mut self, devices: &[DeviceId]) -> (SignSessionId, Collect<SigningState>) {
        let wallet = self.wallet.unwrap();
        let devices: BTreeSet<_> = devices.iter().copied().collect();
        let task = WireSignTask::Test {
            message: "hello".into(),
        };
        let session = self
            .coordinator
            .start_sign(wallet, task, &devices, &mut self.rng)
            .unwrap();
        let states = Collect::default();
        let (signing, commands) =
            SigningDispatcher::new(devices, wallet.key_id, session, Box::new(states.clone()));
        self.signing = Some(commands);
        self.push(signing);
        (session, states)
    }

    /// Asks a device to sign, holding the request back while it's still making nonces, like the
    /// app.
    fn request_signature(&mut self, id: DeviceId, session: SignSessionId) -> bool {
        if self.topups.is_busy(id) {
            return false;
        }
        let request = self
            .coordinator
            .request_device_sign(session, id, WALLET_KEY);
        let command = DispatcherCommand::SendSignRequest(Box::new(request.clone()));
        self.signing.as_ref().unwrap().send(command).unwrap();
        // Delivered below, from the core's own message.
        let _ = self.ui_stack.poll();
        self.app_send(request.into());
        self.deliver();
        true
    }

    /// The user confirms the signing request on the device.
    fn confirm(&mut self, id: DeviceId) {
        let phase = self.prompts.remove(&id).expect("device shows a request");
        let device = self.devices.get_mut(&id).unwrap();
        let sends = device
            .sign_ack(phase, &mut Prf)
            .expect("device signs with nonces it still has");
        for send in sends {
            self.device_send(id, send);
        }
        self.deliver();
    }

    /// The user leaves the signing screen before the device signs, and the session is dropped.
    fn abandon_signing(&mut self, session: SignSessionId) {
        let _ = self.ui_stack.cancel_all();
        self.prompts.clear();
        self.coordinator.cancel_sign_session(session);
    }

    fn sign(&mut self, id: DeviceId) {
        let (session, _) = self.start_signing(&[id]);
        assert!(self.request_signature(id, session));
        self.confirm(id);
        assert!(self.ui_stack.is_empty(), "signing finished");
    }
}

fn wallet_of_one() -> (Rig, DeviceId) {
    let mut rig = Rig::new(&[NONCE_BATCH_SIZE]);
    let [device] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[device]);
    (rig, device)
}

const FULL: [u32; N_NONCE_STREAMS] = [NONCE_BATCH_SIZE; N_NONCE_STREAMS];

#[test]
fn connecting_a_ready_device_tops_up_its_streams() {
    let (mut rig, device) = wallet_of_one();
    assert!(rig.streams(device).is_empty());

    rig.register(device, true);
    assert_eq!(rig.poll(), [device]);
    rig.settle();

    assert_eq!(rig.streams(device), FULL);
    assert!(rig.ready_to_sign(device, NONCE_BATCH_SIZE));
}

/// A full device makes no nonces when it's plugged back in. It's only asked about the stream it
/// would sign with, once, so signing doesn't have to wait for the answer.
#[test]
fn a_full_device_is_only_asked_about_its_stream() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();

    rig.unplug(device);
    rig.plug(device, true);
    assert!(!rig.ready_to_sign(device, 1));
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    assert!(rig.jobs.is_empty(), "it made no nonces");
    assert!(rig.poll().is_empty());
    assert_eq!(rig.streams(device), FULL);
    assert!(rig.ready_to_sign(device, 1));
}

#[test]
fn a_device_gets_one_request_at_a_time() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    assert!(rig.topups.is_busy(device));
    assert!(rig.poll().is_empty(), "nothing more until it answers");
    rig.finish_nonces(device);
    assert!(!rig.topups.is_busy(device));
    assert_eq!(rig.poll(), [device]);
}

#[test]
fn no_top_up_while_a_protocol_uses_the_device() {
    let (mut rig, device) = wallet_of_one();
    rig.push(WaitForSingleDevice::new(()));
    rig.register(device, true);
    assert!(rig.poll().is_empty());

    let _ = rig.ui_stack.cancel_all();
    assert!(rig.poll().is_empty(), "not straight away");
    rig.wait(IDLE_GRACE);
    assert_eq!(rig.poll(), [device]);
}

#[test]
fn no_top_up_while_signing() {
    let mut rig = Rig::new(&[NONCE_BATCH_SIZE, NONCE_BATCH_SIZE]);
    let [signer, other] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[signer, other]);
    rig.register(signer, true);
    rig.settle();

    let (session, _) = rig.start_signing(&[signer]);
    rig.register(other, true);
    assert!(rig.poll().is_empty());

    assert!(rig.request_signature(signer, session));
    rig.confirm(signer);
    assert!(rig.ui_stack.is_empty());
    rig.wait(IDLE_GRACE);
    assert_eq!(rig.poll(), [other]);
}

#[test]
fn no_top_up_for_out_of_date_firmware() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, false);
    assert!(rig.poll().is_empty());
    assert!(rig.streams(device).is_empty());
}

#[test]
fn no_top_up_for_a_device_outside_the_apps_wallets() {
    let mut rig = Rig::new(&[NONCE_BATCH_SIZE, NONCE_BATCH_SIZE]);
    let [member, stranger] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[member]);
    rig.register(stranger, true);
    assert!(rig.poll().is_empty());
}

#[test]
fn an_interrupted_top_up_resumes_on_the_next_connect() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.poll();
    rig.deliver();
    rig.finish_nonces(device);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    rig.unplug(device);
    assert!(rig.poll().is_empty());
    assert_eq!(rig.streams(device), [NONCE_BATCH_SIZE]);

    rig.plug(device, true);
    rig.settle();
    assert_eq!(rig.streams(device), FULL);
}

/// The answer to a top-up starts where the device was when it was asked. Had a signing request
/// used that stream in the meantime, the answer would give the used nonces back to the app, and
/// the device would refuse the next signing request on that stream.
#[test]
fn a_sign_request_waits_for_a_device_still_topping_up() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    // A request the device never signed leaves the first stream short, so it's topped up next.
    let (abandoned, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, abandoned));
    rig.abandon_signing(abandoned);
    rig.wait(IDLE_GRACE);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    let (session, states) = rig.start_signing(&[device]);
    assert!(!rig.request_signature(device, session), "held back");
    rig.finish_nonces(device);
    let emitted = states.len();
    assert!(rig.poll().is_empty(), "nothing more while signing");
    assert!(
        states.len() > emitted,
        "the signing screen is told to ask again"
    );
    assert!(states.last().connected_but_need_request.contains(&device));
    assert!(rig.request_signature(device, session));
    rig.confirm(device);

    rig.sign(device);
}

/// Signing waits for a device that is still topping up. Once it has had a minute to answer, the
/// signing screen says it isn't responding, and plugging it back in lets it sign.
#[test]
fn signing_says_when_a_device_doesnt_answer_its_top_up() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    let (abandoned, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, abandoned));
    rig.abandon_signing(abandoned);
    rig.wait(IDLE_GRACE);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    let (session, states) = rig.start_signing(&[device]);
    assert!(!rig.request_signature(device, session), "held back");
    rig.wait(ANSWER_TIMEOUT - POLL_INTERVAL * 2);
    rig.poll();
    assert!(states.last().not_responding.is_empty(), "not yet");
    rig.wait(POLL_INTERVAL * 2);
    assert!(rig.poll().is_empty(), "not asked again");
    assert_eq!(states.last().not_responding, [device]);
    assert!(!rig.request_signature(device, session), "still held back");

    rig.unplug(device);
    rig.plug(device, true);
    rig.poll();
    assert!(states.last().not_responding.is_empty());
    assert!(states.last().connected_but_need_request.contains(&device));
    assert!(rig.request_signature(device, session));
    rig.confirm(device);
    assert!(rig.ui_stack.is_empty(), "signed");
}

/// A device that answers after it was said not to respond is asked to sign as usual.
#[test]
fn a_late_answer_lets_signing_go_on() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    rig.finish_nonces(device);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    let (session, states) = rig.start_signing(&[device]);
    rig.wait(ANSWER_TIMEOUT);
    rig.poll();
    assert_eq!(states.last().not_responding, [device]);

    rig.finish_nonces(device);
    rig.poll();
    assert!(states.last().not_responding.is_empty());
    assert!(rig.request_signature(device, session));
    rig.confirm(device);
    assert!(rig.ui_stack.is_empty(), "signed");
}

/// A device asked to sign as soon as its late answer lands, before a poll has looked at it, isn't
/// shown as not responding any more.
#[test]
fn asking_a_device_to_sign_clears_not_responding() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    rig.finish_nonces(device);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    let (session, states) = rig.start_signing(&[device]);
    rig.wait(ANSWER_TIMEOUT);
    rig.poll();
    assert_eq!(states.last().not_responding, [device]);

    rig.finish_nonces(device);
    assert!(rig.request_signature(device, session));
    assert!(states.last().not_responding.is_empty());
}

/// A request the device never signed leaves its session open, and the app leaves its stream
/// alone. Coming back to the session asks the device again, and it signs.
#[test]
fn a_session_left_open_still_signs() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    let (session, states) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, session));
    let _ = rig.ui_stack.cancel_all();
    rig.prompts.clear();

    assert_eq!(
        rig.streams(device).len(),
        N_NONCE_STREAMS - 1,
        "one is held"
    );
    rig.wait(IDLE_GRACE);
    assert!(rig.poll().is_empty(), "its stream waits for the session");

    let open = rig.coordinator.active_signing_sessions_by_ssid()[&session].clone();
    let (signing, commands) = SigningDispatcher::restore_signing_session(&open, Box::new(states));
    rig.signing = Some(commands);
    rig.push(signing);
    assert!(rig.request_signature(device, session));
    rig.confirm(device);
    assert!(rig.ui_stack.is_empty(), "signed");
    rig.sign(device);
}

#[test]
fn signing_with_nonces_starts_at_once() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();

    assert!(rig.ready_to_sign(device, 1));
    rig.sign(device);
}

#[test]
fn preparing_waits_for_a_top_up_already_running() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    assert!(
        !rig.ready_to_sign(device, 1),
        "still making its first nonces"
    );

    let states = rig.prepare(&[device], 1);
    assert!(rig.poll().is_empty(), "not asked twice");
    rig.finish_nonces(device);
    assert!(rig.poll().is_empty(), "its answer was enough");
    assert!(states.last().is_finished());
}

#[test]
fn signing_without_nonces_prepares_then_signs() {
    let (mut rig, device) = wallet_of_one();
    // Out of date, so nothing was topped up in the background.
    rig.register(device, false);
    assert!(!rig.ready_to_sign(device, 1));

    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    assert!(!states.last().is_finished());
    rig.finish_nonces(device);
    assert!(rig.poll().is_empty());

    let state = states.last();
    assert!(state.is_finished());
    assert!(!state.abort);
    assert!(rig.ui_stack.is_empty(), "preparing is over");
    // Only what this signature needs was made. The rest can wait.
    assert_eq!(rig.streams(device), [NONCE_BATCH_SIZE]);
    rig.sign(device);
}

/// "Preparing signature…" hands over to signing without a background top-up starting in
/// between, which would hold back the device's signing request.
#[test]
fn signing_straight_after_preparing_isnt_held_up() {
    let (mut rig, device) = wallet_of_one();
    let states = rig.prepare(&[device], 1);
    rig.register(device, true);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    rig.finish_nonces(device);
    assert!(rig.poll().is_empty());
    assert!(states.last().is_finished());
    assert!(rig.ui_stack.is_empty());

    assert!(
        rig.poll().is_empty(),
        "no top-up in the moment before signing"
    );
    rig.sign(device);

    rig.settle();
    assert_eq!(rig.streams(device), FULL, "the rest is topped up once idle");
}

#[test]
fn preparing_waits_for_the_device_to_be_plugged_in() {
    let (mut rig, device) = wallet_of_one();
    rig.unplug(device);

    let states = rig.prepare(&[device], 1);
    assert_eq!(states.last().unplugged, [device]);
    assert!(rig.poll().is_empty());

    rig.plug(device, false);
    assert!(states.last().unplugged.is_empty());
    assert_eq!(rig.poll(), [device]);
}

#[test]
fn cancel_while_preparing_signature() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, false);
    let states = rig.prepare(&[device], 1);
    rig.poll();
    rig.deliver();

    let send_cancel_to_devices = rig.ui_stack.cancel_all();
    assert!(
        !send_cancel_to_devices,
        "the devices have nothing to cancel"
    );
    assert!(states.last().abort);
    assert!(rig.ui_stack.is_empty());

    // The device's answer still counts, and it isn't asked twice meanwhile.
    assert!(rig.poll().is_empty());
    rig.finish_nonces(device);
    assert!(rig.ready_to_sign(device, 1));
}

/// Unplugging a device that is still preparing asks for it back, and its top-up starts over
/// once it's plugged in again.
#[test]
fn unplug_while_preparing_signature() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, false);
    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    rig.unplug(device);
    let state = states.last();
    assert!(!state.abort);
    assert_eq!(state.unplugged, [device]);
    assert!(!rig.ui_stack.is_empty(), "still preparing");

    rig.plug(device, false);
    assert_eq!(rig.poll(), [device], "the top-up starts over");
    rig.deliver();
    rig.finish_nonces(device);
    rig.poll();
    assert!(states.last().is_finished());
}

/// Firmware with smaller batches can't sign as many inputs at once. Preparing ends with a message rather
/// than handing signing a device that will be refused, and doesn't ask it forever.
#[test]
fn preparing_ends_when_a_device_cant_make_enough() {
    let mut rig = Rig::new(&[OLD_NONCE_BATCH_SIZE]);
    let [device] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[device]);
    rig.register(device, false);

    let (state, requests) = rig.prepare_to_the_end(&[device], OLD_NONCE_BATCH_SIZE + 1);
    assert_eq!(state.short, [device]);
    assert!(!state.is_finished());
    assert_eq!(rig.streams(device), [OLD_NONCE_BATCH_SIZE; N_NONCE_STREAMS]);
    assert_eq!(
        requests,
        2 * N_NONCE_STREAMS,
        "each stream once for its batch, once more that it turned down"
    );

    let (state, requests) = rig.prepare_to_the_end(&[device], OLD_NONCE_BATCH_SIZE);
    assert!(state.is_finished(), "what it can sign is ready");
    assert_eq!(requests, 0);
}

/// Once signing uses a stream the device turned down, it can be refilled again.
#[test]
fn a_declined_stream_is_asked_again_once_signing_uses_it() {
    let mut rig = Rig::new(&[OLD_NONCE_BATCH_SIZE]);
    let [device] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[device]);
    rig.register(device, false);
    rig.prepare_to_the_end(&[device], OLD_NONCE_BATCH_SIZE + 1);
    // Requests it never signed use up a stream it turned down.
    for _ in 0..OLD_NONCE_BATCH_SIZE {
        let (session, _) = rig.start_signing(&[device]);
        assert!(rig.request_signature(device, session));
        rig.abandon_signing(session);
    }
    assert_eq!(rig.streams(device).len(), N_NONCE_STREAMS - 1);

    let (state, requests) = rig.prepare_to_the_end(&[device], OLD_NONCE_BATCH_SIZE);
    assert!(state.is_finished());
    assert_eq!(requests, 0, "the other streams can sign it");
    let (state, requests) = rig.prepare_to_the_end(&[device], OLD_NONCE_BATCH_SIZE + 1);
    assert_eq!(state.short, [device]);
    assert_eq!(requests, 1, "the used one is refilled");
    assert_eq!(rig.streams(device), [OLD_NONCE_BATCH_SIZE; N_NONCE_STREAMS]);
}

/// A short stream an open signing session holds can't sign anything new, so preparing opens a
/// stream that can before it refills the held one.
#[test]
fn preparing_opens_a_stream_signing_can_use() {
    let mut rig = Rig::new(&[OLD_NONCE_BATCH_SIZE]);
    let [device] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[device]);
    rig.register(device, false);
    rig.prepare(&[device], 1);
    rig.poll();
    rig.deliver();
    rig.finish_nonces(device);
    rig.poll();
    // A request it never signed leaves its only stream short and held.
    let (session, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, session));
    let _ = rig.ui_stack.cancel_all();
    rig.prompts.clear();
    assert!(!rig.ready_to_sign(device, 1));

    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    rig.finish_nonces(device);
    rig.poll();
    assert!(states.last().is_finished());
    assert_eq!(rig.streams(device), [OLD_NONCE_BATCH_SIZE]);
    rig.sign(device);
}

/// An upstream device keeps a downstream device's queued messages across a reset, so an answer
/// can land after a reconnect, once the app has asked the device to sign. It would rewind the
/// stream over the nonces the device just signed with.
#[test]
fn an_answer_nobody_is_waiting_for_is_ignored() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    // A request it never signed leaves a stream short, so it's topped up next.
    let (abandoned, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, abandoned));
    rig.abandon_signing(abandoned);
    rig.wait(IDLE_GRACE);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    let late = rig.answer_later(device);

    rig.unplug(device);
    rig.plug(device, true);
    let (session, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, session));
    rig.confirm(device);
    rig.arrive(device, late);

    rig.sign(device);
}

/// On a phone with one cable the user swaps devices. Preparing says to keep a device plugged in
/// while it works, and only then asks for the next.
#[test]
fn preparing_says_which_device_to_keep_plugged_in() {
    let mut rig = Rig::new(&[NONCE_BATCH_SIZE, NONCE_BATCH_SIZE]);
    let [first, second] = rig.ids()[..] else {
        unreachable!()
    };
    rig.keygen(&[first, second]);
    rig.unplug(second);
    rig.register(first, false);
    let states = rig.prepare(&[first, second], 1);
    assert_eq!(rig.poll(), [first]);
    rig.deliver();
    let state = states.last();
    assert_eq!(state.working, [first]);
    assert_eq!(state.unplugged, [second]);

    rig.finish_nonces(first);
    rig.poll();
    let state = states.last();
    assert!(state.working.is_empty());
    assert_eq!(state.ready, [first]);
    assert_eq!(state.unplugged, [second]);

    rig.unplug(first);
    rig.plug(second, false);
    assert_eq!(rig.poll(), [second]);
    assert_eq!(states.last().working, [second]);
    rig.deliver();
    rig.finish_nonces(second);
    rig.poll();
    assert!(states.last().is_finished());
}

/// A device that never answers isn't asked again, because a second answer could land after a
/// signing request. Preparing ends with a message, and signing stays held until it answers or is
/// plugged back in.
#[test]
fn preparing_ends_when_a_device_doesnt_answer() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, false);
    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();

    rig.wait(ANSWER_TIMEOUT - POLL_INTERVAL * 2);
    rig.poll();
    assert!(states.last().not_responding.is_empty(), "not yet");
    rig.wait(POLL_INTERVAL * 2);
    assert!(rig.poll().is_empty());
    assert_eq!(states.last().not_responding, [device]);
    assert!(rig.ui_stack.is_empty(), "preparing is over");
    assert!(rig.topups.is_busy(device), "signing is still held");

    let states = rig.prepare(&[device], 1);
    assert!(rig.poll().is_empty(), "not asked twice");
    assert_eq!(states.last().not_responding, [device]);

    rig.finish_nonces(device);
    assert!(!rig.topups.is_busy(device));
    let (state, requests) = rig.prepare_to_the_end(&[device], 1);
    assert!(state.is_finished());
    assert_eq!(requests, 0);
}

/// A device holding a share that has lost its name isn't asked for nonces until it's named, so
/// preparing ends with a message.
#[test]
fn an_unnamed_device_ends_preparing() {
    let device = DeviceId([1; 33]);
    let states = Collect::default();
    let mut protocol = NonceReplenishProtocol::new([device].into(), 1, states.clone());
    protocol.emit_state();
    assert_eq!(states.last().unplugged, [device]);

    protocol.connected(device, DeviceMode::Blank);
    let state = states.last();
    assert_eq!(state.unnamed, [device]);
    assert!(state.unplugged.is_empty());
    assert!(matches!(
        protocol.is_complete(),
        Some(Completion::Abort { .. })
    ));
}

/// A device that already has enough is ready whether it's plugged in or not.
#[test]
fn a_device_with_enough_needs_no_plugging_in() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    rig.unplug(device);

    let (state, requests) = rig.prepare_to_the_end(&[device], 1);
    assert!(state.is_finished());
    assert_eq!(requests, 0);
}

/// The app is behind a device on a stream the device has signed with since the app's last backup,
/// once the app is restored from that backup. So a device plugged in when signing starts is asked
/// about the stream signing will use, even a full one, once each time it's plugged in. A device
/// level with the app answers without making nonces.
#[test]
fn preparing_asks_a_plugged_in_device_about_a_full_stream_once() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    assert!(rig.ready_to_sign(device, 1), "it answered for every stream");

    rig.unplug(device);
    // Out of date, so nothing is asked in the background.
    rig.plug(device, false);
    assert!(rig.poll().is_empty());
    assert!(!rig.ready_to_sign(device, 1));

    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    assert!(rig.jobs.is_empty(), "it made no nonces");
    assert!(rig.poll().is_empty());
    assert!(states.last().is_finished());
    assert_eq!(rig.streams(device), FULL);
    assert!(rig.ready_to_sign(device, 1));
    rig.sign(device);
    assert!(rig.ready_to_sign(device, 1));

    let (state, requests) = rig.prepare_to_the_end(&[device], 1);
    assert!(state.is_finished());
    assert_eq!(requests, 0, "asked once while it stays plugged in");
}

/// An answer the coordinator would refuse, here one that runs past the last index, isn't taken as
/// the device's word on the stream, so preparing keeps waiting for a real one.
#[test]
fn a_refused_answer_to_the_check_counts_for_nothing() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    rig.unplug(device);
    rig.plug(device, true);

    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    // The request is lost on the way, and a bad answer comes back instead.
    rig.wire.clear();
    let stream_id = *rig
        .coordinator
        .nonces_available(device)
        .keys()
        .next()
        .unwrap();
    let nonce = NonceKeyPair::random(&mut rig.rng).public();
    let bad = rig.answer_with(
        device,
        vec![NonceStreamSegment {
            stream_id,
            nonces: [nonce].into(),
            index: u32::MAX,
        }],
    );
    rig.arrive(device, bad);

    assert!(!rig.ready_to_sign(device, 1));
    assert!(rig.poll().is_empty(), "still waiting for its answer");
    assert!(!states.last().is_finished());
}

/// A preparation that's stopped asks nothing more, not even about a full stream.
#[test]
fn a_stopped_preparation_asks_nothing() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    rig.unplug(device);
    rig.plug(device, true);

    let protocol = NonceReplenishProtocol::new([device].into(), 1, ());
    let stop = protocol.stopper();
    rig.push(protocol);
    stop.stop();
    assert!(rig.poll().is_empty());
}

/// An app restored from an older backup is behind a device on the stream the device signed with
/// since the backup. That stream still looks full, but the device is asked about it before it
/// signs, in the background or by preparing, and the answer moves the app past the used nonces.
#[test]
fn a_restored_app_never_asks_a_device_to_sign_with_a_used_nonce() {
    // Current firmware is asked in the background, and out-of-date firmware by preparing.
    for (firmware_is_current, asked_by_preparing) in [(true, 0), (false, 1)] {
        let (mut rig, device) = wallet_of_one();
        rig.register(device, true);
        rig.settle();
        let backup = rig.coordinator.clone();
        rig.sign(device);

        // The app restarts from its backup.
        rig.unplug(device);
        rig.coordinator = backup;
        rig.coordinator.clear_tmp_data();
        rig.topups = NonceTopups::default();
        assert_eq!(rig.streams(device), FULL, "the stale stream looks full");
        rig.plug(device, firmware_is_current);
        rig.settle();

        let (state, requests) = rig.prepare_to_the_end(&[device], 1);
        assert!(state.is_finished());
        assert_eq!(requests, asked_by_preparing);
        // `confirm` panics if the device can't sign the request.
        rig.sign(device);
    }
}

/// When unfinished signing sessions hold every stream, preparing says that, not that the device
/// can't sign so many inputs.
#[test]
fn preparing_says_when_unfinished_signing_holds_every_stream() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    for _ in 0..N_NONCE_STREAMS {
        rig.start_signing(&[device]);
        let _ = rig.ui_stack.cancel_all();
    }
    assert!(rig.streams(device).is_empty(), "all held");

    let (state, _) = rig.prepare_to_the_end(&[device], 1);
    assert_eq!(state.held, [device]);
    assert!(state.short.is_empty());
}

/// Coin selection caps a spend at what the signers will have once preparing has topped them up.
/// That has to match what preparing can do, or a spend could be planned that no device can sign.
#[test]
fn the_cap_on_inputs_counts_what_preparing_can_top_up() {
    let (mut rig, device) = wallet_of_one();
    let after_top_up = |rig: &mut Rig| nonces_after_top_up(&rig.coordinator, device, &mut rig.rng);
    assert_eq!(
        after_top_up(&mut rig),
        NONCE_BATCH_SIZE,
        "it opens a stream"
    );

    rig.register(device, true);
    rig.settle();
    for _ in 0..N_NONCE_STREAMS - 1 {
        rig.start_signing(&[device]);
        let _ = rig.ui_stack.cancel_all();
    }
    assert_eq!(
        after_top_up(&mut rig),
        NONCE_BATCH_SIZE,
        "one stream is free"
    );

    rig.start_signing(&[device]);
    let _ = rig.ui_stack.cancel_all();
    assert_eq!(
        after_top_up(&mut rig),
        0,
        "unfinished signing holds them all"
    );
    let (state, _) = rig.prepare_to_the_end(&[device], 1);
    assert_eq!(state.held, [device], "as preparing says");
}

/// A device moved from a hub to the app's own port can be asked for the same stream again while
/// the hub still holds its old answer. The old answer comes in on the hub's port, and taking it
/// would rewind the stream over nonces the device has signed with since. Firmware from before
/// request ids answers without one, so the port is what tells the two answers apart.
#[test]
fn an_old_answer_on_another_port_is_ignored() {
    let (mut rig, device) = wallet_of_one();
    rig.no_request_ids.insert(device);
    rig.ports.insert(device, "hub".into());
    rig.register(device, true);
    rig.settle();
    let leave_a_stream_short = |rig: &mut Rig| {
        let (abandoned, _) = rig.start_signing(&[device]);
        assert!(rig.request_signature(device, abandoned));
        rig.abandon_signing(abandoned);
        rig.wait(IDLE_GRACE);
    };
    leave_a_stream_short(&mut rig);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    let old = rig.answer_later(device);

    rig.unplug(device);
    rig.plug_into(device, "direct", true);
    rig.sign(device);
    leave_a_stream_short(&mut rig);
    assert_eq!(rig.poll(), [device], "asked for the same stream again");
    rig.deliver();
    rig.arrive(device, old);
    assert!(rig.topups.is_busy(device), "still waiting for its answer");

    rig.finish_nonces(device);
    rig.sign(device);
}

/// A device plugged back into the same port can be asked for the same stream again while an
/// upstream device still holds its answer to an earlier request. Only the request id tells the
/// two answers apart. Taking the old one would rewind the stream over nonces the device has
/// signed with since.
fn an_old_answer_on_the_same_port_is_ignored(asked_first_without_an_id: bool) {
    let (mut rig, device) = wallet_of_one();
    if asked_first_without_an_id {
        rig.no_request_ids.insert(device);
    }
    rig.register(device, true);
    rig.settle();
    let leave_a_stream_short = |rig: &mut Rig| {
        let (abandoned, _) = rig.start_signing(&[device]);
        assert!(rig.request_signature(device, abandoned));
        rig.abandon_signing(abandoned);
        rig.wait(IDLE_GRACE);
    };
    leave_a_stream_short(&mut rig);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    let old = rig.answer_later(device);

    rig.unplug(device);
    rig.no_request_ids.remove(&device);
    rig.plug(device, true);
    rig.sign(device);
    leave_a_stream_short(&mut rig);
    assert_eq!(rig.poll(), [device], "asked for the same stream again");
    assert!(rig.request_ids[&device].is_some());
    rig.deliver();
    rig.arrive(device, old);
    assert!(rig.topups.is_busy(device), "still waiting for its answer");

    rig.finish_nonces(device);
    rig.sign(device);
}

#[test]
fn an_old_answer_with_another_id_is_ignored() {
    an_old_answer_on_the_same_port_is_ignored(false);
}

/// The old answer can also have no id, when the app asked before it sent ids.
#[test]
fn an_old_answer_without_an_id_is_ignored() {
    an_old_answer_on_the_same_port_is_ignored(true);
}

/// Firmware from before request ids is asked the old way, and its answers still count.
#[test]
fn old_firmware_is_asked_without_a_request_id() {
    let (mut rig, device) = wallet_of_one();
    rig.no_request_ids.insert(device);
    rig.register(device, false);
    let (state, requests) = rig.prepare_to_the_end(&[device], NONCE_BATCH_SIZE);
    assert!(state.is_finished());
    assert!(requests > 0);
    assert_eq!(rig.request_ids[&device], None);
    assert!(rig.ready_to_sign(device, NONCE_BATCH_SIZE));
}

/// A device may sign at any time on a request an open signing session has sent it, and a top-up
/// answer from before that would give the used nonces back. Its stream waits until the session
/// ends.
#[test]
fn no_top_up_for_a_stream_a_signing_request_may_still_use() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    let (open, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, open));
    let _ = rig.ui_stack.cancel_all();
    rig.prompts.clear();

    rig.wait(IDLE_GRACE);
    assert!(rig.poll().is_empty());

    // Once the session ends, its stream is topped up.
    rig.coordinator.cancel_sign_session(open);
    assert_eq!(rig.poll(), [device]);
}

/// A session that holds a stream but hasn't asked the device to sign with it leaves it free to
/// be topped up.
#[test]
fn a_stream_held_without_a_signing_request_is_topped_up() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, true);
    rig.settle();
    let (abandoned, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, abandoned));
    rig.abandon_signing(abandoned);
    // A new session takes the short stream, and nothing is asked of the device yet.
    rig.start_signing(&[device]);
    let _ = rig.ui_stack.cancel_all();

    rig.wait(IDLE_GRACE);
    assert_eq!(rig.poll(), [device]);
}

/// A device always opens a stream it's asked to open with a batch, so an empty answer isn't its
/// answer. The request keeps waiting, and the device is still asked to open streams.
#[test]
fn an_empty_answer_to_a_new_stream_is_ignored() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, false);
    let states = rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    let empty = rig.answer_with(device, vec![]);
    rig.arrive(device, empty);
    assert!(rig.topups.is_busy(device));
    rig.poll();
    assert!(!states.last().is_finished());

    rig.finish_nonces(device);
    rig.poll();
    assert!(states.last().is_finished());
}

/// A cancel that comes in as the last device gets ready still cancels.
#[test]
fn a_cancel_wins_over_the_last_device_getting_ready() {
    let device = DeviceId([1; 33]);
    let mut protocol = NonceReplenishProtocol::new([device].into(), 1, ());
    protocol.cancel();
    protocol.update(
        device,
        Standing {
            best: 1,
            can_top_up: true,
            held: false,
        },
    );
    assert!(matches!(
        protocol.is_complete(),
        Some(Completion::Abort { .. })
    ));
}

/// A segment with no nonces makes the coordinator's merge panic, so an answer with one isn't
/// taken. The request keeps waiting, and the timeout still applies.
#[test]
fn an_answer_with_an_empty_segment_is_ignored() {
    let (mut rig, device) = wallet_of_one();
    rig.register(device, false);
    rig.prepare(&[device], 1);
    assert_eq!(rig.poll(), [device]);
    rig.deliver();
    rig.finish_nonces(device);
    rig.poll();
    let (abandoned, _) = rig.start_signing(&[device]);
    assert!(rig.request_signature(device, abandoned));
    rig.abandon_signing(abandoned);
    rig.prepare(&[device], NONCE_BATCH_SIZE);
    assert_eq!(rig.poll(), [device], "asked to refill its stream");
    rig.deliver();
    let stream_id = rig
        .coordinator
        .nonces_available(device)
        .keys()
        .copied()
        .next();
    let stream_id = stream_id.expect("it has a stream");

    let malformed = rig.answer_with(
        device,
        vec![NonceStreamSegment {
            stream_id,
            nonces: Default::default(),
            index: 0,
        }],
    );
    rig.arrive(device, malformed);
    assert!(rig.topups.is_busy(device), "still waiting for its answer");

    rig.finish_nonces(device);
    assert!(!rig.topups.is_busy(device));
}

/// A cancel wins in the state too, so the screen never reads it as finished.
#[test]
fn a_cancelled_preparation_never_reads_as_finished() {
    let device = DeviceId([1; 33]);
    let states = Collect::default();
    let mut protocol = NonceReplenishProtocol::new([device].into(), 1, states.clone());
    protocol.cancel();
    protocol.update(
        device,
        Standing {
            best: 1,
            can_top_up: true,
            held: false,
        },
    );
    let state = states.last();
    assert!(state.abort);
    assert!(!state.is_finished());
}
