use super::broadcast::BehaviorBroadcast;
use flutter_rust_bridge::frb;
pub use frostsnap_coordinator::nonce_replenish::NonceReplenishState;
use frostsnap_coordinator::nonce_replenish::StopPreparing;
use frostsnap_core::DeviceId;
use frostsnapp_macros::broadcast_handle;

#[frb(mirror(NonceReplenishState), unignore)]
pub struct _NonceReplenishState {
    pub devices: Vec<DeviceId>,
    pub ready: Vec<DeviceId>,
    pub working: Vec<DeviceId>,
    pub unplugged: Vec<DeviceId>,
    pub short: Vec<DeviceId>,
    pub held: Vec<DeviceId>,
    pub not_responding: Vec<DeviceId>,
    pub unnamed: Vec<DeviceId>,
    pub abort: bool,
}

#[frb(external)]
impl NonceReplenishState {
    #[frb(sync)]
    pub fn is_finished(&self) -> bool {}
}

impl super::coordinator::Coordinator {
    /// Tops up whichever of `devices` can't yet sign something that takes `nonces`, behind
    /// "Preparing signature…". `None` when every device can sign it now. Preparing is under way
    /// when this returns, so stopping it through what it returns always reaches it.
    pub fn prepare_devices(&self, devices: Vec<DeviceId>, nonces: u32) -> Option<Preparing> {
        let state = BehaviorBroadcast::empty();
        let stop = self
            .0
            .prepare_devices(devices.into_iter().collect(), nonces, state.clone())?;
        Some(Preparing { state, stop })
    }
}

/// "Preparing signature…" under way. Dropping it stops that preparation, and nothing else, if it
/// is still running.
pub struct Preparing {
    state: BehaviorBroadcast<NonceReplenishState>,
    stop: StopPreparing,
}

impl Preparing {
    #[frb(sync)]
    pub fn sub_state(&self) -> NonceReplenishStateBcast {
        NonceReplenishStateBcast::new(self.state.clone())
    }
}

impl Drop for Preparing {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

broadcast_handle! { pub struct NonceReplenishStateBcast(pub BehaviorBroadcast<NonceReplenishState>); }
