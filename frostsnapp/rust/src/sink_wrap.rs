use crate::{
    api::{coordinator::KeyState, device_list::DeviceListUpdate},
    frb_generated::{SseEncode, StreamSink},
};
use frostsnap_coordinator::{
    // bitcoin::chain_sync::ChainStatus,
    bitcoin::chain_sync::ChainStatus,
    erase_device::EraseDeviceState,
    firmware_upgrade::FirmwareUpgradeConfirmState,
    keygen::KeyGenState,
    nonce_replenish::NonceReplenishState,
    signing::SigningState,
    verify_address::VerifyAddressProtocolState,
};

/// Where a [`Broadcast`](crate::api::broadcast::Broadcast) sends each value. The app's sinks are
/// Dart's [`StreamSink`]s; tests substitute their own.
pub trait BroadcastSink<T> {
    /// Returns `false` if the value could not be delivered.
    fn deliver(&self, value: T) -> bool;
}

impl<T: SseEncode> BroadcastSink<T> for StreamSink<T> {
    fn deliver(&self, value: T) -> bool {
        self.add(value).is_ok()
    }
}

// we need to wrap it so we can impl it on foreign FRB type. You can't do a single generic impl. Try
// it if you don't believe me.
pub struct SinkWrap<T>(pub StreamSink<T>);

macro_rules! bridge_sink {
    ($type:ty) => {
        impl<A: Into<$type> + Send + 'static> frostsnap_coordinator::Sink<A> for SinkWrap<$type> {
            fn send(&self, state: A) {
                let _ = self.0.add(state.into());
            }
        }
    };
}

bridge_sink!(KeyGenState);
bridge_sink!(FirmwareUpgradeConfirmState);
bridge_sink!(VerifyAddressProtocolState);
bridge_sink!(SigningState);
bridge_sink!(bool);
bridge_sink!(f32);
bridge_sink!(ChainStatus);
bridge_sink!(DeviceListUpdate);
bridge_sink!(KeyState);
bridge_sink!(NonceReplenishState);
bridge_sink!(());
bridge_sink!(crate::api::backup_run::BackupRun);
bridge_sink!(crate::api::backup_run::DisplayBackupState);
bridge_sink!(crate::api::recovery::EnterPhysicalBackupState);
bridge_sink!(crate::api::recovery::WaitForSingleDeviceState);
bridge_sink!(EraseDeviceState);
bridge_sink!(crate::api::recovery::CheckBackupState);
