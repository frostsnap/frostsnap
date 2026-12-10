use super::broadcast::BehaviorBroadcast;
use crate::frb_generated::StreamSink;
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::frostsnap_core::coordinator::FrostCoordinator;
pub use frostsnap_coordinator::health_check::HealthCheckState;
use frostsnap_coordinator::health_check::{HealthCheckCommand, HealthCheckProtocol};
use frostsnap_coordinator::persist::Persisted;
use frostsnap_core::{AccessStructureRef, DeviceId, SignSessionId, SymmetricKey};
use frostsnapp_macros::broadcast_handle;
use std::sync::{mpsc::Sender, Arc, Mutex};
use tracing::{event, Level};

#[frb(mirror(HealthCheckState), non_opaque)]
pub enum _HealthCheckState {
    WaitingForDevice,
    Healthy,
    InvalidSignature,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HealthCheckRecord {
    pub device_id: DeviceId,
    /// Unix time in seconds of the device's last successful health check.
    pub last_passed: u64,
}

/// Every device of an access structure that has passed a health check.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HealthCheckRecords {
    pub records: Vec<HealthCheckRecord>,
}

broadcast_handle! { pub struct HealthCheckStateBcast(pub BehaviorBroadcast<HealthCheckState>); }

/// One health check on one device.
///
/// Dropping this cancels the check, so hold it for as long as you watch [`Self::sub_state`] and
/// release it when you are done with the check rather than leaving that to the garbage collector.
pub struct HealthCheckHandle {
    coordinator: Arc<Mutex<Persisted<FrostCoordinator>>>,
    device_id: DeviceId,
    session_id: SignSessionId,
    commands: Sender<HealthCheckCommand>,
    state: BehaviorBroadcast<HealthCheckState>,
}

impl HealthCheckHandle {
    #[frb(sync)]
    pub fn sub_state(&self) -> HealthCheckStateBcast {
        HealthCheckStateBcast::new(self.state.clone())
    }

    /// Ends the check, unlocks its nonce stream and has the device told to cancel. The state
    /// becomes [`HealthCheckState::Cancelled`], unless the check already has its outcome, which it
    /// keeps.
    #[frb(sync)]
    pub fn cancel(&mut self) {
        // `Drop` runs this too, where panicking over a poisoned lock would abort a process that
        // is already unwinding. A coordinator nobody can lock again has no use for the stream.
        if let Ok(mut coordinator) = self.coordinator.lock() {
            coordinator
                .MUTATE_NO_PERSIST()
                .cancel_health_check(self.device_id, self.session_id);
        }
        // An error means the protocol is already gone, which is what was asked for.
        let _ = self.commands.send(HealthCheckCommand::Cancel);
    }
}

impl Drop for HealthCheckHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl crate::api::coordinator::Coordinator {
    /// Fails if the check can't be started, in which case nothing was sent to the device.
    pub fn start_health_check(
        &self,
        device_id: DeviceId,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
    ) -> Result<HealthCheckHandle> {
        let device = self
            .0
            .get_connected_device(device_id)
            .ok_or_else(|| anyhow!("device not connected"))?;
        if !device.firmware.features().health_check {
            return Err(anyhow!(
                "this device's firmware doesn't support health checks"
            ));
        }

        let state = BehaviorBroadcast::empty();
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let (protocol, commands) = HealthCheckProtocol::start(
            &mut coordinator,
            &mut self.0.db.lock().unwrap(),
            device_id,
            access_structure_ref,
            encryption_key,
            state.clone(),
        )?;
        // The handle takes `coordinator` when it is dropped, so none may exist while it is held.
        drop(coordinator);
        let handle = HealthCheckHandle {
            coordinator: self.0.coordinator.clone(),
            device_id,
            session_id: protocol.session_id(),
            commands,
            state,
        };
        // If this fails the handle is dropped, which ends the check.
        self.0
            .health_check_started(device_id, access_structure_ref)?;
        self.0.start_protocol(protocol);
        Ok(handle)
    }

    /// Records that `device_id` just passed a health check. Call it when the check's state becomes
    /// [`HealthCheckState::Healthy`].
    pub fn health_check_done(
        &self,
        device_id: DeviceId,
        access_structure_ref: AccessStructureRef,
    ) -> Result<()> {
        self.0.health_check_done(device_id, access_structure_ref)
    }

    pub fn health_check_results_stream(
        &self,
        access_structure_ref: AccessStructureRef,
        stream: StreamSink<HealthCheckRecords>,
    ) -> Result<()> {
        if self
            .0
            .health_check_streams
            .lock()
            .unwrap()
            .insert(access_structure_ref, stream)
            .is_some()
        {
            event!(
                Level::WARN,
                "health check results stream was replaced this is probably a bug"
            );
        }
        self.0.health_check_stream_emit(access_structure_ref);
        Ok(())
    }
}
