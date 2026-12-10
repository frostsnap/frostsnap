pub use crate::api::firmware::{FirmwareUpgradeEligibility, FirmwareVersion};
use anyhow::Result;
use flutter_rust_bridge::frb;
use frostsnap_coordinator::firmware::FirmwareFeatures;
pub use frostsnap_coordinator::frostsnap_comms::signer_protocol::{
    SignerAnnouncement, SignerProtocolVersion,
};
use frostsnap_coordinator::signer_identity::SignerIdentity;
use frostsnap_coordinator::DeviceMode;
use frostsnap_core::{AccessStructureRef, DeviceId};

use crate::{frb_generated::StreamSink, sink_wrap::SinkWrap};

#[derive(Clone, Debug)]
pub enum DeviceListChangeKind {
    Added,
    Removed,
    Named,
    RecoveryMode,
    /// Its genuine status changed.
    Refreshed,
}

pub use frostsnap_coordinator::frostsnap_comms::genuine_certificate::CaseColor;

/// The case colour from a verified certificate. A certificate on file does not make the device in
/// front of the user genuine; only [`GenuineStatus::Genuine`] does.
#[frb(mirror(CaseColor))]
pub enum _CaseColor {
    Black,
    Orange,
    Silver,
    Blue,
    Red,
    /// A colour this build has no name for.
    Other(u32),
}

/// What the factory certified about a device, from a verified certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenuineCertificate {
    pub serial: String,
    pub revision: String,
    pub case_color: CaseColor,
    /// Unix seconds, UTC.
    pub provisioned_at: u64,
    /// PKCS#1 DER encoding of the device's DS (RSA) public key.
    pub ds_public_key: Vec<u8>,
}

impl GenuineCertificate {
    #[frb(ignore)]
    pub fn from_body(
        body: &frostsnap_coordinator::frostsnap_comms::genuine_certificate::CertificateBody,
    ) -> Self {
        Self {
            serial: body.serial_number(),
            revision: body.revision().to_string(),
            case_color: body.case_color(),
            provisioned_at: body.provisioned_at(),
            ds_public_key: body.ds_public_key().0.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenuineStatus {
    /// Not proven for this connection, so nothing about the device is shown, not even a
    /// certificate on file.
    Unverified { firmware_supports_check: bool },
    /// Proven for this connection.
    Genuine { certificate: GenuineCertificate },
}

impl GenuineStatus {
    #[frb(ignore)]
    pub fn from_coordinator(status: frostsnap_coordinator::genuine_check::GenuineStatus) -> Self {
        use frostsnap_coordinator::genuine_check::GenuineStatus as S;
        match status {
            S::Unverified {
                firmware_supports_check,
            } => GenuineStatus::Unverified {
                firmware_supports_check,
            },
            S::Genuine { certificate } => GenuineStatus::Genuine {
                certificate: GenuineCertificate::from_body(&certificate),
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeviceListChange {
    pub kind: DeviceListChangeKind,
    pub index: u32,
    pub device: ConnectedDevice,
}

#[derive(Clone, Debug)]
pub struct DeviceListUpdate {
    pub changes: Vec<DeviceListChange>,
    pub state: DeviceListState,
}

#[derive(Clone, Debug)]
pub struct DeviceListState {
    pub devices: Vec<ConnectedDevice>,
    /// Announced devices not in `devices` because they haven't registered or asked for a name. A
    /// device can stay here as long as it likes, so presence is decided by both lists.
    pub unlisted: Vec<ConnectedDevice>,
    pub state_id: u32,
}

/// Whether a device is in recovery mode, and what it still has outstanding. The two are not
/// independent — pending consolidations only exist in recovery — so they are one value rather
/// than a bool beside a list that could disagree with it.
#[derive(Clone, Debug, PartialEq)]
pub enum RecoveryMode {
    Off,
    On {
        /// Wallets with DEFERRED consolidation work — the coordinator's
        /// `pending_physical_consolidations`, i.e. work left over from restorations that have
        /// already finished. Non-empty is the re-plug discovery the background auto-exit acts
        /// on, resolving each wallet's key separately.
        ///
        /// EMPTY IS NORMAL, and it does **not** mean the device has nothing outstanding: an
        /// app-driven restoration can still have consolidation in flight via
        /// `tmp_waiting_consolidate`. It means only that there is no *deferred* work for the
        /// background auto-exit to pick up, because the active flow owns whatever it has in
        /// progress and takes the device back out of recovery itself.
        pending: Vec<AccessStructureRef>,
    },
}

/// How a third-party signer introduced itself.
#[frb(mirror(SignerAnnouncement))]
pub struct _SignerAnnouncement {
    pub protocol: SignerProtocolVersion,
    pub maker: String,
    pub model: String,
    pub software_version: String,
}

#[frb(mirror(SignerProtocolVersion))]
pub struct _SignerProtocolVersion(pub u16);

#[derive(Clone, Debug)]
pub struct ConnectedDevice {
    pub name: Option<String>,
    /// `None` for a third-party signer, which runs no Frostsnap firmware.
    pub firmware: Option<FirmwareVersion>,
    /// `Some` for a signer from another maker.
    pub third_party: Option<SignerAnnouncement>,
    pub latest_firmware: Option<FirmwareVersion>,
    pub id: DeviceId,
    pub recovery_mode: RecoveryMode,
    pub genuine: GenuineStatus,
}

impl ConnectedDevice {
    /// A device as the coordinator first sees it, before it has a name.
    #[frb(ignore)]
    pub(crate) fn connected(
        id: DeviceId,
        identity: SignerIdentity,
        latest_firmware: Option<FirmwareVersion>,
    ) -> Self {
        let genuine = GenuineStatus::Unverified {
            firmware_supports_check: identity.features().genuine_check,
        };
        let (firmware, third_party) = match identity {
            SignerIdentity::Frostsnap(firmware) => (Some(firmware), None),
            SignerIdentity::ThirdParty(announcement) => (None, Some(announcement)),
        };
        Self {
            name: None,
            firmware,
            third_party,
            latest_firmware,
            id,
            recovery_mode: RecoveryMode::Off,
            genuine,
        }
    }

    /// The identity [`Self::connected`] was given. `None` only for a device built outside Rust
    /// with neither field set.
    #[frb(ignore)]
    pub(crate) fn identity(&self) -> Option<SignerIdentity> {
        match (&self.third_party, self.firmware) {
            (Some(announcement), _) => Some(SignerIdentity::ThirdParty(announcement.clone())),
            (None, Some(firmware)) => Some(SignerIdentity::Frostsnap(firmware)),
            (None, None) => None,
        }
    }

    #[frb(ignore)]
    pub(crate) fn features(&self) -> FirmwareFeatures {
        self.identity()
            .map(|identity| identity.features())
            .unwrap_or_default()
    }

    #[frb(sync)]
    pub fn ready(&self) -> bool {
        self.name.is_some() && self.firmware_is_up_to_date()
    }

    /// Whether an upgrade is available *and* possible.
    ///
    /// False both when the device is current and when nothing can be done —
    /// no firmware bundled in the app, or a device newer than the app knows
    /// about. Those are not the same as "up to date", but offering the user an
    /// upgrade that would be refused is worse than saying nothing, so they are
    /// the same answer here. Callers that mean "is this device current" want
    /// [`firmware_is_up_to_date`] instead.
    #[frb(sync)]
    pub fn needs_firmware_upgrade(&self) -> bool {
        matches!(
            self.firmware_upgrade_eligibility(),
            FirmwareUpgradeEligibility::CanUpgrade
        )
    }

    /// A third-party signer counts: it has no Frostsnap firmware to be behind on.
    #[frb(ignore)]
    pub(crate) fn firmware_is_up_to_date(&self) -> bool {
        matches!(
            self.firmware_upgrade_eligibility(),
            FirmwareUpgradeEligibility::UpToDate | FirmwareUpgradeEligibility::NotApplicable
        )
    }

    #[frb(sync)]
    pub fn firmware_upgrade_eligibility(&self) -> FirmwareUpgradeEligibility {
        match self.identity() {
            Some(identity) => identity.upgrade_eligibility(self.latest_firmware.as_ref()),
            None => FirmwareUpgradeEligibility::CannotUpgrade {
                reason: "Unknown device".to_string(),
            },
        }
    }

    #[frb(ignore)]
    pub(crate) fn device_mode(&self) -> DeviceMode {
        if self.name.is_none() {
            DeviceMode::Blank
        } else if matches!(self.recovery_mode, RecoveryMode::On { .. }) {
            DeviceMode::Recovery
        } else {
            DeviceMode::Ready
        }
    }
}

impl DeviceListState {
    #[frb(sync)]
    pub fn get_device(&self, id: DeviceId) -> Option<ConnectedDevice> {
        self.devices.iter().find(|device| device.id == id).cloned()
    }

    /// The device announced under `id`, whether or not it is listed.
    #[frb(sync)]
    pub fn get_connected(&self, id: DeviceId) -> Option<ConnectedDevice> {
        self.devices
            .iter()
            .chain(&self.unlisted)
            .find(|device| device.id == id)
            .cloned()
    }
}

impl super::coordinator::Coordinator {
    #[frb(sync)]
    pub fn device_at_index(&self, index: usize) -> Option<ConnectedDevice> {
        self.0.device_at_index(index)
    }

    #[frb(sync)]
    pub fn device_list_state(&self) -> DeviceListState {
        self.0.device_list_state()
    }

    pub fn sub_device_events(&self, sink: StreamSink<DeviceListUpdate>) -> Result<()> {
        self.0.sub_device_events(SinkWrap(sink));
        Ok(())
    }

    #[frb(sync)]
    pub fn get_connected_device(&self, id: DeviceId) -> Option<ConnectedDevice> {
        self.0.get_connected_device(id)
    }
}
