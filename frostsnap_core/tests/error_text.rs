//! The app shows these errors' text to the user as it is, so the text has to read as plain
//! language: what happened and what to do, in the words the app's screens use.

use frostsnap_core::coordinator::restoration::{
    RecoverShareError, RecoverShareErrorKind, RestorePhysicalBackupError, RestoreRecoverShareError,
};
use frostsnap_core::coordinator::{DeleteShareError, KeyLocationState, ShareLocation};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::{AccessStructureId, AccessStructureRef, KeyId};
use schnorr_fun::fun::s;

/// Words for the app's internals, which the restore and device screens never use.
const INTERNAL_TERMS: [&str; 5] = [
    "access structure",
    "restoration id",
    "coordinator",
    "share",
    "signing session",
];

fn assert_plain(text: &str) {
    let lower = text.to_lowercase();
    for term in INTERNAL_TERMS {
        assert!(!lower.contains(term), "{text:?} says {term:?}");
    }
    assert!(text.ends_with('.'), "{text:?} is a full sentence");
}

fn elsewhere() -> Box<ShareLocation> {
    Box::new(ShareLocation {
        device_ids: vec![],
        share_index: s!(1).public(),
        key_name: "Savings".into(),
        key_purpose: KeyPurpose::Bitcoin(bitcoin::Network::Signet),
        key_state: KeyLocationState::Complete {
            access_structure_ref: AccessStructureRef {
                key_id: KeyId([3u8; 32]),
                access_structure_id: AccessStructureId([4u8; 32]),
            },
        },
    })
}

#[test]
fn restore_errors_use_plain_words_and_name_the_other_wallet() {
    let texts = [
        RestoreRecoverShareError::UnknownRestorationId.to_string(),
        RestoreRecoverShareError::AcccessStructureMismatch.to_string(),
        RestoreRecoverShareError::AlreadyGotThisShare.to_string(),
        RestoreRecoverShareError::ShareBelongsElsewhere {
            location: elsewhere(),
        }
        .to_string(),
        RestorePhysicalBackupError::UnknownRestorationId.to_string(),
        RestorePhysicalBackupError::AlreadyGotThisShare.to_string(),
        RestorePhysicalBackupError::ShareBelongsElsewhere {
            location: elsewhere(),
        }
        .to_string(),
    ];
    for text in &texts {
        assert_plain(text);
    }
    assert!(texts[3].contains("'Savings'"), "{}", texts[3]);
    assert!(texts[6].contains("wallet 'Savings'"), "{}", texts[6]);
}

/// Each refusal names the kind of key it means, a wallet or a Nostr account, except the one that
/// can be raised when the key is gone, whose kind is then only a guess. The decryption-key
/// refusal isn't reworded here, so it isn't checked.
#[test]
fn adding_a_key_says_why_it_was_refused() {
    for (purpose, noun) in [
        (KeyPurpose::Bitcoin(bitcoin::Network::Signet), "wallet"),
        (KeyPurpose::Nostr, "Nostr account"),
    ] {
        for kind in [
            RecoverShareErrorKind::AlreadyGotThisShare,
            RecoverShareErrorKind::NoSuchAccessStructure,
            RecoverShareErrorKind::ShareImageIsWrong,
            RecoverShareErrorKind::AccessStructureMismatch,
        ] {
            let names_noun = !matches!(kind, RecoverShareErrorKind::NoSuchAccessStructure);
            let text = RecoverShareError {
                key_purpose: purpose,
                kind,
            }
            .to_string();
            assert_plain(&text);
            assert_eq!(text.contains(noun), names_noun, "{text:?}");
        }
    }
}

#[test]
fn removing_a_device_mid_signing_says_what_to_finish_first() {
    let text = DeleteShareError::DeviceInActiveSignSession.to_string();
    assert_plain(&text);
    // Any signing, a message as well as a transaction, and whether or not this device has
    // already signed.
    assert!(
        text.starts_with("This device is part of a signing request"),
        "{text:?}"
    );
    assert!(text.contains("Finish signing or cancel"), "{text:?}");
}
