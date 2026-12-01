//! One animated-QR scan: the fragments of a single UR message, fed to ur-rs's
//! fountain decoder within limits.

use crate::ur_part::{HeaderError, MessageId, PartHeader};
use anyhow::{anyhow, Result};
use tracing::{event, Level};

/// Different parts of one other code, with no new part of ours between them,
/// after which we take it that the code being scanned has left view and scan
/// the other code instead. A code with fewer fragments needs only all of them,
/// since some wallets loop just their fragments. Repeats don't count, since
/// the camera reads a still code many times a second.
pub const OTHER_CODE_PARTS_TO_SWITCH: u32 = 10;

/// Codes that ran out of parts and that we remember not to scan again. Each one
/// held the scan for its whole budget, so a few is enough. An attacker with more
/// codes can take the scan with a fresh one anyway.
const TIMED_OUT_CODES_KEPT: usize = 4;

/// New parts a scan may take per fragment of its message, plus a few spare,
/// before it starts over. In over 260,000 simulated honest scans (random start
/// points, up to 90% of frames lost) the most any needed was 4.2 per fragment at 5
/// fragments and 2.9 at 1,024. The cap bounds what ur-rs holds for parts that
/// never resolve. ur-rs doesn't report decoded fragments, so we count parts.
const PARTS_PER_FRAGMENT: u32 = 4;
const SPARE_PARTS: u32 = 32;

/// What became of one received fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// A part of the code being scanned that the scan hadn't seen.
    New,
    /// Nothing changed: a repeat, a part of another code, or a malformed part.
    Ignored,
    /// A sound part of a message over our limits.
    TooLarge(MessageId),
    /// A part of a code that ran out of parts before, which we don't scan again.
    Blocked(MessageId),
    /// The message of a code with one fragment, which is complete on its own.
    Whole(Vec<u8>),
}

#[derive(Default)]
pub struct Scan {
    decoder: ur::fountain::Decoder,
    message: Option<MessageId>,
    new_parts: u32,
    /// Another code in view, and the sequence numbers of its parts we've seen.
    other_code: Option<(MessageId, Vec<u32>)>,
    /// Codes whose scans ran out of parts. We don't scan them again.
    timed_out: Vec<MessageId>,
}

impl Scan {
    /// Takes the CBOR body of one multi-part UR.
    pub fn receive(&mut self, cbor: &[u8]) -> Received {
        let header = match PartHeader::read(cbor) {
            Ok(header) => header,
            Err(HeaderError::TooLarge(message)) => return Received::TooLarge(message),
            Err(HeaderError::Malformed(why)) => {
                event!(Level::WARN, "Rejected UR part: {why}");
                return Received::Ignored;
            }
        };
        // the header was read with the same calls, so this decodes
        let Ok(part) = minicbor::decode::<ur::fountain::Part>(cbor) else {
            return Received::Ignored;
        };
        if header.message.sequence_count == 1 {
            // it needs no scan, so it leaves the one in progress alone
            return whole_message(part).map_or(Received::Ignored, Received::Whole);
        }
        if self.timed_out.contains(&header.message) {
            return Received::Blocked(header.message);
        }
        let message = *self.message.get_or_insert(header.message);
        if message != header.message && !self.switch_to(header) {
            return Received::Ignored;
        }
        match self.decoder.receive(part) {
            Ok(true) => self.count_new_part(header.message),
            Ok(false) => Received::Ignored,
            Err(e) => {
                event!(Level::WARN, "ur-rs rejected a UR part: {e}");
                Received::Ignored
            }
        }
    }

    /// Whether a multi-part UR body belongs to the code being scanned.
    pub fn is_current(&self, cbor: &[u8]) -> bool {
        PartHeader::read(cbor).is_ok_and(|header| self.message == Some(header.message))
    }

    /// Notes a part of another code. After enough different ones, starts a new
    /// scan on that code.
    fn switch_to(&mut self, part: PartHeader) -> bool {
        let seen = match &mut self.other_code {
            Some((message, seen)) if *message == part.message => seen,
            other_code => &mut other_code.insert((part.message, Vec::new())).1,
        };
        if !seen.contains(&part.sequence) {
            seen.push(part.sequence);
        }
        let needed = OTHER_CODE_PARTS_TO_SWITCH.min(part.message.sequence_count);
        if seen.len() < needed as usize {
            return false;
        }
        event!(Level::INFO, "Switching the scan to a different QR code");
        self.start_over();
        self.message = Some(part.message);
        true
    }

    /// Drops this scan, keeping the codes we won't scan again.
    pub fn start_over(&mut self) {
        *self = Self {
            timed_out: std::mem::take(&mut self.timed_out),
            ..Self::default()
        };
    }

    fn count_new_part(&mut self, message: MessageId) -> Received {
        self.other_code = None;
        self.new_parts += 1;
        let budget = PARTS_PER_FRAGMENT * message.sequence_count + SPARE_PARTS;
        if !self.complete() && self.new_parts >= budget {
            event!(
                Level::WARN,
                "Scan took {budget} parts without finishing, starting over"
            );
            if self.timed_out.len() == TIMED_OUT_CODES_KEPT {
                self.timed_out.remove(0);
            }
            self.timed_out.push(message);
            self.start_over();
        }
        Received::New
    }

    pub fn complete(&self) -> bool {
        self.decoder.complete()
    }

    /// The scanned message, once complete.
    pub fn message(&self) -> Result<Option<Vec<u8>>> {
        self.decoder.message().map_err(|e| anyhow!("{e}"))
    }

    /// Rough share of the scan done, kept below 1 until it's complete. It
    /// expects about 1.75 new parts per fragment.
    pub fn progress(&self) -> f32 {
        match self.message {
            Some(message) => {
                (self.new_parts as f32 / (message.sequence_count as f32 * 1.75)).min(0.99)
            }
            None => 0.0,
        }
    }

    #[cfg(test)]
    pub fn new_parts(&self) -> u32 {
        self.new_parts
    }

    #[cfg(test)]
    pub fn fragment_count(&self) -> u32 {
        self.message.map_or(0, |message| message.sequence_count)
    }
}

/// Decodes a one-fragment part on its own, with ur-rs's checks.
fn whole_message(part: ur::fountain::Part) -> Option<Vec<u8>> {
    let mut decoder = ur::fountain::Decoder::default();
    decoder.receive(part).ok()?;
    decoder.message().ok()?
}
