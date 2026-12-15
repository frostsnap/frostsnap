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
    /// [`Self::OpenNonceStreams`] with an id the device echoes in [`DeviceSigning::NonceResponse2`],
    /// so the coordinator can tell its answer from one to an earlier request. Placed at the end
    /// of the enum for bincode backwards compatibility.
    OpenNonceStreams2 {
        request_id: u64,
        streams: Vec<CoordNonceStreamState>,
    },
}

impl CoordinatorSigning {
    /// A request to open `streams`. With a `request_id`, the device echoes the id in its answer.
    pub fn open_nonce_streams(
        request_id: Option<u64>,
        streams: Vec<CoordNonceStreamState>,
    ) -> Self {
        match request_id {
            Some(request_id) => Self::OpenNonceStreams2 {
                request_id,
                streams,
            },
            None => Self::OpenNonceStreams(OpenNonceStreams { streams }),
        }
    }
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
    /// The answer to [`CoordinatorSigning::OpenNonceStreams2`], with its `request_id`. Placed at
    /// the end of the enum for bincode backwards compatibility.
    NonceResponse2 {
        request_id: u64,
        segments: Vec<NonceStreamSegment>,
    },
}

impl DeviceSigning {
    /// The answer to a nonce request, which echoes the request's id if it had one.
    pub fn nonce_response(request_id: Option<u64>, segments: Vec<NonceStreamSegment>) -> Self {
        match request_id {
            Some(request_id) => Self::NonceResponse2 {
                request_id,
                segments,
            },
            None => Self::NonceResponse { segments },
        }
    }

    /// For a nonce answer, the request id it echoes and its segments. An untagged answer echoes
    /// no id.
    pub fn as_nonce_response(&self) -> Option<(Option<u64>, &[NonceStreamSegment])> {
        match self {
            Self::NonceResponse { segments } => Some((None, segments)),
            Self::NonceResponse2 {
                request_id,
                segments,
            } => Some((Some(*request_id), segments)),
            Self::SignatureShare { .. } => None,
        }
    }
}

impl From<DeviceSigning> for super::DeviceToCoordinatorMessage {
    fn from(value: DeviceSigning) -> Self {
        Self::Signing(value)
    }
}
