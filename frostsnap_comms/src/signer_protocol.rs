//! The Frostsnap Signer Protocol: how a signer that isn't running Frostsnap firmware says what it
//! is. `docs/signer-protocol.md` is the written form; the tests below pin its bytes.

use crate::firmware_version::FirmwareFeatures;
use crate::{EncapsBody, WireDeviceSendBody, BINCODE_CONFIG, DEVICE_NAME_MAX_LENGTH};
use alloc::string::String;

/// A version of the signer protocol. It numbers the protocol from here on; Frostsnap firmware is
/// still told apart by its digest.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SignerProtocolVersion(pub u16);

impl core::fmt::Display for SignerProtocolVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// The message set of Frostsnap firmware 0.4, without firmware upgrade, the genuine check and
/// factory attestation.
pub const SIGNER_PROTOCOL_V1: SignerProtocolVersion = SignerProtocolVersion(1);

/// The versions this build speaks.
pub const SUPPORTED_SIGNER_PROTOCOLS: &[SignerProtocolVersion] = &[SIGNER_PROTOCOL_V1];

impl SignerProtocolVersion {
    /// What a signer speaking this version supports, or `None` if this build doesn't speak it.
    pub fn features(self) -> Option<FirmwareFeatures> {
        match self {
            SIGNER_PROTOCOL_V1 => Some(FirmwareFeatures {
                upgrade_digest_no_sig: false,
                check_backup: true,
                genuine_check: false,
            }),
            _ => None,
        }
    }
}

/// The USB product string that marks a serial port as a signer, whatever its USB vendor and
/// product ids. Matched exactly.
pub const SIGNER_USB_PRODUCT: &str = "FROST Signer";

/// The most bytes each string in a [`SignerAnnouncement`] may have.
pub const ANNOUNCE_FIELD_MAX: usize = 32;

/// How a third-party signer introduces itself, in place of Frostsnap's firmware digest.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub struct SignerAnnouncement {
    pub protocol: SignerProtocolVersion,
    pub maker: String,
    pub model: String,
    pub software_version: String,
}

/// Why an announcement was refused. Each carries the name of the field at fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnouncementError {
    Empty(&'static str),
    TooLong(&'static str),
    NotPrintableAscii(&'static str),
    SurroundingSpace(&'static str),
}

impl core::fmt::Display for AnnouncementError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            AnnouncementError::Empty(field) => write!(f, "{field} is empty"),
            AnnouncementError::TooLong(field) => write!(f, "{field} is too long"),
            AnnouncementError::NotPrintableAscii(field) => {
                write!(f, "{field} has a character outside printable ASCII")
            }
            AnnouncementError::SurroundingSpace(field) => {
                write!(f, "{field} starts or ends with a space")
            }
        }
    }
}

impl SignerAnnouncement {
    /// Each string is shown to the user, so each must be non-empty, at most
    /// [`ANNOUNCE_FIELD_MAX`] bytes, printable ASCII (`0x20`–`0x7e`) only, and must not start or
    /// end with a space. Nothing in it can hide, reorder or pad the text around it.
    pub fn validate(&self) -> Result<(), AnnouncementError> {
        let fields = [
            ("maker", &self.maker),
            ("model", &self.model),
            ("software_version", &self.software_version),
        ];
        for (field, value) in fields {
            check_shown_text(field, value, ANNOUNCE_FIELD_MAX)?;
        }
        Ok(())
    }
}

/// The name a third-party signer gives itself, checked like its announcement: it is shown beside
/// it and in messages to the user. At most [`DEVICE_NAME_MAX_LENGTH`] bytes.
pub fn validate_signer_name(name: &str) -> Result<(), AnnouncementError> {
    check_shown_text("name", name, DEVICE_NAME_MAX_LENGTH)
}

/// `DeviceSendBody::SetName`'s bincode index. The tests pin it with the rest of the protocol's
/// bytes.
const SET_NAME_INDEX: u32 = 3;

/// The name in a `SetName` body as it was sent. Decoding a [`DeviceName`](crate::DeviceName) cuts a
/// long name to fit, which Frostsnap firmware's names have always relied on, so a third-party
/// signer's name is read here, before the cut, to be checked with [`validate_signer_name`]. `None`
/// unless the body is a `SetName` sent as `EncapsV0`, the only form the signer protocol allows.
pub fn name_as_sent(body: &WireDeviceSendBody) -> Option<String> {
    let WireDeviceSendBody::EncapsV0(EncapsBody(bytes)) = body else {
        return None;
    };
    let (index, index_len): (u32, _) = bincode::decode_from_slice(bytes, BINCODE_CONFIG).ok()?;
    if index != SET_NAME_INDEX {
        return None;
    }
    let (name, _) = bincode::decode_from_slice(&bytes[index_len..], BINCODE_CONFIG).ok()?;
    Some(name)
}

fn check_shown_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), AnnouncementError> {
    if value.is_empty() {
        return Err(AnnouncementError::Empty(field));
    }
    if value.len() > max_bytes {
        return Err(AnnouncementError::TooLong(field));
    }
    if !value.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        return Err(AnnouncementError::NotPrintableAscii(field));
    }
    if value.starts_with(' ') || value.ends_with(' ') {
        return Err(AnnouncementError::SurroundingSpace(field));
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        CoordinatorSendBody, CoordinatorSendMessage, Destination, DeviceName, DeviceSendBody,
        DeviceSendMessage, Downstream, NameCommand, ReceiveSerial, Sha256Digest, Upstream,
        WireDeviceSendBody, BINCODE_CONFIG,
    };
    use bincode::error::DecodeError;
    use frostsnap_core::DeviceId;

    fn acme() -> SignerAnnouncement {
        SignerAnnouncement {
            protocol: SIGNER_PROTOCOL_V1,
            maker: "Acme".into(),
            model: "S1".into(),
            software_version: "0.1.0".into(),
        }
    }

    /// Frostsnap firmware's announcement must keep its bytes, or every device in the field stops
    /// being recognised.
    #[test]
    fn frostsnap_announce_bytes_unchanged() {
        let announce = WireDeviceSendBody::Announce {
            firmware_digest: Sha256Digest([0x11; 32]),
        };
        let mut expected = vec![0x02];
        expected.extend([0x11; 32]);
        assert_eq!(
            bincode::encode_to_vec(announce, BINCODE_CONFIG).unwrap(),
            expected
        );
    }

    /// docs/signer-protocol.md quotes these bytes.
    #[test]
    fn announce_signer_bytes() {
        let wire = WireDeviceSendBody::from(DeviceSendBody::AnnounceSigner(acme()));
        let bytes = bincode::encode_to_vec(&wire, BINCODE_CONFIG).unwrap();
        #[rustfmt::skip]
        let expected = [
            0x07,                         // WireDeviceSendBody::EncapsV0
            0x10,                         // 16 encapsulated bytes follow
            0x0a,                         // DeviceSendBody::AnnounceSigner
            0x01,                         // protocol: v1
            0x04, b'A', b'c', b'm', b'e', // maker
            0x02, b'S', b'1',             // model
            0x05, b'0', b'.', b'1', b'.', b'0', // software_version
        ];
        assert_eq!(bytes, expected);

        let (decoded, _): (WireDeviceSendBody, _) =
            bincode::decode_from_slice(&bytes, BINCODE_CONFIG).unwrap();
        assert_eq!(decoded, wire);
        assert!(matches!(
            decoded.decode(),
            Ok(DeviceSendBody::AnnounceSigner(announcement)) if announcement == acme()
        ));
    }

    fn frame<T: bincode::Encode>(frame: T) -> alloc::vec::Vec<u8> {
        bincode::encode_to_vec(frame, BINCODE_CONFIG).unwrap()
    }

    /// The frames of the handshake around the announcement, as docs/signer-protocol.md quotes them.
    #[test]
    fn handshake_frames() {
        let id = DeviceId([0x02; 33]);

        assert_eq!(
            frame(ReceiveSerial::<Downstream>::MagicBytes(Default::default())),
            [0x00, 0xff, 0xe4, 0x31, 0xb8, 0x02, 0x8b, 0x08],
            "signer to app"
        );
        assert_eq!(
            frame(ReceiveSerial::<Upstream>::MagicBytes(Default::default())),
            [0x00, 0xff, 0x5d, 0xa3, 0x85, 0xd4, 0xee, 0x5a],
            "app to signer"
        );

        let announce = frame(ReceiveSerial::<Downstream>::Message(
            DeviceSendMessage {
                from: id,
                body: DeviceSendBody::AnnounceSigner(acme()),
            }
            .into(),
        ));
        assert_eq!(announce[0], 0x01, "ReceiveSerial::Message");
        assert_eq!(announce[1..34], id.0);
        assert_eq!(
            announce[34..],
            frame(WireDeviceSendBody::from(DeviceSendBody::AnnounceSigner(
                acme()
            )))
        );

        let ack = frame(ReceiveSerial::<Upstream>::Message(
            CoordinatorSendMessage::to(id, CoordinatorSendBody::AnnounceAck).into(),
        ));
        let mut expected = vec![0x01, 0x01, 0x01]; // Message, Destination::Particular, one id
        expected.extend(id.0);
        expected.push(0x02); // WireCoordinatorSendBody::AnnounceAck
        assert_eq!(ack, expected);

        assert_eq!(frame(ReceiveSerial::<Downstream>::Conch), [0x02]);
        assert_eq!(frame(ReceiveSerial::<Downstream>::Reset), [0x03]);
    }

    /// docs/signer-protocol.md: kinds 0x04 to 0x0c are reserved and decode, so a receiver can
    /// ignore them; any later kind is a decode error.
    #[test]
    fn reserved_frame_kinds() {
        let kind = |byte: u8| {
            bincode::decode_from_slice::<ReceiveSerial<Downstream>, _>(&[byte], BINCODE_CONFIG)
        };
        for reserved in 0x04..=0x0c {
            assert!(kind(reserved).is_ok(), "{reserved:#04x}");
        }
        assert!(matches!(
            kind(0x0d),
            Err(DecodeError::UnexpectedVariant { found: 13, .. })
        ));
    }

    /// The other frames docs/signer-protocol.md quotes: naming, and cancel.
    #[test]
    fn naming_and_cancel_frames() {
        let id = DeviceId([0x02; 33]);
        let message = |body: DeviceSendBody| frame(WireDeviceSendBody::from(body));
        assert_eq!(message(DeviceSendBody::NeedName), [0x07, 0x01, 0x05]);
        let bob = DeviceName::try_from("Bob").unwrap();
        assert_eq!(
            message(DeviceSendBody::SetName { name: bob.clone() }),
            [0x07, 0x05, 0x03, 0x03, b'B', b'o', b'b']
        );

        let preview = frame(ReceiveSerial::<Upstream>::Message(
            CoordinatorSendMessage::to(id, CoordinatorSendBody::Naming(NameCommand::Preview(bob)))
                .into(),
        ));
        let mut expected = vec![0x01, 0x01, 0x01];
        expected.extend(id.0);
        // EncapsV0, 6 bytes: Naming, Preview, "Bob"
        expected.extend([0x05, 0x06, 0x01, 0x00, 0x03, b'B', b'o', b'b']);
        assert_eq!(preview, expected);

        let cancel_all = frame(ReceiveSerial::<Upstream>::Message(
            CoordinatorSendMessage {
                target_destinations: Destination::All,
                message_body: CoordinatorSendBody::Cancel,
            }
            .into(),
        ));
        assert_eq!(cancel_all, [0x01, 0x00, 0x03]);
    }

    /// `DeviceSendBody` as master (cd9de48) has it, before `AnnounceSigner`. Payloads an older
    /// decoder never reaches in these tests are stubbed.
    #[derive(bincode::Decode, Debug, PartialEq)]
    enum MasterDeviceSendBody {
        Core(()),
        Debug { message: alloc::string::String },
        Announce { firmware_digest: Sha256Digest },
        SetName { name: DeviceName },
        DisconnectDownstream,
        NeedName,
        _LegacyAckUpgradeMode,
        Misc(()),
        _LegacySignedChallenge(()),
        GenuineCheck(()),
    }

    fn encapsulated(body: DeviceSendBody) -> alloc::vec::Vec<u8> {
        bincode::encode_to_vec(body, BINCODE_CONFIG).unwrap()
    }

    /// An older app can't decode the announcement, so it ignores it rather than misreading it.
    #[test]
    fn older_decoder_rejects_announce_signer() {
        let bytes = encapsulated(DeviceSendBody::AnnounceSigner(acme()));
        let result: Result<(MasterDeviceSendBody, usize), _> =
            bincode::decode_from_slice(&bytes, BINCODE_CONFIG);
        assert!(matches!(
            result,
            Err(DecodeError::UnexpectedVariant { found: 10, .. })
        ));
    }

    /// Appending a variant leaves the ones before it where an older decoder expects them.
    #[test]
    fn older_decoder_still_reads_existing_variants() {
        let digest = Sha256Digest([0x11; 32]);
        let name = DeviceName::try_from("Alice").unwrap();
        let cases = [
            (
                DeviceSendBody::Debug {
                    message: "hi".into(),
                },
                MasterDeviceSendBody::Debug {
                    message: "hi".into(),
                },
            ),
            (
                DeviceSendBody::Announce {
                    firmware_digest: digest,
                },
                MasterDeviceSendBody::Announce {
                    firmware_digest: digest,
                },
            ),
            (
                DeviceSendBody::SetName { name: name.clone() },
                MasterDeviceSendBody::SetName { name },
            ),
            (
                DeviceSendBody::DisconnectDownstream,
                MasterDeviceSendBody::DisconnectDownstream,
            ),
            (DeviceSendBody::NeedName, MasterDeviceSendBody::NeedName),
            (
                DeviceSendBody::_LegacyAckUpgradeMode,
                MasterDeviceSendBody::_LegacyAckUpgradeMode,
            ),
        ];
        for (body, expected) in cases {
            let (decoded, _): (MasterDeviceSendBody, _) =
                bincode::decode_from_slice(&encapsulated(body), BINCODE_CONFIG).unwrap();
            assert_eq!(decoded, expected);
        }
    }

    fn with_maker(maker: &str) -> SignerAnnouncement {
        SignerAnnouncement {
            maker: maker.into(),
            ..acme()
        }
    }

    #[test]
    fn validate_bounds() {
        assert_eq!(acme().validate(), Ok(()));
        for fine in [
            "a".repeat(ANNOUNCE_FIELD_MAX),
            "Acme Signers Inc".into(),
            "~!#$%&'()*+,-./:;<=>?@[]^_`{|}".into(),
        ] {
            assert_eq!(with_maker(&fine).validate(), Ok(()), "{fine:?}");
        }
        assert_eq!(
            with_maker("").validate(),
            Err(AnnouncementError::Empty("maker"))
        );
        let model = SignerAnnouncement {
            model: "".into(),
            ..acme()
        };
        assert_eq!(model.validate(), Err(AnnouncementError::Empty("model")));
        assert_eq!(
            with_maker(&"a".repeat(ANNOUNCE_FIELD_MAX + 1)).validate(),
            Err(AnnouncementError::TooLong("maker"))
        );
    }

    /// Strings are shown to the user, so nothing that could hide or reorder text gets through.
    #[test]
    fn validate_allows_printable_ascii_only() {
        for bad in [
            "a\nb",
            "a\tb",
            "Acme\u{7f}",
            "Acm\u{e9}",
            "\u{202e}emcA",
            "Ac\u{200b}me",
        ] {
            assert_eq!(
                with_maker(bad).validate(),
                Err(AnnouncementError::NotPrintableAscii("maker")),
                "{bad:?}"
            );
        }
        let software_version = SignerAnnouncement {
            software_version: "1\u{0}".into(),
            ..acme()
        };
        assert_eq!(
            software_version.validate(),
            Err(AnnouncementError::NotPrintableAscii("software_version"))
        );
    }

    /// A third-party signer's name is shown like its announcement, and checked the same way.
    #[test]
    fn signer_names_follow_the_announcement_rule() {
        assert_eq!(validate_signer_name("Bob"), Ok(()));
        assert_eq!(validate_signer_name("Cold storage 2"), Ok(()));
        assert_eq!(
            validate_signer_name(""),
            Err(AnnouncementError::Empty("name"))
        );
        assert_eq!(
            validate_signer_name(&"a".repeat(DEVICE_NAME_MAX_LENGTH + 1)),
            Err(AnnouncementError::TooLong("name"))
        );
        for bad in ["B\u{202e}ob", "Bo\u{e9}", "a\nb"] {
            assert_eq!(
                validate_signer_name(bad),
                Err(AnnouncementError::NotPrintableAscii("name")),
                "{bad:?}"
            );
        }
        for bad in [" Bob", "Bob ", "  "] {
            assert_eq!(
                validate_signer_name(bad),
                Err(AnnouncementError::SurroundingSpace("name")),
                "{bad:?}"
            );
        }
    }

    /// Decoding cuts a name too long for a `DeviceName`, and Frostsnap firmware's names keep that
    /// cut. A signer's name is read before the cut, so the app can refuse a long one.
    #[test]
    fn a_name_is_read_as_sent() {
        let long = "Vault Master 3000";
        let mut set_name = vec![0x03, long.len() as u8]; // DeviceSendBody::SetName, then the name
        set_name.extend(long.as_bytes());
        let sent = WireDeviceSendBody::EncapsV0(EncapsBody(set_name));
        assert_eq!(name_as_sent(&sent).as_deref(), Some(long));
        assert_eq!(
            validate_signer_name(long),
            Err(AnnouncementError::TooLong("name"))
        );
        assert!(matches!(
            sent.decode(),
            Ok(DeviceSendBody::SetName { name }) if name.as_str() == "Vault Master 3"
        ));

        let bob = DeviceName::try_from("Bob").unwrap();
        let set_bob = DeviceSendBody::SetName { name: bob.clone() };
        assert_eq!(
            name_as_sent(&WireDeviceSendBody::from(set_bob)).as_deref(),
            Some("Bob")
        );
        let not_encapsulated = WireDeviceSendBody::SetName { name: bob };
        assert_eq!(name_as_sent(&not_encapsulated), None);
        let need_name = WireDeviceSendBody::from(DeviceSendBody::NeedName);
        assert_eq!(name_as_sent(&need_name), None);
    }

    #[test]
    fn validate_refuses_surrounding_spaces() {
        for bad in [" Acme", "Acme ", "   "] {
            assert_eq!(
                with_maker(bad).validate(),
                Err(AnnouncementError::SurroundingSpace("maker")),
                "{bad:?}"
            );
        }
    }

    /// The app accepts exactly the versions in the list, and asks each for its features, so the
    /// two must agree on every version.
    #[test]
    fn supported_versions_are_exactly_those_with_features() {
        for n in 0..=u16::MAX {
            let version = SignerProtocolVersion(n);
            assert_eq!(
                version.features().is_some(),
                SUPPORTED_SIGNER_PROTOCOLS.contains(&version),
                "{version}"
            );
        }
    }

    #[test]
    fn v1_features() {
        assert_eq!(
            SIGNER_PROTOCOL_V1.features(),
            Some(FirmwareFeatures {
                upgrade_digest_no_sig: false,
                check_backup: true,
                genuine_check: false,
            })
        );
        assert_eq!(SignerProtocolVersion(2).features(), None);
        assert!(SUPPORTED_SIGNER_PROTOCOLS
            .iter()
            .all(|protocol| protocol.features().is_some()));
        assert_eq!(
            alloc::string::ToString::to_string(&SIGNER_PROTOCOL_V1),
            "v1"
        );
    }
}
