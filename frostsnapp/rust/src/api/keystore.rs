//! Secrets kept in the platform key store. iOS and macOS use the Keychain, Windows uses the
//! Credential Manager, and Linux uses a Secret Service such as GNOME Keyring or KWallet. Android
//! keeps its own Keystore code in `SecureKeyManager.kt`, so nothing here runs there.

use frostsnap_core::SymmetricKey;

/// The key store entry that seals the Nostr identity at rest. Clearing the identity keeps it.
const NOSTR_IDENTITY_KEY: &str = "nostr-identity-key-v1";

/// Why the platform key store couldn't hand Frostsnap a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeystoreError {
    /// Linux has no Secret Service to keep the secret in.
    NoSecretService(String),
    /// The key store is locked, refused access, or holds a value Frostsnap can't use.
    Unavailable(String),
}

impl std::fmt::Display for KeystoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeystoreError::NoSecretService(detail) => {
                write!(f, "No Secret Service keyring is running. {detail}")
            }
            KeystoreError::Unavailable(detail) => {
                write!(f, "The system keyring is unavailable. {detail}")
            }
        }
    }
}

impl std::error::Error for KeystoreError {}

/// The key that seals the Nostr identity. It's made on first use and stays in the key store.
pub fn nostr_identity_key() -> Result<SymmetricKey, KeystoreError> {
    platform_secret(NOSTR_IDENTITY_KEY).map(SymmetricKey)
}

/// One 32-byte secret per name, made on first use and kept in the platform key store.
#[cfg(any(
    target_os = "ios",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
pub(crate) fn platform_secret(name: &str) -> Result<[u8; 32], KeystoreError> {
    keychain::secret(name)
}

#[cfg(not(any(
    target_os = "ios",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
)))]
pub(crate) fn platform_secret(_name: &str) -> Result<[u8; 32], KeystoreError> {
    Err(KeystoreError::Unavailable(
        "This platform keeps its keys outside the Rust library.".into(),
    ))
}

#[cfg(any(
    target_os = "ios",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
))]
mod keychain {
    use super::KeystoreError;
    use rand::RngCore;
    use std::sync::Mutex;

    const SERVICE: &str = "com.frostsnap.app";
    const SECRET_LEN: usize = 32;

    /// Two first uses racing would each store their own secret, and the loser's sealed data
    /// would never open again. Holding this lock makes the second caller read the first one's.
    static FIRST_USE: Mutex<()> = Mutex::new(());

    pub(super) fn secret(name: &str) -> Result<[u8; SECRET_LEN], KeystoreError> {
        let _first_use = FIRST_USE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = keyring::Entry::new(SERVICE, name).map_err(classify)?;
        match entry.get_secret() {
            Ok(stored) => usable(stored),
            Err(keyring::Error::NoEntry) => {
                let mut secret = [0u8; SECRET_LEN];
                rand::rngs::OsRng.fill_bytes(&mut secret);
                entry.set_secret(&secret).map_err(classify)?;
                Ok(secret)
            }
            Err(e) => Err(classify(e)),
        }
    }

    /// A stored value of the wrong length, or all zeros, is refused rather than replaced. Replacing
    /// it would lose whatever it sealed if it's ever repaired.
    fn usable(stored: Vec<u8>) -> Result<[u8; SECRET_LEN], KeystoreError> {
        let secret: [u8; SECRET_LEN] = stored.try_into().map_err(|_| {
            KeystoreError::Unavailable("The stored key has the wrong length.".into())
        })?;
        if secret == [0u8; SECRET_LEN] {
            return Err(KeystoreError::Unavailable(
                "The stored key is all zeros.".into(),
            ));
        }
        Ok(secret)
    }

    /// On Linux, a platform failure means the D-Bus call to the Secret Service failed, which in
    /// practice means no Secret Service is running. A locked keyring reports a storage error.
    fn classify(e: keyring::Error) -> KeystoreError {
        #[cfg(target_os = "linux")]
        if matches!(e, keyring::Error::PlatformFailure(_)) {
            return KeystoreError::NoSecretService(e.to_string());
        }
        KeystoreError::Unavailable(e.to_string())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Touches the real key store, so it runs by hand on each desktop OS with
        /// `cargo test -p rust_lib_frostsnapp platform_secret -- --ignored`.
        #[test]
        #[ignore]
        fn platform_secret_is_stable_and_nonzero() {
            const TEST_ENTRY: &str = "keystore-test-v1";
            let first = secret(TEST_ENTRY).unwrap();
            let second = secret(TEST_ENTRY).unwrap();
            assert_eq!(first, second);
            assert_ne!(first, [0u8; SECRET_LEN]);
            keyring::Entry::new(SERVICE, TEST_ENTRY)
                .unwrap()
                .delete_credential()
                .unwrap();
        }
    }
}
