use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_core::schnorr_fun::frost::{ShareIndex, SharedKey};
use frostsnap_core::{
    coordinator::KeyContext, device::KeyPurpose, AccessStructureId, AccessStructureRef, KeyId,
    MasterAppkey,
};
use nostr_sdk::{Event, EventBuilder, Keys, Kind};
use sha2::{Digest, Sha256};

fn prefix_hash(prefix: &'static str, data: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::default();
    hash.update((prefix.len() as u8).to_be_bytes());
    hash.update(prefix);
    hash.update(data);
    hash.finalize().into()
}

/// A compact 16-byte secret that travels in invite links. A wallet's signing channel derives
/// it from the access structure id, and a lobby draws it at random. From it, and for a lobby
/// also the host's pubkey, a member derives the channel id and the shared secret that find and
/// decrypt the channel's messages.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelSecret(pub [u8; 16]);

impl std::fmt::Debug for ChannelSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChannelSecret([REDACTED])")
    }
}

impl ChannelSecret {
    pub fn random(rng: &mut impl rand_core::RngCore) -> Self {
        let mut secret = [0u8; 16];
        rng.fill_bytes(&mut secret);
        ChannelSecret(secret)
    }

    pub fn from_access_structure_id(id: &AccessStructureId) -> Self {
        // Frozen: every wallet finds its signing channel through this string, so changing it
        // cuts every existing wallet off from its channel history.
        let hash = prefix_hash("NOSTR_CHANNEL_SECRET/6", &id.0);
        let mut secret = [0u8; 16];
        secret.copy_from_slice(&hash[..16]);
        ChannelSecret(secret)
    }
}

const CHANNEL_LINK_PREFIX: &str = "frostsnap://channel/";
const KEYGEN_LINK_PREFIX: &str = "frostsnap://keygen/";
const RECOVERY_LINK_PREFIX: &str = "frostsnap://recovery/";

/// An invite to a keygen or recovery lobby. The link carries the host's pubkey next to the
/// secret, and the lobby's keys bind the two, so an invitee only trusts the host the inviter
/// named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LobbyInvite {
    pub secret: ChannelSecret,
    /// The keygen host or the recovery leader.
    pub host: crate::PublicKey,
}

impl LobbyInvite {
    /// `frostsnap://keygen/<secret hex>/<host pubkey hex>`
    pub fn keygen_link(&self) -> String {
        self.link(KEYGEN_LINK_PREFIX)
    }

    /// `frostsnap://recovery/<secret hex>/<leader pubkey hex>`
    pub fn recovery_link(&self) -> String {
        self.link(RECOVERY_LINK_PREFIX)
    }

    pub fn channel_keys(&self) -> ChannelKeys {
        ChannelKeys::for_lobby(&self.secret, &self.host)
    }

    fn link(&self, prefix: &str) -> String {
        format!(
            "{prefix}{}/{}",
            hex::encode(self.secret.0),
            hex::encode(self.host.0)
        )
    }
}

/// Why an invite link didn't parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InviteLinkError {
    /// The link doesn't start with the scheme this parser reads.
    WrongPrefix,
    /// The link carries only the secret, as links from older versions do. Accepting it would let
    /// anyone strip the second segment, so it's refused.
    Legacy,
    BadHex,
    BadLength,
    /// The host pubkey isn't a valid x-only secp256k1 point.
    NotAPoint,
}

impl core::fmt::Display for InviteLinkError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongPrefix => write!(f, "the link has the wrong scheme"),
            Self::Legacy => write!(f, "the link comes from an older version of Frostsnap"),
            Self::BadHex => write!(f, "the link holds characters that aren't hex"),
            Self::BadLength => write!(f, "a part of the link has the wrong length"),
            Self::NotAPoint => write!(f, "the host key in the link isn't a valid public key"),
        }
    }
}

impl std::error::Error for InviteLinkError {}

/// Identifier for a nostr channel — the `h` tag value that relays index for
/// subscriptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NostrChannelId(pub [u8; 32]);

impl NostrChannelId {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

/// Keys derived from a ChannelSecret for channel encryption and identification.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelKeys {
    /// Channel ID used for the `h` tag - relays index this for subscriptions
    pub channel_id: NostrChannelId,
    /// Shared secret for NIP44-style encryption
    pub shared_secret: [u8; 32],
}

impl std::fmt::Debug for ChannelKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelKeys")
            .field("channel_id", &self.channel_id)
            .field("shared_secret", &"[REDACTED]")
            .finish()
    }
}

impl ChannelKeys {
    pub fn from_channel_secret(secret: &ChannelSecret) -> Self {
        let channel_id = NostrChannelId(prefix_hash("NOSTR_CHANNEL_ID", &secret.0));
        let shared_secret = prefix_hash("NOSTR_CHANNEL_SHARED_SECRET", &secret.0);
        Self {
            channel_id,
            shared_secret,
        }
    }

    pub fn from_access_structure_id(id: &AccessStructureId) -> Self {
        Self::from_channel_secret(&ChannelSecret::from_access_structure_id(id))
    }

    /// Keys for a keygen or recovery lobby. They bind the host's pubkey, so a link whose host
    /// was swapped leads to a different, empty channel.
    pub fn for_lobby(secret: &ChannelSecret, host: &crate::PublicKey) -> Self {
        let mut data = [0u8; 48];
        data[..16].copy_from_slice(&secret.0);
        data[16..].copy_from_slice(&host.0);
        Self {
            channel_id: NostrChannelId(prefix_hash("NOSTR_LOBBY_CHANNEL_ID/1", &data)),
            shared_secret: prefix_hash("NOSTR_LOBBY_SHARED_SECRET/1", &data),
        }
    }

    /// Get the channel ID as a hex string for use in tags
    pub fn channel_id_hex(&self) -> String {
        self.channel_id.to_hex()
    }
}

/// Which key shares a nostr participant holds, as determined at keygen time.
#[derive(Debug, Clone, PartialEq, bincode::Encode, bincode::Decode)]
pub struct ParticipantShares {
    pub pubkey: crate::PublicKey,
    pub share_indices: Vec<ShareIndex>,
}

impl ParticipantShares {
    /// Build from a list of participants with their devices, cross-referenced
    /// against an ordered device list (positional share indices, 1-based).
    pub fn from_device_lists(
        participants: &[(crate::PublicKey, Vec<frostsnap_core::DeviceId>)],
        devices_in_order: &[frostsnap_core::DeviceId],
    ) -> Result<Vec<Self>, ParticipantSharesError> {
        participants
            .iter()
            .map(|(pubkey, devices)| {
                let share_indices = devices
                    .iter()
                    .map(|did| {
                        let pos = devices_in_order
                            .iter()
                            .position(|d| d == did)
                            .ok_or(ParticipantSharesError::UnknownDevice { device_id: *did })?;
                        Ok(ShareIndex::from(
                            core::num::NonZeroU32::new((pos as u32) + 1).expect("pos+1 >= 1"),
                        ))
                    })
                    .collect::<Result<_, _>>()?;
                Ok(Self {
                    pubkey: *pubkey,
                    share_indices,
                })
            })
            .collect()
    }
}

#[derive(Debug)]
pub enum ParticipantSharesError {
    UnknownDevice { device_id: frostsnap_core::DeviceId },
}

impl core::fmt::Display for ParticipantSharesError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnknownDevice { device_id } => {
                write!(f, "device {device_id} not found in devices_in_order")
            }
        }
    }
}

impl std::error::Error for ParticipantSharesError {}

/// Key metadata published in the NIP28 channel creation event.
/// Contains just enough to reconstruct the key in a coordinator.
#[derive(Debug, Clone, bincode::Encode, bincode::Decode)]
pub struct ChannelInitData {
    pub key_name: String,
    pub purpose: KeyPurpose,
    pub root_shared_key: SharedKey,
    pub participants: Vec<ParticipantShares>,
}

impl ChannelInitData {
    pub fn key_id(&self) -> KeyId {
        KeyId::from_rootkey(self.root_shared_key.public_key())
    }

    pub fn master_appkey(&self) -> MasterAppkey {
        MasterAppkey::derive_from_rootkey(self.root_shared_key.public_key())
    }

    pub fn access_structure_id(&self) -> AccessStructureId {
        AccessStructureId::from_root_shared_key(&self.root_shared_key)
    }

    pub fn access_structure_ref(&self) -> AccessStructureRef {
        AccessStructureRef::from_root_shared_key(&self.root_shared_key)
    }

    pub fn key_context(&self) -> KeyContext {
        let app_shared_key =
            frostsnap_core::tweak::Xpub::from_rootkey(self.root_shared_key.clone())
                .rootkey_to_master_appkey();
        KeyContext {
            app_shared_key,
            purpose: self.purpose,
        }
    }

    /// Builds the inner creation event for this init payload, signed by a throwaway key. No
    /// author vouches for it, so members check it against the owners they saved, and an
    /// invitee accepts only the event whose id its [`WalletInvite`] link pins. The channel
    /// runner wraps and encrypts it.
    pub fn to_channel_creation_event(&self) -> Result<Event> {
        let encoded = bincode::encode_to_vec(self, crate::channel_runner::BINCODE_CONFIG)?;
        let content = BASE64.encode(&encoded);

        let ephemeral_keys = Keys::generate();
        let event = EventBuilder::new(Kind::ChannelCreation, content)
            .build(ephemeral_keys.public_key())
            .sign_with_keys(&ephemeral_keys)?;

        Ok(event)
    }
}

/// An invite to a wallet's signing channel. The link pins the inner id of the creation event
/// that the inviter's client accepted, so an invitee accepts only that event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletInvite {
    pub secret: ChannelSecret,
    pub creation_event_id: crate::EventId,
}

impl WalletInvite {
    /// `frostsnap://channel/<secret hex>/<creation event id hex>`.
    pub fn link(&self) -> String {
        format!(
            "{CHANNEL_LINK_PREFIX}{}/{}",
            hex::encode(self.secret.0),
            hex::encode(self.creation_event_id.0)
        )
    }
}

/// Parses a `frostsnap://channel/<secret hex>/<creation event id hex>` link.
pub fn parse_frostsnap_link(url: &str) -> Result<WalletInvite, InviteLinkError> {
    let (secret, creation_event_id) = parse_two_segments(url, CHANNEL_LINK_PREFIX)?;
    Ok(WalletInvite {
        secret,
        creation_event_id: crate::EventId(creation_event_id),
    })
}

/// Parses a `frostsnap://keygen/<secret hex>/<host pubkey hex>` link.
pub fn parse_keygen_link(url: &str) -> Result<LobbyInvite, InviteLinkError> {
    parse_lobby_link(url, KEYGEN_LINK_PREFIX)
}

/// Parses a `frostsnap://recovery/<secret hex>/<leader pubkey hex>` link.
pub fn parse_recovery_link(url: &str) -> Result<LobbyInvite, InviteLinkError> {
    parse_lobby_link(url, RECOVERY_LINK_PREFIX)
}

fn parse_lobby_link(url: &str, prefix: &str) -> Result<LobbyInvite, InviteLinkError> {
    let (secret, host) = parse_two_segments(url, prefix)?;
    // `PublicKey::from_slice` only copies the bytes, so `xonly` does the curve check.
    nostr_sdk::PublicKey::from_byte_array(host)
        .xonly()
        .map_err(|_| InviteLinkError::NotAPoint)?;
    Ok(LobbyInvite {
        secret,
        host: crate::PublicKey(host),
    })
}

/// Splits `<prefix><32 hex>/<64 hex>` into the secret and the 32 bytes after it. Hex is
/// case-insensitive, and nothing may follow the second segment.
fn parse_two_segments(
    url: &str,
    prefix: &str,
) -> Result<(ChannelSecret, [u8; 32]), InviteLinkError> {
    let rest = url
        .strip_prefix(prefix)
        .ok_or(InviteLinkError::WrongPrefix)?;
    let Some((secret_hex, second_hex)) = rest.split_once('/') else {
        decode_fixed::<16>(rest)?;
        return Err(InviteLinkError::Legacy);
    };
    let secret = ChannelSecret(decode_fixed::<16>(secret_hex)?);
    Ok((secret, decode_fixed::<32>(second_hex)?))
}

fn decode_fixed<const N: usize>(hex_str: &str) -> Result<[u8; N], InviteLinkError> {
    let bytes = hex::decode(hex_str).map_err(|_| InviteLinkError::BadHex)?;
    bytes.try_into().map_err(|_| InviteLinkError::BadLength)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_keys_from_access_structure_id_are_pinned() {
        let keys = ChannelKeys::from_access_structure_id(&AccessStructureId([0x42; 32]));
        assert_eq!(
            keys.channel_id.to_hex(),
            "1313de94eb60f7f5b4958b5d213217e3f385d6a7763921ec58248b47559a4af2"
        );
        assert_eq!(
            hex::encode(keys.shared_secret),
            "ecd65643e33beb64b70f3d8560dbd517ee90a861c560c3400752a6bc2f9f2fc1"
        );
    }

    #[test]
    fn channel_secret_roundtrip_via_link() {
        let as_id = AccessStructureId([0x42; 32]);
        let invite = WalletInvite {
            secret: ChannelSecret::from_access_structure_id(&as_id),
            creation_event_id: crate::EventId([0x31; 32]),
        };
        assert_eq!(parse_frostsnap_link(&invite.link()).unwrap(), invite);
    }

    #[test]
    fn wallet_link_round_trips_the_creation_event_id() {
        let invite = WalletInvite {
            secret: ChannelSecret([0x5c; 16]),
            creation_event_id: crate::EventId([0x31; 32]),
        };
        let link = invite.link();
        assert_eq!(
            link,
            format!(
                "frostsnap://channel/{}/{}",
                "5c".repeat(16),
                "31".repeat(32)
            )
        );
        assert_eq!(link.len(), 117);
        assert_eq!(parse_frostsnap_link(&link).unwrap(), invite);
        let secret_only = format!("frostsnap://channel/{}", "5c".repeat(16));
        assert_eq!(
            parse_frostsnap_link(&secret_only),
            Err(InviteLinkError::Legacy)
        );
        assert_eq!(
            parse_frostsnap_link(&invite.link().replace("channel", "keygen")),
            Err(InviteLinkError::WrongPrefix)
        );
    }

    /// The x-only key of 1·G.
    const HOST_1G: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    fn host_1g() -> crate::PublicKey {
        crate::PublicKey(hex::decode(HOST_1G).unwrap().try_into().unwrap())
    }

    #[test]
    fn lobby_channel_keys_are_pinned() {
        for (secret, channel_id, shared_secret) in [
            (
                [0x5c; 16],
                "02e0d3ec50a8d6bb31fba6d2dfd4100c9172109c71d698c4c8699feed2f638f1",
                "179fce87464370ca0714a787e5ce7d35660413b8d20fdd7a1f4b15cf505f1102",
            ),
            (
                [0x42; 16],
                "14f9dae107979d309859cb1e698c130f37c96d433db40f6a9a3dce2eac48fac9",
                "69577eaf99853243799afe24d585c3a7c8f02a751cae92eb1931e2e6ed0345e3",
            ),
        ] {
            let keys = ChannelKeys::for_lobby(&ChannelSecret(secret), &host_1g());
            assert_eq!(keys.channel_id.to_hex(), channel_id);
            assert_eq!(hex::encode(keys.shared_secret), shared_secret);
        }
    }

    #[test]
    fn lobby_links_round_trip_and_reject_legacy_off_curve_and_trailing() {
        let invite = LobbyInvite {
            secret: ChannelSecret([0x5c; 16]),
            host: host_1g(),
        };
        let keygen = invite.keygen_link();
        assert_eq!(
            keygen,
            format!("frostsnap://keygen/{}/{HOST_1G}", "5c".repeat(16))
        );
        assert_eq!(keygen.len(), 116);
        assert_eq!(parse_keygen_link(&keygen).unwrap(), invite);
        let recovery = invite.recovery_link();
        assert_eq!(recovery.len(), 118);
        assert_eq!(parse_recovery_link(&recovery).unwrap(), invite);

        let upper = format!(
            "frostsnap://keygen/{}",
            keygen["frostsnap://keygen/".len()..].to_uppercase()
        );
        assert_eq!(parse_keygen_link(&upper).unwrap(), invite);

        let secret_only = format!("frostsnap://keygen/{}", "5c".repeat(16));
        assert_eq!(
            parse_keygen_link(&secret_only),
            Err(InviteLinkError::Legacy)
        );
        let off_curve = format!("frostsnap://keygen/{}/{}", "5c".repeat(16), "11".repeat(32));
        assert_eq!(
            parse_keygen_link(&off_curve),
            Err(InviteLinkError::NotAPoint)
        );
        assert!(matches!(
            parse_keygen_link(&format!("{keygen}/x")),
            Err(InviteLinkError::BadHex | InviteLinkError::BadLength)
        ));
        assert_eq!(
            parse_keygen_link(&recovery),
            Err(InviteLinkError::WrongPrefix)
        );
        assert_eq!(
            parse_keygen_link(&format!("frostsnap://keygen/{}/{HOST_1G}", "5c".repeat(15))),
            Err(InviteLinkError::BadLength)
        );
    }

    #[test]
    fn channel_secret_and_keys_debug_redacts_secrets() {
        let secret = ChannelSecret([0xAB; 16]);
        let secret_dbg = format!("{secret:?}");
        assert_eq!(secret_dbg, "ChannelSecret([REDACTED])");
        assert!(!secret_dbg.contains("171")); // 0xAB decimal

        let keys = ChannelKeys::from_channel_secret(&secret);
        let keys_dbg = format!("{keys:?}");
        assert!(keys_dbg.contains("channel_id"));
        assert!(keys_dbg.contains("[REDACTED]"));
        assert!(!keys_dbg.contains(&format!("{:?}", keys.shared_secret)));
    }
}
