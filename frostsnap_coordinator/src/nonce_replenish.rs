use crate::{Completion, DeviceMode, Sink, UiProtocol};

use frostsnap_comms::CoordinatorSendMessage;
use frostsnap_core::DeviceId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Waits, as "Preparing signature…", until devices have enough nonces to sign.
///
/// It sends nothing itself. [`NonceTopups`](crate::nonce_topup::NonceTopups) asks the devices it
/// waits on for nonces, and tells it how each stands. It ends once every device is ready. It
/// also ends as soon as one can't be made ready, because it can't make enough, unfinished
/// signing holds all it has, it doesn't answer, or it has lost its name.
pub struct NonceReplenishProtocol {
    nonces_needed: u32,
    devices: BTreeMap<DeviceId, Status>,
    /// Named devices plugged in. A device the app hasn't named isn't topped up.
    connected: BTreeSet<DeviceId>,
    abort: bool,
    stop: StopPreparing,
    sink: Box<dyn Sink<NonceReplenishState>>,
}

/// Stops one [`NonceReplenishProtocol`] from any thread, and nothing else that is running. It
/// ends on the worker's next pass.
#[derive(Debug, Clone, Default)]
pub struct StopPreparing(Arc<AtomicBool>);

impl StopPreparing {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Waiting,
    Ready,
    /// It can't make enough nonces on one stream. Firmware that makes smaller batches can't for
    /// many inputs.
    Short,
    /// Unfinished signing sessions hold every stream it has.
    Held,
    NotResponding,
    /// It's plugged in without a name. The app asks only named devices for nonces.
    Unnamed,
}

/// How a device stands, as [`NonceReplenishProtocol::update`] takes it.
#[derive(Debug, Clone, Copy)]
pub struct Standing {
    /// The most nonces on one stream that a new signing session may use
    pub best: u32,
    /// Whether it may still be asked for more
    pub can_top_up: bool,
    /// Whether unfinished signing sessions hold every stream it has
    pub held: bool,
}

impl NonceReplenishProtocol {
    pub fn new(
        devices: BTreeSet<DeviceId>,
        nonces_needed: u32,
        sink: impl Sink<NonceReplenishState> + 'static,
    ) -> Self {
        Self {
            nonces_needed,
            devices: devices
                .into_iter()
                .map(|id| (id, Status::Waiting))
                .collect(),
            connected: Default::default(),
            abort: false,
            stop: Default::default(),
            sink: Box::new(sink),
        }
    }

    /// What stops this one preparation, and nothing else
    pub fn stopper(&self) -> StopPreparing {
        self.stop.clone()
    }

    fn aborted(&self) -> bool {
        self.abort || self.stop.stopped()
    }

    pub fn emit_state(&self) {
        let with = |status| self.with_status(status).collect();
        let waiting = || self.with_status(Status::Waiting);
        self.sink.send(NonceReplenishState {
            devices: self.devices.keys().copied().collect(),
            ready: with(Status::Ready),
            working: waiting().filter(|id| self.connected.contains(id)).collect(),
            unplugged: waiting()
                .filter(|id| !self.connected.contains(id))
                .collect(),
            short: with(Status::Short),
            held: with(Status::Held),
            not_responding: with(Status::NotResponding),
            unnamed: with(Status::Unnamed),
            abort: self.aborted(),
        });
    }

    fn with_status(&self, status: Status) -> impl Iterator<Item = DeviceId> + '_ {
        self.devices
            .iter()
            .filter(move |(_, &s)| s == status)
            .map(|(&id, _)| id)
    }

    /// How many nonces on one stream each device needs to sign
    pub fn nonces_needed(&self) -> u32 {
        self.nonces_needed
    }

    /// Whether it still waits on `id`, and hasn't been stopped or cancelled
    pub fn waits_on(&self, id: DeviceId) -> bool {
        !self.aborted() && self.devices.get(&id) == Some(&Status::Waiting)
    }

    /// The devices it is still waiting on
    pub fn waiting(&self) -> Vec<DeviceId> {
        self.with_status(Status::Waiting).collect()
    }

    /// Takes in how `id` stands. Returns whether it still needs topping up.
    pub fn update(&mut self, id: DeviceId, standing: Standing) -> bool {
        if self.aborted() || self.devices.get(&id) != Some(&Status::Waiting) {
            return false;
        }
        let status = if standing.best >= self.nonces_needed {
            Status::Ready
        } else if standing.can_top_up {
            return true;
        } else if standing.held {
            Status::Held
        } else {
            Status::Short
        };
        self.set(id, status);
        false
    }

    /// `id` hasn't answered the request it has been working on for too long.
    pub fn not_responding(&mut self, id: DeviceId) {
        if self.devices.get(&id) == Some(&Status::Waiting) {
            self.set(id, Status::NotResponding);
        }
    }

    fn set(&mut self, id: DeviceId, status: Status) {
        self.devices.insert(id, status);
        self.emit_state();
    }
}

impl UiProtocol for NonceReplenishProtocol {
    fn cancel(&mut self) {
        self.abort = true;
        self.emit_state();
    }

    fn is_complete(&self) -> Option<Completion> {
        let stuck = self
            .devices
            .values()
            .any(|&status| !matches!(status, Status::Waiting | Status::Ready));
        if self.aborted() || stuck {
            // The devices show nothing for it, and their nonce work finishes on its own.
            Some(Completion::Abort {
                send_cancel_to_all_devices: false,
            })
        } else if self.devices.values().all(|&status| status == Status::Ready) {
            Some(Completion::Success)
        } else {
            None
        }
    }

    fn connected(&mut self, id: DeviceId, mode: DeviceMode) {
        if !self.devices.contains_key(&id) {
            return;
        }
        if mode == DeviceMode::Blank {
            if self.devices.get(&id) == Some(&Status::Waiting) {
                self.set(id, Status::Unnamed);
            }
        } else if self.connected.insert(id) {
            self.emit_state();
        }
    }

    /// A device unplugged while preparing is asked for again, and its top-up starts over when
    /// it's back.
    fn disconnected(&mut self, id: DeviceId) {
        if self.connected.remove(&id) {
            self.emit_state();
        }
    }

    fn poll(&mut self) -> Vec<CoordinatorSendMessage> {
        vec![]
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[derive(Clone, Debug)]
pub struct NonceReplenishState {
    /// The devices being prepared
    pub devices: Vec<DeviceId>,
    /// Those that can sign now
    pub ready: Vec<DeviceId>,
    /// Those plugged in and still topping up, which must stay plugged in
    pub working: Vec<DeviceId>,
    /// Those still to top up that have to be plugged in
    pub unplugged: Vec<DeviceId>,
    /// Those that can't make enough nonces on one stream to sign it
    pub short: Vec<DeviceId>,
    /// Those whose every stream unfinished signing sessions hold
    pub held: Vec<DeviceId>,
    /// Those that haven't answered for too long
    pub not_responding: Vec<DeviceId>,
    /// Those plugged in without a name
    pub unnamed: Vec<DeviceId>,
    pub abort: bool,
}

impl NonceReplenishState {
    /// Every device is ready, and preparing wasn't cancelled.
    pub fn is_finished(&self) -> bool {
        !self.abort && self.ready.len() == self.devices.len()
    }
}
