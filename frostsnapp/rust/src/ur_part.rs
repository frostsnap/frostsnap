//! The fountain header of a multi-part (animated) UR fragment, checked before
//! ur-rs's decoder sees the fragment.
//!
//! ur-rs trusts the fragment count a part declares. For a mixed part (sequence
//! number past the count) it builds and shuffles a table with one entry per
//! declared fragment, in quadratic time, so one forged frame could stall the
//! scanner or exhaust its memory. It also underflows on sequence number 0.

use core::fmt;

/// Largest message (the CBOR-wrapped PSBT) we reassemble from an animated QR.
/// A standard transaction is at most 400 kB; 1 MiB leaves room for per-input
/// PSBT data.
pub const MAX_MESSAGE_LEN: usize = 1 << 20;

/// Most fragments one message may be split into. ur-rs keeps a full-size index
/// table for every mixed part it holds, so a scan's cost grows with the square
/// of this: a lossy scan of 1,024 fragments took 0.4 s and 13 MB on a desktop,
/// one of 4,096 took 21 s and 205 MB. 1,024 fragments hold 400 kB of our
/// 400-byte fragments, 1 MB of Sparrow's 1,000-byte ones, 80 kB of its 80-byte ones.
pub const MAX_SEQUENCE_COUNT: usize = 1024;

/// What a fragment says about the message it belongs to. Every fragment of one
/// code says the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageId {
    pub sequence_count: u32,
    pub message_len: u32,
    pub checksum: u32,
    pub fragment_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartHeader {
    pub sequence: u32,
    pub message: MessageId,
}

/// Why a fragment's header was turned down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    /// A sound header for a message over our limits.
    TooLarge(MessageId),
    /// A header no honest encoder sends.
    Malformed(&'static str),
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(_) => write!(f, "message is over the scanner's limits"),
            Self::Malformed(why) => write!(f, "{why}"),
        }
    }
}

impl PartHeader {
    /// Reads a fragment's header with the same CBOR calls as ur-rs's
    /// `fountain::Part` decoder, so we check exactly the values it will use.
    pub fn read(cbor: &[u8]) -> Result<Self, HeaderError> {
        let header = Self::parse(cbor).ok_or(HeaderError::Malformed("not a fountain part"))?;
        header.check()?;
        Ok(header)
    }

    fn parse(cbor: &[u8]) -> Option<Self> {
        let mut d = minicbor::Decoder::new(cbor);
        if d.array().ok()? != Some(5) {
            return None;
        }
        let sequence = d.u32().ok()?;
        let sequence_count = d.u32().ok()?;
        let message_len = d.u32().ok()?;
        let checksum = d.u32().ok()?;
        let fragment_len = d.bytes().ok()?.len();
        let message = MessageId {
            sequence_count,
            message_len,
            checksum,
            fragment_len,
        };
        Some(Self { sequence, message })
    }

    /// Accepts what an honest encoder sends for a message we will reassemble:
    /// sequence numbers count from 1, and only the last fragment holds padding.
    fn check(&self) -> Result<(), HeaderError> {
        let MessageId {
            sequence_count,
            message_len,
            fragment_len,
            ..
        } = self.message;
        let (sequence_count, message_len) = (sequence_count as usize, message_len as usize);
        if self.sequence == 0 {
            return Err(HeaderError::Malformed("sequence numbers start at 1"));
        }
        if message_len == 0 || fragment_len == 0 {
            return Err(HeaderError::Malformed("empty part"));
        }
        if sequence_count != message_len.div_ceil(fragment_len) {
            return Err(HeaderError::Malformed(
                "fragment count does not match the message length",
            ));
        }
        if sequence_count > MAX_SEQUENCE_COUNT || message_len > MAX_MESSAGE_LEN {
            return Err(HeaderError::TooLarge(self.message));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(
        sequence: u32,
        sequence_count: usize,
        message_len: usize,
        fragment_len: usize,
    ) -> PartHeader {
        let message = MessageId {
            sequence_count: sequence_count as u32,
            message_len: message_len as u32,
            checksum: 0,
            fragment_len,
        };
        PartHeader { sequence, message }
    }

    #[test]
    fn reads_every_part_an_encoder_sends() {
        let message = vec![7; 10_000];
        let mut encoder = ur::Encoder::new(&message, 400, "crypto-psbt").unwrap();
        let count = encoder.fragment_count();
        let mut first = None;
        for sequence in 1..=3 * count as u32 {
            let (_, cbor) = ur::decode(&encoder.next_part().unwrap()).unwrap();
            let read = PartHeader::read(&cbor).unwrap();
            let expected = header(sequence, count, message.len(), 400);
            assert_eq!(read.sequence, sequence);
            assert_eq!(
                read.message,
                MessageId {
                    checksum: read.message.checksum,
                    ..expected.message
                }
            );
            assert_eq!(*first.get_or_insert(read.message), read.message);
        }
    }

    #[test]
    fn accepts_headers_at_the_limits() {
        let fragment_len = MAX_MESSAGE_LEN / MAX_SEQUENCE_COUNT;
        for sequence in [1, u32::MAX] {
            header(sequence, MAX_SEQUENCE_COUNT, MAX_MESSAGE_LEN, fragment_len)
                .check()
                .unwrap();
        }
        header(1, 1, 1, 1).check().unwrap();
        header(1, 3, 801, 400).check().unwrap();
    }

    #[test]
    fn tells_large_messages_from_malformed_headers() {
        for (case, rejected, too_large) in [
            (
                "too many fragments",
                header(1, MAX_SEQUENCE_COUNT + 1, MAX_SEQUENCE_COUNT + 1, 1),
                true,
            ),
            (
                "message too large",
                header(1, 513, MAX_MESSAGE_LEN + 1, 2048),
                true,
            ),
            ("sequence zero", header(0, 1, 10, 10), false),
            ("no fragments", header(1, 0, 10, 10), false),
            ("empty message", header(1, 0, 0, 10), false),
            ("empty fragment", header(1, 1, 10, 0), false),
            (
                "message overflows its fragments",
                header(1, 2, 801, 400),
                false,
            ),
            (
                "fragment past the message end",
                header(1, 4, 800, 400),
                false,
            ),
            ("huge and inconsistent", header(1, 100_000, 10, 10), false),
        ] {
            let error = rejected.check().unwrap_err();
            let is_too_large = matches!(error, HeaderError::TooLarge(_));
            assert_eq!(is_too_large, too_large, "{case}");
        }
    }

    #[test]
    fn rejects_parts_that_are_not_fountain_parts() {
        for cbor in [
            &[][..],
            &[0x84, 1, 1, 1, 1],
            &[0x85, 1, 1, 1, 1, 1],
            &[0x9f, 0xff],
        ] {
            assert!(PartHeader::read(cbor).is_err(), "{cbor:x?}");
        }
    }
}
