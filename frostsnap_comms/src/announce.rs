use crate::{
    firmware_version::{FirmwareMeta, FirmwareVersion},
    Sha256Digest,
};

/// A device announcing itself to the coordinator. Apps before 0.5.0 decode it as `{ digest }`
/// and ignore any bytes after it, so they still see a device that sends more.
///
/// A field is absent when the message ends before it. That works only while this is the last
/// thing in the message and travels encapsulated ([`crate::WireDeviceSendBody::EncapsV0`]),
/// where the end of the slice is the end of the message. New fields go on the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Announce(pub FirmwareVersion);

impl bincode::Encode for Announce {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        bincode::Encode::encode(&self.0.digest, encoder)?;
        bincode::Encode::encode(&self.0.meta, encoder)
    }
}

impl<Context> bincode::Decode<Context> for Announce {
    fn decode<D: bincode::de::Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        let digest: Sha256Digest = bincode::Decode::decode(decoder)?;
        decoder.claim_bytes_read(1)?;
        let mut tag = [0u8; 1];
        let meta = match bincode::de::read::Reader::read(decoder.reader(), &mut tag) {
            Err(bincode::error::DecodeError::UnexpectedEnd { .. }) => None,
            Err(e) => return Err(e),
            Ok(()) => match tag[0] {
                0 => None,
                1 => Some(bincode::Decode::decode(decoder)?),
                found => {
                    return Err(bincode::error::DecodeError::UnexpectedVariant {
                        found: found as u32,
                        allowed: &bincode::error::AllowedEnumVariants::Range { min: 0, max: 1 },
                        type_name: core::any::type_name::<Option<FirmwareMeta>>(),
                    })
                }
            },
        };
        Ok(Announce(FirmwareVersion { digest, meta }))
    }
}

bincode::impl_borrow_decode!(Announce);

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        firmware_version::{Environment, FirmwareMeta, VersionNumber},
        DeviceSendBody, EncapsBody, WireDeviceSendBody,
    };
    use frostsnap_core::hex;

    const V0_4_ANNOUNCE: &str =
        "02000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const ANNOUNCE_WITH_META: &str =
        "02000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f0100050000";

    fn digest() -> Sha256Digest {
        Sha256Digest(core::array::from_fn(|i| i as u8))
    }

    fn decode_announce(hex: &str) -> Result<Announce, bincode::error::DecodeError> {
        let encaps = hex::decode(hex).unwrap();
        match WireDeviceSendBody::EncapsV0(EncapsBody(encaps)).decode()? {
            DeviceSendBody::Announce(announce) => Ok(announce),
            other => panic!("not an announce: {other:?}"),
        }
    }

    #[test]
    fn a_v0_4_announce_decodes_without_meta() {
        assert_eq!(
            decode_announce(V0_4_ANNOUNCE).unwrap(),
            Announce(FirmwareVersion {
                digest: digest(),
                meta: None,
            })
        );
    }

    #[test]
    fn an_announce_with_meta_is_exactly_its_hex() {
        let announce = Announce(FirmwareVersion {
            digest: digest(),
            meta: Some(FirmwareMeta {
                version: VersionNumber::new(0, 5, 0),
                environment: Environment::Production,
            }),
        });

        let wire = WireDeviceSendBody::from(DeviceSendBody::Announce(announce));
        let WireDeviceSendBody::EncapsV0(EncapsBody(encaps)) = wire else {
            panic!("an announce is encapsulated: {wire:?}");
        };
        assert_eq!(hex::encode(&encaps), ANNOUNCE_WITH_META);
        assert_eq!(decode_announce(ANNOUNCE_WITH_META).unwrap(), announce);
    }

    /// Apps up to v0.4 ignore the bytes after the announce they know, so this is what lets them
    /// still decode a new device's announce.
    #[test]
    fn an_announce_with_meta_starts_with_the_v0_4_announce() {
        assert!(ANNOUNCE_WITH_META.starts_with(V0_4_ANNOUNCE));
    }

    #[test]
    fn an_announce_with_an_invalid_meta_tag_is_an_error() {
        let invalid_tag = format!("{V0_4_ANNOUNCE}02");
        assert!(matches!(
            decode_announce(&invalid_tag),
            Err(bincode::error::DecodeError::UnexpectedVariant { found: 2, .. })
        ));
    }

    #[test]
    fn an_announce_cut_off_inside_the_meta_is_an_error() {
        let cut_off = &ANNOUNCE_WITH_META[..ANNOUNCE_WITH_META.len() - 2];
        assert!(decode_announce(cut_off).is_err());
    }
}
