use crate::Kind;
use crate::{
    nonce_stream::{CoordNonceStreamState, NonceStreamSegment},
    AccessStructureRef, CoordShareDecryptionContrib, SignSessionId,
};
use alloc::{boxed::Box, collections::BTreeSet};
use core::num::NonZeroU32;
use frostsnap_macros::Kind as KindDerive;
use schnorr_fun::{
    binonce,
    frost::{ShareIndex, SignatureShare},
    fun::prelude::*,
};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, bincode::Encode, bincode::Decode, KindDerive)]
pub enum CoordinatorHealthCheck {
    Request(Box<HealthCheckRequest>),
}

/// Asks a device to sign the health-check transaction with one share and one nonce.
///
/// Deliberately has no field for anything that decides *what* is signed; the device builds that
/// itself (see `device::healthcheck::sighash`).
#[derive(Clone, Debug, PartialEq, bincode::Encode, bincode::Decode)]
pub struct HealthCheckRequest {
    pub access_structure_ref: AccessStructureRef,
    pub share_index: ShareIndex,
    pub agg_nonce: binonce::Nonce<Zero>,
    pub nonces: CoordNonceStreamState,
    pub rootkey: Point,
    pub coord_share_decryption_contrib: CoordShareDecryptionContrib,
}

impl HealthCheckRequest {
    /// The id under which the device caches its reply. Tagged so it can never equal an ordinary
    /// signing session's id, and covering the whole request so a replay only hits the cache when
    /// the transcript — including the nonce assignment — is identical.
    pub fn session_id(&self) -> SignSessionId {
        let tag = Sha256::digest(b"frostsnap/health-check/v0");
        let bytes = bincode::encode_to_vec(self, bincode::config::standard()).unwrap();
        let mut hash = Sha256::new();
        hash.update(tag);
        hash.update(tag);
        hash.update(bytes);
        SignSessionId(hash.finalize().into())
    }
}

/// The parties a health check signs as: the checked share and the first `threshold - 1` other
/// indices counting from 1. Both sides derive it, so the request carries no party set to validate.
/// The other parties only feed the Lagrange coefficients and the aggregate nonce.
pub fn health_check_parties(share_index: ShareIndex, threshold: u16) -> BTreeSet<ShareIndex> {
    (1..=u32::MAX)
        .map(|n| ShareIndex::from(NonZeroU32::new(n).expect("starts at 1")))
        .filter(|index| *index != share_index)
        .take(usize::from(threshold.saturating_sub(1)))
        .chain([share_index])
        .collect()
}

#[derive(Clone, Debug, bincode::Encode, bincode::Decode, KindDerive)]
pub enum DeviceHealthCheck {
    Share {
        session_id: SignSessionId,
        signature_share: SignatureShare,
        replenish_nonces: Option<NonceStreamSegment>,
    },
}
