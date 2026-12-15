use crate::api::camera::Frame;
use crate::ur_part::{self, MessageId};
use crate::ur_scan::{Received, Scan};
use anyhow::{anyhow, ensure, Result};
use flutter_rust_bridge::frb;
use tracing::{event, Level};

/// Codes we remember telling the user about, so each notice shows once.
const TOLD_CODES_KEPT: usize = 8;

/// Something to tell the user about a code in view.
enum Notice {
    TooLarge,
    Unreadable,
}

pub struct PsbtQrDecoder {
    scan: Scan,
    told: Vec<MessageId>,
}

impl PsbtQrDecoder {
    #[frb(sync)]
    pub fn new() -> Self {
        Self {
            scan: Scan::default(),
            told: Vec::new(),
        }
    }

    pub fn decode_qr_image(&mut self, bytes: Vec<u8>) -> Result<QrDecoderStatus> {
        let decoded_qr = read_qr_code_bytes(&bytes)?;
        let decoded_ur = self.ingest_ur_strings(decoded_qr)?;
        Ok(decoded_ur)
    }

    pub fn decode_qr_frame(&mut self, frame: Frame) -> Result<QrDecoderStatus> {
        let img = image::load_from_memory(&frame.data)
            .map_err(|e| anyhow!("Failed to decode JPEG frame: {}", e))?;

        let luma_img = img.to_luma8();
        let mut prepared_img = rqrr::PreparedImage::prepare(luma_img);
        let grids = prepared_img.detect_grids();

        let decoded_qr: Vec<String> = grids
            .into_iter()
            .filter_map(|grid| match grid.decode() {
                Ok((_meta, content)) => Some(content),
                Err(_) => None,
            })
            .collect();

        let decoded_ur = self.ingest_ur_strings(decoded_qr)?;
        Ok(decoded_ur)
    }

    pub fn ingest_ur_strings(&mut self, qr_strings: Vec<String>) -> Result<QrDecoderStatus> {
        let mut parts = Vec::new();
        let mut failure = None;
        for part in qr_strings {
            if !part
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ur:"))
            {
                continue; // TODO: return invalid QR error
            }

            let decoding_part = part.to_lowercase();

            match ur::decode(&decoding_part) {
                Err(e) => event!(Level::WARN, "Failed to decode UR: {}\n{}", e, decoding_part),
                // a static QR code holds the whole PSBT
                Ok((ur::ur::Kind::SinglePart, decoded)) => match find_psbt(&decoded) {
                    Ok(psbt) => return Ok(QrDecoderStatus::Decoded(psbt)),
                    Err(e) => failure = Some(e),
                },
                Ok((ur::ur::Kind::MultiPart, cbor)) => parts.push((cbor, decoding_part)),
            }
        }

        // parts of the code being scanned go first, so another code in the same
        // frame can't switch the scan away before they count
        parts.sort_by_key(|(cbor, _)| !self.scan.is_current(cbor));
        let mut notice = None;
        for (cbor, decoding_part) in parts {
            // the scan may already have been completed by an earlier frame
            if self.scan.complete() {
                break;
            }
            match self.scan.receive(&cbor) {
                Received::New => event!(Level::INFO, "Read part of UR: {}", decoding_part),
                Received::TooLarge(message) => self.tell(&mut notice, Notice::TooLarge, message),
                Received::Blocked(message) => self.tell(&mut notice, Notice::Unreadable, message),
                Received::Whole(message) => match find_psbt(&message) {
                    Ok(psbt) => return Ok(QrDecoderStatus::Decoded(psbt)),
                    Err(e) => failure = Some(e),
                },
                Received::Ignored => {}
            }
        }

        if self.scan.complete() {
            let scanned = self.scanned_psbt();
            if scanned.is_err() {
                // this scan is over; let the next frames start a fresh one
                self.scan.start_over();
            }
            return scanned.map(QrDecoderStatus::Decoded);
        }
        // a code without a PSBT fails once the rest of the frame has had its turn
        if let Some(e) = failure {
            return Err(e);
        }
        Ok(self.status(notice))
    }

    /// The scan's progress, or a notice about a code the user hasn't heard about.
    fn status(&mut self, notice: Option<(Notice, MessageId)>) -> QrDecoderStatus {
        let progress = self.scan.progress();
        let Some((about, code)) = notice else {
            return QrDecoderStatus::Progress { progress };
        };
        // only now does the user see it, so only now is the code told
        if self.told.len() == TOLD_CODES_KEPT {
            self.told.remove(0);
        }
        self.told.push(code);
        match about {
            Notice::TooLarge => QrDecoderStatus::TooLarge { progress },
            Notice::Unreadable => QrDecoderStatus::Unreadable { progress },
        }
    }

    /// Picks a notice for this frame, if the user hasn't heard about the code yet.
    fn tell(&self, notice: &mut Option<(Notice, MessageId)>, about: Notice, code: MessageId) {
        if notice.is_none() && !self.told.contains(&code) {
            *notice = Some((about, code));
        }
    }

    fn scanned_psbt(&self) -> Result<Vec<u8>> {
        let message = match self.scan.message() {
            Ok(Some(message)) => message,
            Ok(None) => return Err(anyhow!("Decoded UR code has no message")),
            Err(e) => return Err(anyhow!("Decoded UR code has inconsistencies: {}", e)),
        };
        event!(Level::INFO, "Successfully decoded UR code");
        find_psbt(&message)
    }
}

fn find_psbt(message: &[u8]) -> Result<Vec<u8>> {
    let raw_psbt = trim_until_psbt_magic(message)
        .ok_or_else(|| anyhow!("Failed to find PSBT, is this a correct QR code?"))?;
    event!(Level::INFO, "Found PSBT magic bytes");
    Ok(raw_psbt)
}

/// Bytes per animated-QR fragment, Sparrow's default density.
const FRAGMENT_LEN: usize = 400;

pub struct QrEncoder(ur::Encoder<'static>);

impl QrEncoder {
    /// Splits the PSBT into 400-byte fragments, or larger ones when a scanner like
    /// ours would refuse that many. Fails for a PSBT over what such a scanner takes.
    #[frb(sync)]
    pub fn new(bytes: Vec<u8>) -> Result<Self> {
        let mut encode_bytes = cbor_bytes_header(bytes.len());
        encode_bytes.extend_from_slice(&bytes);
        ensure!(
            encode_bytes.len() <= ur_part::MAX_MESSAGE_LEN,
            "This PSBT is too large to show as a QR code. Save it to a file instead."
        );
        let fragment_len =
            FRAGMENT_LEN.max(encode_bytes.len().div_ceil(ur_part::MAX_SEQUENCE_COUNT));
        let encoder = ur::Encoder::new(&encode_bytes, fragment_len, "crypto-psbt")
            .expect("the message and fragment length are not empty");
        Ok(QrEncoder(encoder))
    }
    pub fn next_part(&mut self) -> String {
        self.0.next_part().unwrap().to_uppercase()
    }
}

// CBOR byte string header (major type 2) with the shortest length encoding
fn cbor_bytes_header(len: usize) -> Vec<u8> {
    match len {
        0..=23 => vec![0x40 | len as u8],
        24..=0xff => vec![0x58, len as u8],
        0x100..=0xffff => vec![0x59, (len >> 8) as u8, len as u8],
        _ => {
            let [a, b, c, d] = (len as u32).to_be_bytes();
            vec![0x5a, a, b, c, d]
        }
    }
}

pub fn read_qr_code_bytes(bytes: &[u8]) -> Result<Vec<String>> {
    let img = match image::load_from_memory(bytes) {
        Ok(img) => img,
        Err(e) => {
            return Err(anyhow!(
                "Failed to read in image: {}, bytes: {:?}..",
                e,
                &bytes[..32.min(bytes.len())],
            ))
        }
    };

    let luma_img = img.to_luma8();
    let mut prepared_img = rqrr::PreparedImage::prepare(luma_img);
    let grids = prepared_img.detect_grids();

    let decodings = grids
        .into_iter()
        .filter_map(|grid| match grid.decode() {
            Ok((_meta, content)) => Some(content),
            Err(_) => None,
        })
        .collect();

    Ok(decodings)
}

// TODO: Remove this, it should not be necessary after decoding a UR code.
// Figure out why there are a few extra bytes at the beginning of the data coming from the UR decoding.
// It is probably from that dodgy image_converter.dart
fn trim_until_psbt_magic(bytes: &[u8]) -> Option<Vec<u8>> {
    let psbt_magic_bytes = [0x70, 0x73, 0x62, 0x74];
    for i in 0..bytes.len() {
        if i + psbt_magic_bytes.len() <= bytes.len()
            && bytes[i..i + psbt_magic_bytes.len()] == psbt_magic_bytes
        {
            return Some(bytes.split_at(i).1.to_vec());
        }
    }
    None
}

#[derive(Clone, Debug)]
pub enum QrDecoderStatus {
    Progress {
        progress: f32,
    },
    Decoded(Vec<u8>),
    Failed(String),
    /// A code in view holds a message over the scanner's limits. Each code is
    /// reported once, and the progress is of any other code being scanned.
    TooLarge {
        progress: f32,
    },
    /// A code in view ran out of parts before, so this scanner skips it. Each
    /// code is reported once, and the progress is of any other code being scanned.
    Unreadable {
        progress: f32,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ur_scan::OTHER_CODE_PARTS_TO_SWITCH;

    #[test]
    fn multibyte_utf8_is_unsupported_without_panicking() {
        let mut decoder = PsbtQrDecoder::new();
        for part in ["💩", "aaé", "a€", "éé"] {
            assert!(matches!(
                decoder.ingest_ur_strings(vec![part.to_owned()]).unwrap(),
                QrDecoderStatus::Progress { progress } if progress == 0.0
            ));
        }
    }

    #[test]
    fn ur_prefix_is_ascii_case_insensitive() {
        let payload = b"psbt\xff".to_vec();
        let encoded = ur::ur::encode(&payload, &ur::ur::Type::Custom("crypto-psbt"));
        for prefix in ["ur:", "UR:", "Ur:", "uR:"] {
            let mut decoder = PsbtQrDecoder::new();
            let part = format!("{prefix}{}", encoded.strip_prefix("ur:").unwrap());
            let QrDecoderStatus::Decoded(decoded) = decoder.ingest_ur_strings(vec![part]).unwrap()
            else {
                panic!("expected decoded payload for prefix {prefix}");
            };
            assert_eq!(decoded, payload, "prefix {prefix}");
        }
    }

    #[test]
    fn cbor_header_boundaries() {
        for (len, header) in [
            (0, vec![0x40]),
            (23, vec![0x57]),
            (24, vec![0x58, 24]),
            (100, vec![0x58, 100]),
            (255, vec![0x58, 0xff]),
            (256, vec![0x59, 0x01, 0x00]),
            (65535, vec![0x59, 0xff, 0xff]),
            (65536, vec![0x5a, 0x00, 0x01, 0x00, 0x00]),
        ] {
            assert_eq!(cbor_bytes_header(len), header, "len {len}");
        }
    }

    /// Far more frames than any scan below needs, so a stuck scan fails instead of hanging.
    const FRAME_LIMIT: usize = 20_000;

    /// A multi-part UR fragment with a hand-written fountain header, so it can declare
    /// values no honest encoder would. ur-rs only checks that the `1-2` in the path
    /// parses; the decoder uses the CBOR header.
    fn forged_part(sequence: u32, sequence_count: u32, message_len: u32, data: &[u8]) -> String {
        forged_code_part(0xdead_beef, sequence, sequence_count, message_len, data)
    }

    /// The same, for the code that `checksum` names.
    fn forged_code_part(
        checksum: u32,
        sequence: u32,
        sequence_count: u32,
        message_len: u32,
        data: &[u8],
    ) -> String {
        let mut cbor = vec![0x85]; // array of five items
        for field in [sequence, sequence_count, message_len, checksum] {
            cbor.push(0x1a); // unsigned integer with a four-byte argument
            cbor.extend_from_slice(&field.to_be_bytes());
        }
        cbor.extend(cbor_bytes_header(data.len()));
        cbor.extend_from_slice(data);
        let body = ur::bytewords::encode(&cbor, ur::bytewords::Style::Minimal);
        format!("ur:crypto-psbt/1-2/{body}")
    }

    /// A PSBT spending `inputs` taproot outputs, about 90 bytes per input.
    fn psbt_spending(inputs: u32) -> Vec<u8> {
        use bitcoin::{hashes::Hash, transaction::Version, *};
        let taproot_output = TxOut {
            value: Amount::from_sat(10_000),
            script_pubkey: ScriptBuf::from_bytes([&[0x51, 0x20][..], &[7; 32]].concat()),
        };
        let input = (0..inputs)
            .map(|vout| TxIn {
                previous_output: OutPoint::new(Txid::all_zeros(), vout),
                ..Default::default()
            })
            .collect();
        let tx = Transaction {
            version: Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input,
            output: vec![taproot_output.clone()],
        };
        let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
        for input in &mut psbt.inputs {
            input.witness_utxo = Some(taproot_output.clone());
        }
        psbt.serialize()
    }

    fn qr_encoder_parts(psbt: &[u8]) -> impl Iterator<Item = String> {
        let mut encoder = QrEncoder::new(psbt.to_vec()).unwrap();
        std::iter::repeat_with(move || encoder.next_part()).take(FRAME_LIMIT)
    }

    /// Parts as another wallet shows them, e.g. Sparrow at 80, 400 or 1000 bytes.
    fn wallet_parts(
        psbt: &[u8],
        max_fragment_len: usize,
        ur_type: &'static str,
    ) -> impl Iterator<Item = String> {
        let mut message = cbor_bytes_header(psbt.len());
        message.extend_from_slice(psbt);
        let mut encoder = ur::Encoder::new(&message, max_fragment_len, ur_type).unwrap();
        std::iter::repeat_with(move || encoder.next_part().unwrap().to_uppercase())
            .take(FRAME_LIMIT)
    }

    /// Feeds parts one frame at a time, as the camera does, until the scan finishes.
    fn scan(decoder: &mut PsbtQrDecoder, parts: impl Iterator<Item = String>) -> Result<Vec<u8>> {
        for part in parts {
            if let QrDecoderStatus::Decoded(psbt) = decoder.ingest_ur_strings(vec![part])? {
                return Ok(psbt);
            }
        }
        Err(anyhow!("ran out of parts before the scan finished"))
    }

    /// Parts the scan has taken as new.
    fn new_parts(decoder: &PsbtQrDecoder) -> u32 {
        decoder.scan.new_parts()
    }

    /// Fragments of the message being scanned, 0 before the first part.
    fn fragment_count(decoder: &PsbtQrDecoder) -> u32 {
        decoder.scan.fragment_count()
    }

    fn ingest(decoder: &mut PsbtQrDecoder, parts: impl IntoIterator<Item = String>) {
        decoder
            .ingest_ur_strings(parts.into_iter().collect())
            .unwrap();
    }

    /// What the scanner says after a frame holding `parts`.
    fn status_of(
        decoder: &mut PsbtQrDecoder,
        parts: impl IntoIterator<Item = String>,
    ) -> &'static str {
        match decoder.ingest_ur_strings(parts.into_iter().collect()) {
            Ok(QrDecoderStatus::Progress { .. }) => "progress",
            Ok(QrDecoderStatus::Decoded(_)) => "decoded",
            Ok(QrDecoderStatus::Failed(_)) => "failed",
            Ok(QrDecoderStatus::TooLarge { .. }) => "too large",
            Ok(QrDecoderStatus::Unreadable { .. }) => "unreadable",
            Err(_) => "error",
        }
    }

    /// Feeds a part that must not reach ur-rs, and says what the scanner made of it.
    fn rejected(decoder: &mut PsbtQrDecoder, part: String, case: &str) -> &'static str {
        let status = decoder.ingest_ur_strings(vec![part]).unwrap();
        assert_eq!(fragment_count(decoder), 0, "{case}: reached the decoder");
        match status {
            QrDecoderStatus::Progress { progress: 0.0 } => "ignored",
            QrDecoderStatus::TooLarge { progress: 0.0, .. } => "too large",
            status => panic!("{case}: {status:?}"),
        }
    }

    #[test]
    fn forged_fragment_count_is_rejected_before_decoding() {
        // A mixed fragment (sequence past the count) makes ur-rs build and shuffle a
        // table with one entry per declared fragment, in quadratic time: about a second
        // for this count, minutes for a million, and over 100 GB of tables for u32::MAX.
        let sequence_count = 100_000;
        let part = forged_part(sequence_count + 1, sequence_count, 1_000_000, &[0; 10]);
        let status = rejected(&mut PsbtQrDecoder::new(), part, "forged fragment count");
        assert_eq!(status, "too large");
    }

    #[test]
    fn malformed_headers_are_rejected_without_blocking_the_scan() {
        let psbt = psbt_spending(10);
        for (case, part, status) in [
            ("sequence zero", forged_part(0, 1, 10, &[0; 10]), "ignored"),
            (
                "message too large",
                forged_part(1, 1024, 2_048_000, &[0; 2000]),
                "too large",
            ),
            (
                "message overflows its fragments",
                forged_part(1, 1, 100, &[0; 10]),
                "ignored",
            ),
            (
                "fragments past the message end",
                forged_part(1, 10, 10, &[0; 10]),
                "ignored",
            ),
        ] {
            let mut decoder = PsbtQrDecoder::new();
            assert_eq!(rejected(&mut decoder, part, case), status, "{case}");
            let decoded = scan(&mut decoder, qr_encoder_parts(&psbt)).unwrap();
            assert_eq!(decoded, psbt, "{case}");
        }
    }

    #[test]
    fn part_from_another_qr_is_rejected_mid_scan() {
        let (first, second) = (psbt_spending(20), psbt_spending(60));
        let mut first_parts = qr_encoder_parts(&first);
        let mut second_parts = qr_encoder_parts(&second);
        let other_qr_parts = OTHER_CODE_PARTS_TO_SWITCH as usize - 1;
        let mut decoder = PsbtQrDecoder::new();
        // a run of the other code's parts, one frame each
        ingest(&mut decoder, first_parts.next());
        for part in second_parts.by_ref().take(other_qr_parts) {
            decoder.ingest_ur_strings(vec![part]).unwrap();
        }
        // a new part of the first code ends the run, then another run comes in one frame
        let mut frame = vec![first_parts.next().unwrap()];
        frame.extend(second_parts.take(other_qr_parts));
        decoder.ingest_ur_strings(frame).unwrap();
        assert_eq!(new_parts(&decoder), 2);
        assert_eq!(scan(&mut decoder, first_parts).unwrap(), first);
    }

    #[test]
    fn scan_moves_on_from_a_qr_code_that_left_view() {
        let psbt = psbt_spending(10);
        let mut decoder = PsbtQrDecoder::new();
        let other_qr = forged_part(1, 2, 20, &[0; 10]);
        decoder.ingest_ur_strings(vec![other_qr]).unwrap();
        assert_eq!(scan(&mut decoder, qr_encoder_parts(&psbt)).unwrap(), psbt);
    }

    #[test]
    fn failed_scan_resets_for_the_next_scan() {
        let mut decoder = PsbtQrDecoder::new();
        let not_a_psbt = wallet_parts(&[0xab; 1_000], 400, "crypto-psbt");
        assert!(scan(&mut decoder, not_a_psbt).is_err());
        let psbt = psbt_spending(10);
        assert_eq!(scan(&mut decoder, qr_encoder_parts(&psbt)).unwrap(), psbt);
    }

    /// Scans with a fresh decoder, losing every third frame so the fountain's mixed
    /// parts are needed.
    fn lossy_scan(parts: impl Iterator<Item = String>) -> Vec<u8> {
        let kept = parts.enumerate().filter(|(i, _)| i % 3 != 2);
        scan(&mut PsbtQrDecoder::new(), kept.map(|(_, part)| part)).unwrap()
    }

    #[test]
    fn large_psbt_round_trips_with_lost_frames() {
        let psbt = psbt_spending(900); // ~79 kB: 991 fragments at 80 bytes
        assert_eq!(lossy_scan(qr_encoder_parts(&psbt)), psbt);
        assert_eq!(lossy_scan(wallet_parts(&psbt, 80, "psbt")), psbt);
        assert_eq!(lossy_scan(wallet_parts(&psbt, 1000, "crypto-psbt")), psbt);
    }

    #[test]
    fn repeated_part_is_not_progress() {
        let (first, second) = (psbt_spending(10), psbt_spending(60));
        let first_part = qr_encoder_parts(&first).next().unwrap();
        let mut decoder = PsbtQrDecoder::new();
        ingest(&mut decoder, vec![first_part.clone(); 3]);
        assert_eq!(new_parts(&decoder), 1);
        // a still frame of the first code doesn't hold off the second
        let mut second_parts = qr_encoder_parts(&second);
        for _ in 0..OTHER_CODE_PARTS_TO_SWITCH {
            ingest(
                &mut decoder,
                [second_parts.next().unwrap(), first_part.clone()],
            );
        }
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 14));
        assert_eq!(scan(&mut decoder, second_parts).unwrap(), second);
    }

    #[test]
    fn tenth_part_of_one_other_code_switches_to_it() {
        let (first, second) = (psbt_spending(10), psbt_spending(60));
        let mut first_parts = qr_encoder_parts(&first);
        let mut second_parts = qr_encoder_parts(&second);
        let mut decoder = PsbtQrDecoder::new();
        ingest(&mut decoder, first_parts.next());
        let nine = OTHER_CODE_PARTS_TO_SWITCH as usize - 1;
        ingest(&mut decoder, second_parts.by_ref().take(nine));
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 3));
        ingest(&mut decoder, second_parts.next());
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 14));
    }

    #[test]
    fn parts_of_several_other_codes_do_not_add_up() {
        let codes = [psbt_spending(10), psbt_spending(30), psbt_spending(31)];
        let [mut first, mut second, mut third] =
            codes.each_ref().map(|psbt| qr_encoder_parts(psbt));
        let mut decoder = PsbtQrDecoder::new();
        ingest(&mut decoder, first.next());
        for _ in 0..OTHER_CODE_PARTS_TO_SWITCH {
            ingest(
                &mut decoder,
                [second.next().unwrap(), third.next().unwrap()],
            );
        }
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 3));
        assert_eq!(scan(&mut decoder, first).unwrap(), codes[0]);
    }

    /// Mixed parts of an 8-fragment message and no simple ones, so none decodes.
    fn never_resolving_parts(checksum: u32) -> impl Iterator<Item = String> {
        (9..)
            .map(move |sequence| forged_code_part(checksum, sequence, 8, 8, &[0]))
            .filter(|part| {
                let (_, cbor) = ur::decode(part).unwrap();
                !minicbor::decode::<ur::fountain::Part>(&cbor)
                    .unwrap()
                    .is_simple()
            })
            .take(FRAME_LIMIT)
    }

    /// Feeds parts until the scan starts over, and returns the most it held.
    fn feed_until_scan_starts_over(
        decoder: &mut PsbtQrDecoder,
        parts: &mut impl Iterator<Item = String>,
    ) -> u32 {
        let mut most_held = 0;
        for part in parts {
            ingest(decoder, [part]);
            if new_parts(decoder) < most_held {
                return most_held;
            }
            most_held = new_parts(decoder);
        }
        panic!("the scan never started over");
    }

    #[test]
    fn parts_that_never_resolve_do_not_pile_up() {
        let mut decoder = PsbtQrDecoder::new();
        let most_held = feed_until_scan_starts_over(&mut decoder, &mut never_resolving_parts(0));
        assert_eq!(most_held, 4 * 8 + 32 - 1);
        // nothing of the old scan is left, so another code starts a new one at once
        let psbt = psbt_spending(10);
        ingest(&mut decoder, qr_encoder_parts(&psbt).take(1));
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 3));
    }

    /// A PSBT of `len` bytes. The scanner only looks for the magic.
    fn psbt_of_len(len: usize) -> Vec<u8> {
        let mut psbt = b"psbt\xff".to_vec();
        psbt.resize(len, 7);
        psbt
    }

    #[test]
    fn qr_encoder_output_always_fits_the_scanner() {
        // with 5 bytes of CBOR these fill 1,024 fragments of 400 bytes, need
        // 401-byte fragments, and reach the message limit
        for len in [409_595, 409_596, ur_part::MAX_MESSAGE_LEN - 5] {
            let psbt = psbt_of_len(len);
            let checked = qr_encoder_parts(&psbt).inspect(|part| {
                let (_, cbor) = ur::decode(&part.to_lowercase()).unwrap();
                ur_part::PartHeader::read(&cbor).unwrap();
            });
            assert_eq!(lossy_scan(checked), psbt, "{len} bytes");
        }
        // the worst case for the part budget: the camera joins after the simple parts
        let psbt = psbt_of_len(409_595);
        assert_eq!(lossy_scan(qr_encoder_parts(&psbt).skip(2 * 1024)), psbt);
        let too_large = psbt_of_len(ur_part::MAX_MESSAGE_LEN - 4);
        assert!(QrEncoder::new(too_large).is_err());
    }

    #[test]
    fn oversize_code_says_so() {
        // Sparrow's low density: 80-byte fragments, so ~88 kB needs 1,101 of them
        let part = wallet_parts(&psbt_spending(1_000), 80, "psbt")
            .next()
            .unwrap();
        let status = PsbtQrDecoder::new().ingest_ur_strings(vec![part]).unwrap();
        assert!(
            matches!(status, QrDecoderStatus::TooLarge { .. }),
            "{status:?}"
        );
    }

    #[test]
    fn oversize_code_in_view_keeps_progress_moving() {
        let oversize = forged_part(1, 1025, 1025, &[0]);
        let mut decoder = PsbtQrDecoder::new();
        let mut last = 0.0;
        for (frame, part) in qr_encoder_parts(&psbt_spending(30)).take(3).enumerate() {
            let progress = match decoder.ingest_ur_strings(vec![part, oversize.clone()]) {
                Ok(QrDecoderStatus::TooLarge { progress }) if frame == 0 => progress,
                Ok(QrDecoderStatus::Progress { progress }) if frame > 0 => progress,
                status => panic!("frame {frame}: {status:?}"),
            };
            assert!(progress > last, "{progress} after {last}");
            last = progress;
        }
    }

    #[test]
    fn still_frame_of_another_code_never_switches() {
        let (first, second) = (psbt_spending(10), psbt_spending(60));
        let mut second_parts = qr_encoder_parts(&second);
        let still = second_parts.next().unwrap();
        let mut decoder = PsbtQrDecoder::new();
        ingest(&mut decoder, qr_encoder_parts(&first).take(1));
        // the camera reads the same frame many times between a wallet's frames
        for _ in 0..50 {
            ingest(&mut decoder, [still.clone()]);
        }
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 3));
        // ten different parts of an animated code do switch
        let nine_more = OTHER_CODE_PARTS_TO_SWITCH as usize - 1;
        ingest(&mut decoder, second_parts.take(nine_more));
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 14));
    }

    #[test]
    fn code_that_ran_out_of_parts_is_not_scanned_again() {
        let mut stuck = never_resolving_parts(0);
        let mut decoder = PsbtQrDecoder::new();
        feed_until_scan_starts_over(&mut decoder, &mut stuck);
        // the user hears once that the code can't be read
        assert_eq!(status_of(&mut decoder, stuck.next()), "unreadable");
        assert_eq!(status_of(&mut decoder, stuck.by_ref().take(20)), "progress");
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (0, 0));
        // a scan that fails later doesn't lift the block
        let not_a_psbt = wallet_parts(&[0xab; 1_000], 400, "crypto-psbt");
        assert!(scan(&mut decoder, not_a_psbt).is_err());
        ingest(&mut decoder, stuck.by_ref().take(20));
        assert_eq!(fragment_count(&decoder), 0);
        let psbt = psbt_spending(10);
        assert_eq!(scan(&mut decoder, qr_encoder_parts(&psbt)).unwrap(), psbt);
    }

    #[test]
    fn each_code_is_reported_once() {
        let oversize = |checksum| forged_code_part(checksum, 1, 1025, 1025, &[0]);
        let mut decoder = PsbtQrDecoder::new();
        assert_eq!(status_of(&mut decoder, [oversize(1)]), "too large");
        assert_eq!(status_of(&mut decoder, [oversize(1)]), "progress");
        // a code already reported doesn't hide a new one in the same frame
        assert_eq!(
            status_of(&mut decoder, [oversize(1), oversize(2)]),
            "too large"
        );
        assert_eq!(
            status_of(&mut decoder, [oversize(2), oversize(1)]),
            "progress"
        );
        // the same PSBT at a higher density that's still too large is a new code
        let psbt = psbt_spending(1_000);
        for fragment_len in [60, 80] {
            let part = wallet_parts(&psbt, fragment_len, "psbt").next().unwrap();
            assert_eq!(status_of(&mut decoder, [part]), "too large");
        }
    }

    #[test]
    fn the_last_eight_codes_are_remembered() {
        let oversize = |checksum| forged_code_part(checksum, 1, 1025, 1025, &[0]);
        let mut decoder = PsbtQrDecoder::new();
        for checksum in 1..=8 {
            assert_eq!(status_of(&mut decoder, [oversize(checksum)]), "too large");
        }
        assert_eq!(status_of(&mut decoder, [oversize(1)]), "progress");
        assert_eq!(status_of(&mut decoder, [oversize(9)]), "too large");
        assert_eq!(status_of(&mut decoder, [oversize(2)]), "progress");
        assert_eq!(status_of(&mut decoder, [oversize(1)]), "too large");
    }

    #[test]
    fn one_fragment_code_decodes_without_touching_the_scan() {
        let (first, second) = (psbt_spending(10), psbt_spending(1));
        let mut first_parts = qr_encoder_parts(&first);
        let mut decoder = PsbtQrDecoder::new();
        ingest(&mut decoder, first_parts.next());
        // a code of one fragment that isn't a PSBT fails on its own
        let junk = wallet_parts(&[0xab; 50], 1000, "crypto-psbt")
            .next()
            .unwrap();
        assert!(junk.starts_with("UR:CRYPTO-PSBT/1-1/"));
        assert_eq!(status_of(&mut decoder, [junk]), "error");
        assert_eq!((new_parts(&decoder), fragment_count(&decoder)), (1, 3));
        // one that is a PSBT decodes at once
        let whole = wallet_parts(&second, 1000, "crypto-psbt").next().unwrap();
        assert_eq!(scan(&mut decoder, [whole].into_iter()).unwrap(), second);
    }

    #[test]
    fn short_looping_code_takes_over() {
        let (first, second) = (psbt_spending(30), psbt_spending(10));
        let mut decoder = PsbtQrDecoder::new();
        ingest(&mut decoder, qr_encoder_parts(&first).take(1));
        // a wallet that shows only the 3 fragments, over and over
        let fragments: Vec<String> = qr_encoder_parts(&second).take(3).collect();
        let looping = fragments.iter().cloned().cycle().take(30);
        assert_eq!(scan(&mut decoder, looping).unwrap(), second);
    }

    #[test]
    fn only_a_few_timed_out_codes_are_kept() {
        let mut decoder = PsbtQrDecoder::new();
        for checksum in 0..5 {
            feed_until_scan_starts_over(&mut decoder, &mut never_resolving_parts(checksum));
        }
        // the first code to time out has dropped off the list, so it scans again
        ingest(&mut decoder, never_resolving_parts(0).take(1));
        assert_eq!(fragment_count(&decoder), 8);
        let second = never_resolving_parts(1).take(1);
        assert_eq!(status_of(&mut decoder, second), "unreadable");
    }

    #[test]
    fn notice_waits_for_a_frame_that_shows_it() {
        let oversize = forged_part(1, 1025, 1025, &[0]);
        let not_a_psbt = ur::ur::encode(&[0xab; 10], &ur::ur::Type::Custom("crypto-psbt"));
        let mut decoder = PsbtQrDecoder::new();
        assert_eq!(
            status_of(&mut decoder, [oversize.clone(), not_a_psbt]),
            "error"
        );
        let whole = wallet_parts(&psbt_spending(1), 1000, "crypto-psbt")
            .next()
            .unwrap();
        assert_eq!(
            status_of(&mut decoder, [oversize.clone(), whole]),
            "decoded"
        );
        assert_eq!(status_of(&mut decoder, [oversize.clone()]), "too large");
        assert_eq!(status_of(&mut decoder, [oversize]), "progress");
    }

    #[test]
    fn junk_code_in_every_frame_does_not_stop_the_scan() {
        let psbt = psbt_spending(10);
        let junk = wallet_parts(&[0xab; 50], 1000, "crypto-psbt")
            .next()
            .unwrap();
        let mut decoder = PsbtQrDecoder::new();
        for part in qr_encoder_parts(&psbt).take(3) {
            if let Ok(QrDecoderStatus::Decoded(decoded)) =
                decoder.ingest_ur_strings(vec![junk.clone(), part])
            {
                assert_eq!(decoded, psbt);
                return;
            }
        }
        panic!("the scan never finished");
    }

    #[test]
    fn two_short_codes_in_one_frame_still_finish() {
        let (first, second) = (psbt_spending(5), psbt_spending(6));
        let [a, b] =
            [&first, &second].map(|psbt| qr_encoder_parts(psbt).take(2).collect::<Vec<_>>());
        assert_eq!((a.len(), b.len()), (2, 2));
        let frames = [
            vec![a[0].clone(), b[0].clone()],
            vec![b[1].clone(), a[1].clone()],
        ];
        let mut decoder = PsbtQrDecoder::new();
        for frame in frames.iter().cycle().take(10) {
            if let QrDecoderStatus::Decoded(decoded) =
                decoder.ingest_ur_strings(frame.clone()).unwrap()
            {
                assert!(decoded == first || decoded == second);
                return;
            }
        }
        panic!("neither code finished");
    }
}
