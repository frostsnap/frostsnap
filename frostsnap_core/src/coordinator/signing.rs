use crate::{
    nonce_stream::{NonceStreamId, NonceStreamSegment},
    DeviceId, KeyId, Kind, SignSessionId,
};
use alloc::{collections::BTreeSet, vec::Vec};
use core::fmt;
use frostsnap_macros::Kind as KindDerive;
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use schnorr_fun::frost::{self, SignatureShare};
use sha2::{Digest, Sha256};

use super::FrostCoordinator;

pub use super::remote_signing::{combine_signatures, CombineSignatureError, RemoteSignSessionId};

/// Binonces for a participant (local or remote).
#[derive(Debug, Clone, bincode::Encode, bincode::Decode)]
pub struct ParticipantBinonces {
    pub share_index: frost::ShareIndex,
    pub binonces: Vec<schnorr_fun::binonce::Nonce>,
}

/// Signature shares from a participant (local or remote).
#[derive(Debug, Clone, PartialEq, bincode::Encode, bincode::Decode)]
pub struct ParticipantSignatureShares {
    pub share_index: frost::ShareIndex,
    pub signature_shares: Vec<SignatureShare>,
}

/// Fresh randomness the requester of a remote signing session shares with the other coordinators
/// (never with devices). It blinds the final nonce as a local coordinator's rng does, so device
/// firmware can't leak its key through its nonces to someone who only sees the signature (Dark
/// Skippy). Unlike a local coordinator's rng it doesn't hide anything from the coordinators: every
/// channel member knows it and sees the devices' unblinded signature shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bincode::Encode, bincode::Decode)]
pub struct RemoteSignRandomness(pub [u8; 32]);

impl RemoteSignRandomness {
    pub fn random(rng: &mut impl rand_core::RngCore) -> Self {
        let mut bytes = [0u8; 32];
        rng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Every coordinator must derive the same blinding for signature `index`, whatever order it
    /// holds the binonces in. Hashing them in gives each subset of signers its own blinding.
    pub(crate) fn rng_for(
        &self,
        all_binonces: &[ParticipantBinonces],
        index: usize,
    ) -> ChaCha20Rng {
        let mut sorted: Vec<&ParticipantBinonces> = all_binonces.iter().collect();
        sorted.sort_by_key(|b| b.share_index);
        let binonces = bincode::encode_to_vec(&sorted, bincode::config::standard())
            .expect("encoding binonces cannot fail");
        let seed = Sha256::new()
            .chain_update(b"frostsnap/remote-sign-randomness")
            .chain_update(self.0)
            .chain_update((index as u32).to_be_bytes())
            .chain_update(binonces)
            .finalize();
        ChaCha20Rng::from_seed(seed.into())
    }
}

/// Validation errors returned by [`crate::message::GroupSignReq::from_binonces`] and
/// remote signing session builders when peer-supplied binonces are malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromBinoncesError {
    EmptyParticipants,
    EmptyBinonces,
    MismatchedBinonceCount { expected: usize, got: usize },
    DuplicateShareIndex(frost::ShareIndex),
}

impl fmt::Display for FromBinoncesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FromBinoncesError::EmptyParticipants => write!(f, "no participant binonces provided"),
            FromBinoncesError::EmptyBinonces => write!(f, "participant provided zero binonces"),
            FromBinoncesError::MismatchedBinonceCount { expected, got } => write!(
                f,
                "participant provided {got} binonces, expected {expected}"
            ),
            FromBinoncesError::DuplicateShareIndex(index) => {
                write!(f, "duplicate share index {index} in binonces")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for FromBinoncesError {}

impl crate::message::GroupSignReq {
    /// Build a `GroupSignReq` from collected participant binonces. The aggregate nonces carry the
    /// same blinding point the coordinators' sessions add (see `build_sign_sessions`).
    pub fn from_binonces(
        sign_task: crate::WireSignTask,
        access_structure_id: crate::AccessStructureId,
        all_binonces: &[ParticipantBinonces],
        randomness: &RemoteSignRandomness,
    ) -> Result<Self, FromBinoncesError> {
        use schnorr_fun::{binonce::Nonce as Binonce, fun::g, fun::Scalar, fun::G};

        let Some(first) = all_binonces.first() else {
            return Err(FromBinoncesError::EmptyParticipants);
        };
        let n_signatures = first.binonces.len();
        if n_signatures == 0 {
            return Err(FromBinoncesError::EmptyBinonces);
        }

        let mut parties = BTreeSet::new();
        for participant in all_binonces {
            if participant.binonces.len() != n_signatures {
                return Err(FromBinoncesError::MismatchedBinonceCount {
                    expected: n_signatures,
                    got: participant.binonces.len(),
                });
            }
            if !parties.insert(participant.share_index) {
                return Err(FromBinoncesError::DuplicateShareIndex(
                    participant.share_index,
                ));
            }
        }

        let agg_nonces: Vec<_> = (0..n_signatures)
            .map(|i| {
                // Must draw the scalar exactly as `randomized_coordinator_sign_session` does.
                let blinding = Scalar::random(&mut randomness.rng_for(all_binonces, i));
                Binonce::aggregate_and_add(
                    all_binonces.iter().map(|b| b.binonces[i]),
                    g!(blinding * G),
                )
            })
            .collect();

        Ok(Self {
            sign_task,
            parties,
            agg_nonces,
            access_structure_id,
        })
    }
}

#[derive(Clone, Debug, bincode::Encode, bincode::Decode, PartialEq, KindDerive)]
pub enum SigningMutation {
    NewNonces {
        device_id: DeviceId,
        nonce_segment: NonceStreamSegment,
    },
    NewSigningSession(super::ActiveSignSession),
    /// Also consumes the nonces the session assigned to the device, so logs written before
    /// `ConsumeNonces` existed replay to the right nonce positions.
    SentSignReq {
        session_id: SignSessionId,
        device_id: DeviceId,
    },
    GotSignatureSharesFromDevice {
        session_id: SignSessionId,
        device_id: DeviceId,
        signature_shares: Vec<SignatureShare>,
    },
    CloseSignSession {
        session_id: SignSessionId,
        finished: Option<Vec<super::EncodedSignature>>,
    },
    ForgetFinishedSignSession {
        session_id: SignSessionId,
    },
    ConsumeNonces {
        device_id: DeviceId,
        stream_id: NonceStreamId,
        up_to_but_not_including: u32,
    },
}

impl SigningMutation {
    pub(super) fn tied_to_key(&self, coord: &FrostCoordinator) -> Option<KeyId> {
        match self {
            // Nonce usage must outlive the key or devices would be asked to sign with used nonces.
            SigningMutation::NewNonces { .. } | SigningMutation::ConsumeNonces { .. } => None,
            SigningMutation::NewSigningSession(active_sign_session) => {
                Some(active_sign_session.key_id)
            }
            SigningMutation::SentSignReq { session_id, .. }
            | SigningMutation::GotSignatureSharesFromDevice { session_id, .. }
            | SigningMutation::CloseSignSession { session_id, .. }
            | SigningMutation::ForgetFinishedSignSession { session_id } => {
                Some(coord.get_sign_session(*session_id)?.key_id())
            }
        }
    }
}
