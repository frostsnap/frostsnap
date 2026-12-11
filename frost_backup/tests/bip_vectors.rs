//! The BIP's decode test vectors, copied from `vectors/decode_vectors.json`
//! at commit d2c55a9 of github.com/frostsnap/bip-secp256k1-backups.

use core::str::FromStr;
use frost_backup::{ShareBackup, ShareBackupError};
use serde_json::Value;

const DECODE_VECTORS: &str = include_str!("vectors/decode_vectors.json");

#[test]
fn decode_vectors() {
    let vectors: Value = serde_json::from_str(DECODE_VECTORS).unwrap();

    for case in vectors["validTestCases"].as_array().unwrap() {
        let comment = case["comment"].as_str().unwrap();
        let backup = ShareBackup::from_str(case["backup"].as_str().unwrap())
            .unwrap_or_else(|e| panic!("{comment}: {e}"));
        let index: u32 = backup.index().try_into().unwrap();
        assert_eq!(
            u64::from(index),
            case["index"].as_u64().unwrap(),
            "{comment}"
        );
        // The canonical form encodes the scalar and both checksums, so
        // matching it checks every decoded field
        assert_eq!(
            backup.to_string(),
            case["canonical"].as_str().unwrap(),
            "{comment}"
        );
    }

    for case in vectors["errorTestCases"].as_array().unwrap() {
        let comment = case["comment"].as_str().unwrap();
        let error = ShareBackup::from_str(case["backup"].as_str().unwrap()).expect_err(comment);
        let matches = match case["error"].as_str().unwrap() {
            "format" | "index_range" => error == ShareBackupError::ShareIndexParseError,
            "word_count" => matches!(
                error,
                ShareBackupError::NotEnoughWords | ShareBackupError::TooManyWords
            ),
            "unknown_word" => matches!(error, ShareBackupError::InvalidBip39Word { .. }),
            "scalar_range" => error == ShareBackupError::InvalidScalar,
            "words_checksum" => error == ShareBackupError::WordsChecksumFailed,
            other => panic!("{comment}: unknown error kind {other}"),
        };
        assert!(matches, "{comment}: got {error:?}");
    }
}
