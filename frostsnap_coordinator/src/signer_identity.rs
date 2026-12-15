//! What a connected signer is: Frostsnap firmware, known by the digest it announced, or another
//! maker's signer, known by its announcement. Upgrades, features and the genuine check all follow
//! from it.

use crate::firmware::{FirmwareFeatures, FirmwareUpgradeEligibility, FirmwareVersion};
use frostsnap_comms::signer_protocol::SignerAnnouncement;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignerIdentity {
    Frostsnap(FirmwareVersion),
    /// The USB manager registers only a signer that speaks a supported protocol version.
    ThirdParty(SignerAnnouncement),
}

impl SignerIdentity {
    pub fn features(&self) -> FirmwareFeatures {
        match self {
            SignerIdentity::Frostsnap(firmware) => firmware.features(),
            // A protocol version this app doesn't know promises nothing.
            SignerIdentity::ThirdParty(announcement) => {
                announcement.protocol.features().unwrap_or_default()
            }
        }
    }

    /// Whether `latest`, the firmware this app carries, can be installed. Only Frostsnap firmware
    /// is ever upgraded.
    pub fn upgrade_eligibility(
        &self,
        latest: Option<&FirmwareVersion>,
    ) -> FirmwareUpgradeEligibility {
        match self {
            SignerIdentity::Frostsnap(firmware) => match latest {
                Some(latest) => latest.check_upgrade_eligibility(&firmware.digest),
                None => FirmwareUpgradeEligibility::CannotUpgrade {
                    reason: "No firmware available in app".to_string(),
                },
            },
            SignerIdentity::ThirdParty(_) => FirmwareUpgradeEligibility::NotApplicable,
        }
    }

    pub fn is_third_party(&self) -> bool {
        matches!(self, SignerIdentity::ThirdParty(_))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::firmware::VersionNumber;
    use frostsnap_comms::signer_protocol::{SignerProtocolVersion, SIGNER_PROTOCOL_V1};
    use frostsnap_comms::Sha256Digest;
    use frostsnap_core::hex;

    fn digest(hex_digest: &str) -> Sha256Digest {
        Sha256Digest(hex::decode(hex_digest).unwrap().try_into().unwrap())
    }

    fn v0_3_0() -> FirmwareVersion {
        FirmwareVersion::new(digest(
            "6273dc08ca7c805fa70ac8feeb98c62f7b6fcb337fb1cd8412f24f0d6dda51f7",
        ))
    }

    fn v0_2_0() -> FirmwareVersion {
        FirmwareVersion::new(digest(
            "e432d313c7698b1e8843b10ba95efa8c28e66a5723b966c56c156687d09d16e0",
        ))
    }

    fn dev(byte: u8) -> FirmwareVersion {
        FirmwareVersion::new(Sha256Digest([byte; 32]))
    }

    fn acme(protocol: SignerProtocolVersion) -> SignerIdentity {
        SignerIdentity::ThirdParty(SignerAnnouncement {
            protocol,
            maker: "Acme".into(),
            model: "S1".into(),
            software_version: "0.1.0".into(),
        })
    }

    fn cannot(reason: &str) -> FirmwareUpgradeEligibility {
        FirmwareUpgradeEligibility::CannotUpgrade {
            reason: reason.into(),
        }
    }

    #[test]
    fn frostsnap_eligibility_unchanged() {
        use FirmwareUpgradeEligibility::*;
        const NEWER: &str =
            "Device firmware version newer app. Cannot downgrade firmware. Upgrade the app.";
        const DEV_APP: &str = "This is a development app. Cannot upgrade proper device.";
        let cases = [
            (None, v0_3_0(), cannot("No firmware available in app")),
            (Some(v0_3_0()), v0_3_0(), UpToDate),
            (Some(v0_3_0()), v0_2_0(), CanUpgrade),
            (Some(v0_2_0()), v0_3_0(), cannot(NEWER)),
            (Some(dev(0xaa)), dev(0xbb), CanUpgrade),
            (Some(dev(0xaa)), dev(0xaa), UpToDate),
            (Some(v0_3_0()), dev(0xbb), cannot(NEWER)),
            (Some(dev(0xaa)), v0_3_0(), cannot(DEV_APP)),
        ];
        for (latest, device, expected) in cases {
            let identity = SignerIdentity::Frostsnap(device);
            assert_eq!(
                identity.upgrade_eligibility(latest.as_ref()),
                expected,
                "app {latest:?}, device {device:?}"
            );
        }
    }

    #[test]
    fn frostsnap_features_come_from_its_firmware() {
        for firmware in [v0_3_0(), v0_2_0(), dev(0xaa)] {
            let identity = SignerIdentity::Frostsnap(firmware);
            assert_eq!(identity.features(), firmware.features());
            assert!(!identity.is_third_party());
        }
        assert_eq!(v0_2_0().version, Some(VersionNumber::new(0, 2, 0)));
        assert!(!SignerIdentity::Frostsnap(v0_2_0()).features().check_backup);
    }

    #[test]
    fn a_supported_third_party_signer_is_never_offered_firmware() {
        let identity = acme(SIGNER_PROTOCOL_V1);
        assert!(identity.is_third_party());
        assert_eq!(identity.features(), SIGNER_PROTOCOL_V1.features().unwrap());
        for latest in [None, Some(v0_3_0()), Some(dev(0xaa))] {
            assert_eq!(
                identity.upgrade_eligibility(latest.as_ref()),
                FirmwareUpgradeEligibility::NotApplicable
            );
        }
    }

    #[test]
    fn an_unknown_protocol_promises_no_features() {
        assert_eq!(
            acme(SignerProtocolVersion(2)).features(),
            FirmwareFeatures::default()
        );
    }
}
