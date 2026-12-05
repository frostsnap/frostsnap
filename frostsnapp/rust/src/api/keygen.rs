use crate::{frb_generated::StreamSink, sink_wrap::SinkWrap};
use anyhow::Result;
use bitcoin::Network as BitcoinNetwork;
use flutter_rust_bridge::frb;
pub use frostsnap_coordinator::keygen::KeyGenState;
use frostsnap_core::{
    device::KeyPurpose, AccessStructureRef, DeviceId, KeygenId, SessionHash, SymmetricKey,
};

#[frb(mirror(KeyGenState), unignore)]
pub struct _KeyGenState {
    pub threshold: usize,
    pub devices: Vec<DeviceId>, // not a set for frb compat
    pub got_shares: Vec<DeviceId>,
    pub all_shares: bool,
    pub session_acks: Vec<DeviceId>,
    pub all_acks: bool,
    pub session_hash: Option<SessionHash>,
    pub finished: Option<AccessStructureRef>,
    pub aborted: Option<String>,
    pub keygen_id: KeygenId,
}

/// A device-name commit handed to `finalize_keygen` so the coordinator can persist the
/// user-typed name locally at the same moment it sends the keygen-finalize message to the
/// device. Names for non-participants of the current keygen are silently dropped on the
/// Rust side; empty / whitespace-only / over-long names are validated per entry and skipped.
/// `generate_new_key` takes the same commits, and sends each device its name right before keygen
/// starts.
pub struct DeviceNameCommit {
    pub id: DeviceId,
    pub name: String,
}

impl super::coordinator::Coordinator {
    /// Starts keygen on `devices`, each with its name. A name the device can't take comes back on
    /// the stream as an abort.
    pub fn generate_new_key(
        &self,
        threshold: u16,
        devices: Vec<DeviceNameCommit>,
        key_name: String,
        network: BitcoinNetwork,
        event_stream: StreamSink<KeyGenState>,
    ) -> Result<()> {
        self.0.generate_new_key(
            devices,
            threshold,
            key_name,
            KeyPurpose::Bitcoin(network),
            SinkWrap(event_stream),
        )
    }

    pub fn finalize_keygen(
        &self,
        keygen_id: KeygenId,
        encryption_key: SymmetricKey,
        device_names: Vec<DeviceNameCommit>,
    ) -> Result<AccessStructureRef> {
        self.0
            .finalize_keygen(keygen_id, encryption_key, device_names)
    }

    /// Cancels a keygen that won't be finalized on its own devices, and leaves every other
    /// protocol alone. Returns false when there was nothing to cancel, as for a keygen that
    /// already finalized.
    pub fn cancel_keygen(&self, keygen_id: KeygenId) -> bool {
        self.0.cancel_keygen(keygen_id)
    }
}
