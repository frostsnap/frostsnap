use crate::api::nostr::ChannelConnectionParams;
pub use crate::api::KeyPurpose;
use crate::sink_wrap::SinkWrap;
use anyhow::{anyhow, Result};
use bitcoin::Network as BitcoinNetwork;
use flutter_rust_bridge::frb;
pub use frostsnap_coordinator::erase_device::EraseDeviceState;
pub use frostsnap_core::coordinator::restoration::RestorationState;
pub use frostsnap_core::coordinator::CoordAccessStructure as AccessStructure;
use frostsnap_core::{
    coordinator::{CoordFrostKey, KeyContext},
    schnorr_fun::frost::{ShareIndex, SharedKey},
    tweak::Xpub,
    AccessStructureId, AccessStructureRef, DeviceId, KeyId, MasterAppkey, SymmetricKey,
};
use frostsnap_nostr::ChannelInitData;
use std::collections::BTreeMap;
use tracing::{event, Level};

#[derive(Clone, Copy, Debug)]
pub enum WalletKeyStatus {
    /// The coordinator has no such wallet/access structure.
    Unknown,
    /// The wallet exists but the held key does not decrypt it.
    WrongKey,
    /// The held key decrypts the wallet.
    Ok,
}

use super::device_list::CaseColor;
use crate::{coordinator::FfiCoordinator, frb_generated::StreamSink};

pub use super::backup_run::{BackupDevice, BackupRun};

#[frb(mirror(EraseDeviceState), non_opaque)]
pub enum _EraseDeviceState {
    WaitingForConfirmation,
    Confirmed,
}

#[derive(Clone, Debug)]
pub struct KeyState {
    pub keys: Vec<FrostKey>,
    pub restoring: Vec<RestorationState>,
}

#[derive(Clone, Debug)]
pub struct FrostKey(pub(crate) frostsnap_core::coordinator::CoordFrostKey);

impl FrostKey {
    #[frb(sync)]
    pub fn master_appkey(&self) -> MasterAppkey {
        self.0.complete_key.master_appkey
    }

    #[frb(sync)]
    pub fn key_id(&self) -> KeyId {
        self.0.key_id
    }

    #[frb(sync)]
    pub fn key_name(&self) -> String {
        self.0.key_name.to_string()
    }

    #[frb(sync)]
    pub fn access_structures(&self) -> Vec<AccessStructure> {
        self.0
            .complete_key
            .access_structures
            .values()
            .cloned()
            .collect()
    }

    #[frb(sync)]
    pub fn get_access_structure(
        &self,
        access_structure_id: AccessStructureId,
    ) -> Option<AccessStructure> {
        self.0
            .complete_key
            .access_structures
            .get(&access_structure_id)
            .cloned()
            .map(From::from)
    }

    #[frb(sync)]
    pub fn bitcoin_network(&self) -> Option<BitcoinNetwork> {
        self.0.purpose.bitcoin_network()
    }
}

impl From<CoordFrostKey> for FrostKey {
    fn from(value: CoordFrostKey) -> Self {
        FrostKey(value)
    }
}

// this is here just so we can extend it
#[frb(mirror(AccessStructure))]
#[allow(unused)]
pub struct _AccessStructure {
    app_shared_key: Xpub<SharedKey>,
    device_to_share_index: BTreeMap<DeviceId, ShareIndex>,
}

#[frb(external)]
impl AccessStructure {
    #[frb(sync)]
    pub fn threshold(&self) -> u16 {}

    #[frb(sync)]
    pub fn access_structure_ref(&self) -> AccessStructureRef {}

    #[frb(sync)]
    pub fn access_structure_id(&self) -> AccessStructureId {}

    #[frb(sync)]
    pub fn master_appkey(&self) -> MasterAppkey {}
}

pub trait AccessStructureExt {
    #[frb(sync)]
    fn frb_override_devices(&self) -> Vec<DeviceId>;

    #[frb(sync)]
    fn devices_by_share_index(&self) -> Vec<DeviceId>;

    #[frb(sync)]
    fn short_id(&self) -> String;

    #[frb(sync)]
    fn get_device_share_index(&self, device_id: DeviceId) -> Option<ShareIndex>;

    #[frb(sync)]
    fn get_device_short_share_index(&self, device_id: DeviceId) -> Option<u32>;

    #[frb(sync)]
    fn local_share_indices(&self) -> Vec<u32>;
}

impl AccessStructureExt for AccessStructure {
    #[frb(sync)]
    fn short_id(&self) -> String {
        self.access_structure_id().to_string().split_off(8)
    }

    #[frb(sync)]
    fn get_device_share_index(&self, device_id: DeviceId) -> Option<ShareIndex> {
        self.device_to_share_indicies().get(&device_id).copied()
    }

    #[frb(sync)]
    fn frb_override_devices(&self) -> Vec<DeviceId> {
        self.devices().collect()
    }

    #[frb(sync)]
    fn devices_by_share_index(&self) -> Vec<DeviceId> {
        AccessStructure::devices_by_share_index(self)
    }

    #[frb(sync)]
    fn get_device_short_share_index(&self, device_id: DeviceId) -> Option<u32> {
        use core::convert::TryFrom;
        self.device_to_share_indicies()
            .get(&device_id)
            .and_then(|share_index| u32::try_from(*share_index).ok())
    }

    #[frb(sync)]
    fn local_share_indices(&self) -> Vec<u32> {
        use core::convert::TryFrom;
        self.iter_shares()
            .filter_map(|(_, si)| u32::try_from(si).ok())
            .collect()
    }
}

pub struct Coordinator(pub(crate) FfiCoordinator);

impl Coordinator {
    pub fn start_thread(&self) -> Result<()> {
        self.0.start()
    }

    pub fn update_name_preview(&self, id: DeviceId, name: String) -> Result<()> {
        self.0.update_name_preview(id, &name)
    }

    pub fn send_cancel(&self, id: DeviceId) {
        event!(Level::WARN, "dart sent cancel");
        self.0.send_cancel(id);
    }

    pub fn send_cancel_all(&self) {
        event!(Level::WARN, "dart sent cancel all");
        self.0.usb_sender.send_cancel_all();
    }

    #[frb(sync)]
    pub fn key_state(&self) -> KeyState {
        self.0.key_state()
    }

    /// Build channel params that publish the creation event when relays don't have one yet.
    /// `participants` is who owns which share. It goes into the creation event and decides
    /// whose offers the channel accepts, so it must be the full list from the keygen or recovery
    /// when other members hold shares.
    #[frb(sync)]
    pub fn connect_maybe_create_channel(
        &self,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
        participants: Vec<frostsnap_nostr::ChannelParticipant>,
    ) -> Result<ChannelConnectionParams> {
        let (key_context, root_shared_key, key_name, purpose) =
            self.channel_key_data(access_structure_ref, encryption_key)?;
        let share_owners = participant_shares(participants)?;
        let init_data = root_shared_key.map(|rsk| ChannelInitData {
            key_name,
            purpose,
            root_shared_key: rsk,
            participants: share_owners.clone(),
        });
        Ok(ChannelConnectionParams {
            key_context,
            init_data,
            share_owners,
        })
    }

    /// Build channel params to join an existing signing channel without publishing a creation
    /// event. `share_owners` is who owns which share as this app knows it. The creation event's
    /// list fills in any share this list leaves out.
    #[frb(sync)]
    pub fn connect_to_channel(
        &self,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
        share_owners: Vec<frostsnap_nostr::ChannelParticipant>,
    ) -> Result<ChannelConnectionParams> {
        let (key_context, _, _, _) = self.channel_key_data(access_structure_ref, encryption_key)?;
        Ok(ChannelConnectionParams {
            key_context,
            init_data: None,
            share_owners: participant_shares(share_owners)?,
        })
    }

    fn channel_key_data(
        &self,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
    ) -> Result<(
        KeyContext,
        Option<SharedKey>,
        String,
        frostsnap_core::device::KeyPurpose,
    )> {
        let inner = self.0.inner();
        let key_data = inner
            .get_frost_key(access_structure_ref.key_id)
            .ok_or_else(|| anyhow!("key does not exist"))?;
        let access_structure = key_data
            .get_access_structure(access_structure_ref.access_structure_id)
            .ok_or_else(|| anyhow!("access structure does not exist"))?;
        let key_context = KeyContext {
            app_shared_key: access_structure.app_shared_key(),
            purpose: key_data.purpose,
        };
        let root_shared_key = key_data
            .complete_key
            .root_shared_key(access_structure_ref.access_structure_id, encryption_key);
        Ok((
            key_context,
            root_shared_key,
            key_data.key_name.clone(),
            key_data.purpose,
        ))
    }

    pub fn sub_key_events(&self, stream: StreamSink<KeyState>) -> Result<()> {
        self.0.sub_key_events(SinkWrap(stream));
        Ok(())
    }

    #[frb(sync)]
    pub fn access_structures_involving_device(
        &self,
        device_id: DeviceId,
    ) -> Vec<AccessStructureRef> {
        self.0
            .frost_keys()
            .into_iter()
            .flat_map(|frost_key| {
                frost_key
                    .access_structures()
                    .filter(|access_structure| access_structure.contains_device(device_id))
                    .map(|access_structure| access_structure.access_structure_ref())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[frb(sync)]
    pub fn frost_keys_involving_device(&self, device_id: DeviceId) -> Vec<FrostKey> {
        self.0
            .frost_keys()
            .into_iter()
            .filter(|coord_frost_key| {
                coord_frost_key
                    .access_structures()
                    .any(|coord_access_structure| coord_access_structure.contains_device(device_id))
            })
            .map(FrostKey::from)
            .collect()
    }

    #[frb(sync)]
    pub fn get_frost_key(&self, key_id: KeyId) -> Option<FrostKey> {
        self.0.get_frost_key(key_id).map(FrostKey::from)
    }

    #[frb(sync)]
    pub fn get_access_structure(&self, as_ref: AccessStructureRef) -> Option<AccessStructure> {
        self.0.get_access_structure(as_ref)
    }

    /// Whether the app's key can actually decrypt an existing wallet. Distinguishes
    /// a wallet the coordinator has never heard of (a lookup miss, not a key
    /// problem) from a known wallet the held key cannot open — only the latter
    /// warrants advising recovery. Existence is checked without the key so a wrong
    /// key can never masquerade as an unknown wallet.
    #[frb(sync)]
    pub fn wallet_key_status(
        &self,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
    ) -> WalletKeyStatus {
        if self.0.get_access_structure(access_structure_ref).is_none() {
            return WalletKeyStatus::Unknown;
        }
        if self
            .0
            .inner()
            .root_shared_key(access_structure_ref, encryption_key)
            .is_some()
        {
            WalletKeyStatus::Ok
        } else {
            WalletKeyStatus::WrongKey
        }
    }

    pub fn delete_key(&self, key_id: KeyId) -> Result<()> {
        self.0.delete_key(key_id)
    }

    pub fn delete_share(
        &self,
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
    ) -> Result<()> {
        self.0.delete_share(access_structure_ref, device_id)
    }

    pub fn erase_device(&self, device_id: DeviceId, sink: StreamSink<EraseDeviceState>) {
        self.0.erase_device(device_id, SinkWrap(sink));
    }

    pub fn erase_all_devices(&self) {
        self.0.erase_all_devices();
    }

    /// Developer tool so two app instances on one host don't fight over the same devices.
    #[frb(sync)]
    pub fn set_usb_enabled(&self, enabled: bool) {
        self.0.set_usb_enabled(enabled);
    }

    #[frb(sync)]
    pub fn usb_enabled(&self) -> bool {
        self.0.usb_enabled()
    }

    pub fn cancel_protocol(&self) {
        self.0.cancel_protocol()
    }

    #[frb(sync)]
    pub fn get_device_name(&self, id: DeviceId) -> Option<String> {
        self.0.get_device_name(id)
    }

    /// The case colour on file for a device. Show it only while that device is disconnected: the
    /// hardware announcing a connected id hasn't proven anything until its
    /// [`ConnectedDevice`](super::device_list::ConnectedDevice)'s `genuine` status says so.
    #[frb(sync)]
    pub fn get_device_case_color(&self, id: DeviceId) -> Option<CaseColor> {
        self.0.get_device_case_color(id)
    }

    /// Whether this build can run the genuine check at all — false when no genuine
    /// certificate key was compiled in, in which case every device stays `Unverified`
    /// and the UI shouldn't imply a verdict it never attempted.
    #[frb(sync)]
    pub fn genuine_check_enabled(&self) -> bool {
        self.0.genuine_check_enabled()
    }

    #[frb(ignore)]
    pub(crate) fn call_finalize_remote_recovery(
        &self,
        ras: &frostsnap_core::coordinator::restoration::RecoveringAccessStructure,
        key_name: String,
        purpose: KeyPurpose,
        my_local_devices: &std::collections::BTreeSet<DeviceId>,
        encryption_key: SymmetricKey,
        rng: &mut impl frostsnap_core::schnorr_fun::fun::rand_core::RngCore,
    ) -> Result<AccessStructureRef> {
        self.0.finalize_remote_recovery_from_transport(
            ras,
            key_name,
            purpose,
            my_local_devices,
            encryption_key,
            rng,
        )
    }
}

fn participant_shares(
    participants: Vec<frostsnap_nostr::ChannelParticipant>,
) -> Result<Vec<frostsnap_nostr::channel::ParticipantShares>> {
    participants
        .into_iter()
        .map(|p| {
            let share_indices = p
                .share_indices
                .into_iter()
                .map(|i| {
                    let nz = core::num::NonZeroU32::new(i)
                        .ok_or_else(|| anyhow!("share index must be non-zero"))?;
                    Ok(ShareIndex::from(nz))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(frostsnap_nostr::channel::ParticipantShares {
                pubkey: p.pubkey,
                share_indices,
            })
        })
        .collect()
}
