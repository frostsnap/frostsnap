use crate::{
    nonce_stream::{CoordNonceStreamState, NonceStreamSegment},
    Kind, SignSessionId,
};
use alloc::{boxed::Box, vec::Vec};
use frostsnap_macros::Kind as KindDerive;
use schnorr_fun::frost::SignatureShare;

/// A request to open one or more nonce streams
#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct OpenNonceStreams {
    pub streams: Vec<CoordNonceStreamState>,
}

impl OpenNonceStreams {
    /// Split into individual OpenNonceStreams messages, each with one stream
    pub fn split(self) -> Vec<OpenNonceStreams> {
        self.streams
            .into_iter()
            .map(|stream| OpenNonceStreams {
                streams: vec![stream],
            })
            .collect()
    }
}

/// Coordinator to device signing messages
#[derive(Clone, Debug, bincode::Encode, bincode::Decode, KindDerive)]
pub enum CoordinatorSigning {
    RequestSign(Box<super::RequestSign>),
    OpenNonceStreams(OpenNonceStreams),
}

/// Device to coordinator signing messages  
#[derive(Clone, Debug, bincode::Encode, bincode::Decode, KindDerive)]
pub enum DeviceSigning {
    NonceResponse {
        segments: Vec<NonceStreamSegment>,
    },
    SignatureShare {
        session_id: SignSessionId,
        signature_shares: Vec<SignatureShare>,
        replenish_nonces: Option<NonceStreamSegment>,
    },
    /// One entry per reconciled stream, each carrying the index the device has actually advanced
    /// to. A coordinator whose record drifted from that index (e.g. a restore left it behind)
    /// conforms its record to it before extending. Not every opened stream appears: one already at
    /// an agreed index with a full batch needs neither new nonces nor an index correction, so it is
    /// omitted.
    NonceResponse2 {
        streams: Vec<OpenedNonceStream>,
    },
}

/// A reconciled nonce stream: the index the device has consumed up to, paired with the segment it
/// generated. The device is the authority on that index, and the segment's own start is not it (a
/// tail reply starts above it), so it travels alongside.
#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct OpenedNonceStream {
    pub device_index: u32,
    pub segment: NonceStreamSegment,
}

impl From<DeviceSigning> for super::DeviceToCoordinatorMessage {
    fn from(value: DeviceSigning) -> Self {
        Self::Signing(value)
    }
}
