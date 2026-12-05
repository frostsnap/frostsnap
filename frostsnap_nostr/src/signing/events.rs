//! Events and wire format for the signing channel.
//!
//! - [`ChannelEvent`] is the top-level stream emitted by
//!   [`crate::signing::ChannelClient`] through its `Sink<ChannelEvent>`.
//!   It carries chat messages, connection state, group metadata, and
//!   signing-protocol events.
//! - [`SigningMessage`] is the bincode wire payload of kind-9001 inner
//!   events on the nostr channel.
//! - [`SigningEvent`] is the decoded signing-protocol event, carried inside
//!   `ChannelEvent::Signing { event, pending }`.

use crate::channel::ParticipantShares;
use crate::{EventId, PublicKey};
use frostsnap_core::{
    coordinator::{ParticipantBinonces, ParticipantSignatureShares, RemoteSignRandomness},
    SignSessionId, WireSignTask,
};
use nostr_sdk::{Event, TagKind};

// ============================================================================
// Channel events (top-level sink stream)
// ============================================================================

/// Re-exported: member state is owned by the channel runner (block
/// pattern — see `ChannelInfraEvent::Members`); this alias keeps the
/// established `frostsnap_nostr::GroupMember` path stable.
pub use crate::channel_runner::GroupMember;

/// Events emitted by ChannelClient through the Sink.
/// Dart receives these and builds the chat + signing state.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ChannelEvent {
    ChatMessage {
        message_id: EventId,
        author: PublicKey,
        content: String,
        timestamp: u64,
        reply_to: Option<EventId>,
        pending: bool,
    },
    MessageSent {
        message_id: EventId,
    },
    MessageSendFailed {
        message_id: EventId,
        reason: String,
    },
    ReceiveAddress {
        message_id: EventId,
        author: PublicKey,
        timestamp: u64,
        pending: bool,
        derivation_index: u32,
        memo: String,
    },
    ReceiveAddressSendFailed {
        message_id: EventId,
        reason: String,
    },
    /// A tx that touches this group's wallet was observed (in
    /// mempool or just confirmed). Carries identifiers + chat-side
    /// correlations only; Dart fetches the tx data via
    /// `SuperWallet::get_tx(txid)` at render time.
    TxObservation {
        txid: String,
        kind: ObservationKind,
        /// `first_seen` for `Mempool`, `confirmation_time.time` for
        /// `Confirmed`. Used by Dart for chat-timeline ordering.
        timestamp: u64,
        /// Set when this tx pays to an address that was previously
        /// announced via a `ReceiveAddress` chat message.
        /// Chronology-only — resolved once on first observation,
        /// no back-patching.
        address_reveal_event: Option<EventId>,
        /// Set when this tx is the signed result of a chat
        /// `SigningEvent::Request`. Same chronology rule.
        signing_start_event: Option<EventId>,
    },
    ConnectionState(ConnectionState),
    /// The channel's full member block (runner-owned; block pattern).
    /// Emitted unperturbed on every membership/profile change —
    /// consumers display it, they never reconstruct member state
    /// from deltas.
    GroupMetadata {
        members: Vec<GroupMember>,
    },
    Signing {
        event: SigningEvent,
        pending: bool,
    },
    Error {
        event_id: EventId,
        author: PublicKey,
        timestamp: u64,
        reason: String,
    },
    /// The channel's fold state — currently just the initial participant
    /// mapping from the creation event. Emitted when the creation event
    /// is received (either fetched from relay or just published).
    ChannelState {
        /// The inner id of the accepted creation event, which a wallet invite link pins.
        creation_event_id: EventId,
        participants: Vec<ChannelParticipant>,
    },
}

/// Dart-friendly representation of a participant's share ownership.
/// Converted from `ParticipantShares` (which uses opaque `ShareIndex`).
#[derive(Debug, Clone)]
pub struct ChannelParticipant {
    pub pubkey: PublicKey,
    pub share_indices: Vec<u32>,
}

/// Returned by [`ChannelParticipant::try_from`] when a share index exceeds `u32::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareIndexOutOfRange;

impl std::fmt::Display for ShareIndexOutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("share index does not fit in u32")
    }
}

impl std::error::Error for ShareIndexOutOfRange {}

impl TryFrom<&ParticipantShares> for ChannelParticipant {
    type Error = ShareIndexOutOfRange;

    fn try_from(p: &ParticipantShares) -> Result<Self, Self::Error> {
        let share_indices = p
            .share_indices
            .iter()
            .map(|si| u32::try_from(*si).map_err(|_| ShareIndexOutOfRange))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            pubkey: p.pubkey,
            share_indices,
        })
    }
}

impl ChannelEvent {
    pub fn from_inner_chat_message(inner_event: &Event, pending: bool) -> Self {
        Self::ChatMessage {
            message_id: inner_event.id.into(),
            author: inner_event.pubkey.into(),
            content: inner_event.content.clone(),
            timestamp: inner_event.created_at.as_secs(),
            reply_to: inner_event.tags.iter().find_map(|tag| {
                if tag.kind() == TagKind::e() {
                    tag.content()
                        .and_then(|s| nostr_sdk::EventId::from_hex(s).ok())
                        .map(EventId::from)
                } else {
                    None
                }
            }),
            pending,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Disconnected { reason: Option<String> },
}

/// Which moment-in-time a `TxObservation` event represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationKind {
    /// Wallet has seen the tx (typically in mempool) but it
    /// hasn't been confirmed in a block yet.
    Mempool,
    /// Wallet has seen a block containing the tx.
    Confirmed,
}

// ============================================================================
// Signing-protocol events
// ============================================================================

/// One entry in a [`SigningEvent::RoundConfirmed`]'s selected subset.
#[derive(Debug, Clone)]
pub struct ConfirmedSubsetEntry {
    pub event_id: EventId,
    pub author: PublicKey,
    pub timestamp: u64,
    pub binonces: Vec<ParticipantBinonces>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum SigningEvent {
    Request {
        event_id: EventId,
        author: PublicKey,
        sign_task: WireSignTask,
        message: String,
        timestamp: u64,
    },
    Offer {
        event_id: EventId,
        author: PublicKey,
        request_id: EventId,
        binonces: Vec<ParticipantBinonces>,
        timestamp: u64,
    },
    /// Emitted when the settling timer expires with at least `threshold`
    /// shares offered. The subset is locked in; included participants
    /// should sign.
    RoundConfirmed {
        request_id: EventId,
        subset: Vec<ConfirmedSubsetEntry>,
        session_id: SignSessionId,
        sign_task: WireSignTask,
        randomness: RemoteSignRandomness,
        timestamp: u64,
    },
    /// Emitted when the settling timer expires with fewer than `threshold`
    /// shares offered. The round is still collecting; this is a provisional
    /// snapshot. Offers already in `observed` will almost certainly remain
    /// in the final confirmed subset (selector is oldest-first), so the
    /// UI can surface "your offer is likely accepted" to their authors.
    /// Re-emitted on every subsequent quiet period as new offers arrive.
    RoundPending {
        request_id: EventId,
        observed: Vec<EventId>,
        threshold: usize,
        timestamp: u64,
    },
    Partial {
        event_id: EventId,
        author: PublicKey,
        request_id: EventId,
        offer_subset: Vec<EventId>,
        session_id: SignSessionId,
        signature_shares: ParticipantSignatureShares,
        timestamp: u64,
    },
    Cancel {
        event_id: EventId,
        author: PublicKey,
        request_id: EventId,
        timestamp: u64,
    },
    Rejected {
        event_id: EventId,
        author: PublicKey,
        timestamp: u64,
        reason: String,
    },
}

// ============================================================================
// Wire format
// ============================================================================

/// Bincode-friendly wrapper around `EventId`. Nostr-sdk's serde `Serialize`
/// unconditionally emits hex strings, so `#[bincode(with_serde)]` on a raw
/// `EventId` would encode 72 bytes instead of 32. This newtype uses the
/// frostsnap_core macros to encode/decode as raw bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WireEventId(pub [u8; 32]);

frostsnap_core::impl_display_debug_serialize!(
    fn to_bytes(weid: &WireEventId) -> [u8; 32] {
        weid.0
    }
);

frostsnap_core::impl_fromstr_deserialize!(
    name => "wire event id",
    fn from_bytes(bytes: [u8; 32]) -> WireEventId { WireEventId(bytes) }
);

impl From<EventId> for WireEventId {
    fn from(id: EventId) -> Self {
        WireEventId(id.0)
    }
}

impl From<WireEventId> for EventId {
    fn from(w: WireEventId) -> Self {
        EventId(w.0)
    }
}

/// Wire format for all frostsnap signing messages in the channel.
#[derive(bincode::Encode, bincode::Decode)]
pub(crate) enum SigningMessage {
    Request {
        sign_task: WireSignTask,
        message: String,
        randomness: RemoteSignRandomness,
    },
    Offer {
        binonces: Vec<ParticipantBinonces>,
    },
    Partial {
        offer_subset: Vec<WireEventId>,
        signature_shares: ParticipantSignatureShares,
    },
    Cancel,
}

/// Wire format for receive-address share messages (kind 7800).
/// Carries only the structural information needed to derive the
/// address — receivers compute the actual address themselves from
/// their wallet descriptor. Keychain is always external and
/// account is the wallet's default; neither needs to be on the
/// wire today.
#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct ReceiveAddressPayload {
    pub derivation_index: u32,
    pub memo: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_runner::BINCODE_CONFIG;
    use frostsnap_core::schnorr_fun::binonce;
    use frostsnap_core::schnorr_fun::frost::ShareIndex;
    use frostsnap_core::schnorr_fun::fun::{KeyPair, Point, Scalar};

    fn fixed_scalar(byte: u8) -> Scalar {
        let mut bytes = [0u8; 32];
        bytes[31] = byte;
        Scalar::from_bytes(bytes).unwrap().non_zero().unwrap()
    }

    fn fixed_point(byte: u8) -> Point {
        KeyPair::new(fixed_scalar(byte)).public_key()
    }

    fn share_index(n: u32) -> ShareIndex {
        ShareIndex::from(core::num::NonZeroU32::new(n).unwrap())
    }

    fn check_wire_vector<T>(failures: &mut Vec<String>, name: &str, value: &T, expected_hex: &str)
    where
        T: bincode::Encode + bincode::Decode<()>,
    {
        let encoded = bincode::encode_to_vec(value, BINCODE_CONFIG).unwrap();
        let actual_hex = hex::encode(&encoded);
        if actual_hex != expected_hex {
            failures.push(format!(
                "{name}:\n  expected: {expected_hex}\n  actual:   {actual_hex}"
            ));
            return;
        }

        let expected_bytes = hex::decode(expected_hex).unwrap();
        let (decoded, consumed): (T, usize) =
            bincode::decode_from_slice(&expected_bytes, BINCODE_CONFIG).unwrap();
        assert_eq!(consumed, expected_bytes.len());

        let reencoded = bincode::encode_to_vec(&decoded, BINCODE_CONFIG).unwrap();
        assert_eq!(reencoded, expected_bytes);
    }

    /// Wire-format vectors pin the bincode bytes of `SigningMessage`, `WireEventId`, and
    /// `ReceiveAddressPayload`.
    ///
    /// To regenerate a vector after an intentional wire format change, replace the expected hex
    /// string with an empty string, run `cargo test -p frostsnap_nostr --lib signing::events::tests`,
    /// and copy the `actual` line from the assertion failure output back into this test.
    #[test]
    fn signing_message_and_receive_address_wire_encodings_are_pinned() {
        let mut failures = Vec::new();

        check_wire_vector(
            &mut failures,
            "WireEventId",
            &WireEventId([0x41; 32]),
            "4141414141414141414141414141414141414141414141414141414141414141",
        );

        check_wire_vector(
            &mut failures,
            "SigningMessage::Request",
            &SigningMessage::Request {
                sign_task: WireSignTask::Test {
                    message: "approve payment".to_string(),
                },
                message: "please sign".to_string(),
                randomness: RemoteSignRandomness([0x5A; 32]),
            },
            "00000f617070726f7665207061796d656e740b706c65617365207369676e5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
        );

        check_wire_vector(
            &mut failures,
            "SigningMessage::Offer",
            &SigningMessage::Offer {
                binonces: vec![ParticipantBinonces {
                    share_index: share_index(1),
                    binonces: vec![binonce::Nonce([fixed_point(10), fixed_point(11)])],
                }],
            },
            "010100000000000000000000000000000000000000000000000000000000000000010103a0434d9e47f3c86235477c7b1ae6ae5d3442d49b1943c2b752a68e2a47e247c703774ae7f858a9411e5ef4246b70c65aac5649980be5c17891bbec17895da008cb",
        );

        check_wire_vector(
            &mut failures,
            "SigningMessage::Partial",
            &SigningMessage::Partial {
                offer_subset: vec![WireEventId([0x41; 32]), WireEventId([0x42; 32])],
                signature_shares: ParticipantSignatureShares {
                    share_index: share_index(1),
                    signature_shares: vec![fixed_scalar(15).public().mark_zero()],
                },
            },
            "020241414141414141414141414141414141414141414141414141414141414141414242424242424242424242424242424242424242424242424242424242424242000000000000000000000000000000000000000000000000000000000000000101000000000000000000000000000000000000000000000000000000000000000f",
        );

        check_wire_vector(
            &mut failures,
            "SigningMessage::Cancel",
            &SigningMessage::Cancel,
            "03",
        );

        check_wire_vector(
            &mut failures,
            "ReceiveAddressPayload",
            &ReceiveAddressPayload {
                derivation_index: 7,
                memo: "invoice-42".to_string(),
            },
            "070a696e766f6963652d3432",
        );

        assert!(
            failures.is_empty(),
            "signing wire vectors drifted:\n{}",
            failures.join("\n"),
        );
    }
}
