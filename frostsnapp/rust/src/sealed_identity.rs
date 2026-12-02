//! The Nostr identity at rest. Only its 32-byte secret scalar is sealed, with ChaCha20-Poly1305
//! under a key from the platform key store. The pubkey and the display details stay readable, so
//! the app can show the identity before it unlocks the secret.
//!
//! A row is JSON with `pubkey` (x-only, lowercase hex), `mode` and `sealed`. `sealed` is standard
//! base64 of 60 bytes, which are the 12-byte nonce, the 32-byte ciphertext and the 16-byte tag.
//! The AAD is [`AAD_PREFIX`] followed by the 32-byte pubkey. `mode` isn't in the AAD, so name and
//! profile edits rewrite the row without the key.

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    ChaCha20Poly1305, Nonce, Tag,
};
use frostsnap_core::SymmetricKey;
use frostsnap_nostr::{NostrIdentity, NostrProfile, Nsec, PublicKey};
use nostr_sdk::{nips::nip19::ToBech32, Keys, SecretKey};
use rand::RngCore;
use zeroize::Zeroizing;

const AAD_PREFIX: &[u8] = b"frostsnap/nostr-identity/v1";
const NONCE_LEN: usize = 12;
const SECRET_LEN: usize = 32;
const TAG_LEN: usize = 16;
const SEALED_LEN: usize = NONCE_LEN + SECRET_LEN + TAG_LEN;

/// How the identity presents itself. It's stored in clear next to the sealed secret.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityMode {
    Generated { name: String, created_at: u64 },
    Imported { cached_profile: NostrProfile },
}

impl IdentityMode {
    pub fn of(identity: &NostrIdentity) -> Self {
        match identity {
            NostrIdentity::Generated {
                name, created_at, ..
            } => IdentityMode::Generated {
                name: name.clone(),
                created_at: *created_at,
            },
            NostrIdentity::Imported { cached_profile, .. } => IdentityMode::Imported {
                cached_profile: cached_profile.clone(),
            },
        }
    }

    /// The identity that presents itself this way with the given secret.
    pub fn with_nsec(&self, nsec: Nsec) -> NostrIdentity {
        match self.clone() {
            IdentityMode::Generated { name, created_at } => NostrIdentity::Generated {
                nsec,
                name,
                created_at,
            },
            IdentityMode::Imported { cached_profile } => NostrIdentity::Imported {
                nsec,
                cached_profile,
            },
        }
    }
}

/// The identity as stored. Its secret needs the platform key to open.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedIdentity {
    pub pubkey: PublicKey,
    pub mode: IdentityMode,
    sealed: [u8; SEALED_LEN],
}

impl std::fmt::Debug for SealedIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealedIdentity")
            .field("pubkey", &self.pubkey)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Row {
    pubkey: PublicKey,
    mode: IdentityMode,
    sealed: String,
}

impl SealedIdentity {
    pub fn seal(identity: &NostrIdentity, key: SymmetricKey) -> Result<Self> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        Self::seal_with_nonce(identity, key, nonce)
    }

    fn seal_with_nonce(
        identity: &NostrIdentity,
        key: SymmetricKey,
        nonce: [u8; NONCE_LEN],
    ) -> Result<Self> {
        let keys = identity.keys()?;
        let pubkey = PublicKey::from(keys.public_key());
        let mut sealed = [0u8; SEALED_LEN];
        let (nonce_part, rest) = sealed.split_at_mut(NONCE_LEN);
        let (body, tag) = rest.split_at_mut(SECRET_LEN);
        nonce_part.copy_from_slice(&nonce);
        body.copy_from_slice(keys.secret_key().as_secret_bytes());
        let computed_tag = cipher(key)
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad(pubkey), body)
            .map_err(|_| anyhow!("The identity couldn't be sealed."))?;
        tag.copy_from_slice(&computed_tag);
        Ok(Self {
            pubkey,
            mode: IdentityMode::of(identity),
            sealed,
        })
    }

    /// Opens the secret and checks that it belongs to the stored pubkey.
    pub fn open(&self, key: SymmetricKey) -> Result<NostrIdentity> {
        let (nonce, rest) = self.sealed.split_at(NONCE_LEN);
        let (body, tag) = rest.split_at(SECRET_LEN);
        let mut secret = Zeroizing::new([0u8; SECRET_LEN]);
        secret.copy_from_slice(body);
        cipher(key)
            .decrypt_in_place_detached(
                Nonce::from_slice(nonce),
                &aad(self.pubkey),
                &mut secret[..],
                Tag::from_slice(tag),
            )
            .map_err(|_| anyhow!("This device's key doesn't open the stored identity."))?;
        let keys = Keys::new(SecretKey::from_slice(&secret[..])?);
        if PublicKey::from(keys.public_key()) != self.pubkey {
            return Err(anyhow!(
                "The stored identity's secret belongs to another public key."
            ));
        }
        let nsec = Nsec(keys.secret_key().to_bech32()?);
        Ok(self.mode.with_nsec(nsec))
    }

    /// The same secret presented another way. The secret stays sealed, so no key is needed.
    pub fn with_mode(&self, mode: IdentityMode) -> Self {
        Self {
            mode,
            ..self.clone()
        }
    }

    pub fn to_row(&self) -> String {
        let row = Row {
            pubkey: self.pubkey,
            mode: self.mode.clone(),
            sealed: BASE64.encode(self.sealed),
        };
        serde_json::to_string(&row).expect("a sealed identity row always serializes")
    }

    pub fn from_row(text: &str) -> Result<Self> {
        let row: Row = serde_json::from_str(text)?;
        let sealed = BASE64
            .decode(&row.sealed)?
            .try_into()
            .map_err(|_| anyhow!("The sealed identity has the wrong length."))?;
        Ok(Self {
            pubkey: row.pubkey,
            mode: row.mode,
            sealed,
        })
    }
}

fn cipher(key: SymmetricKey) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(&key.0.into())
}

fn aad(pubkey: PublicKey) -> Vec<u8> {
    [AAD_PREFIX, &pubkey.0[..]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: SymmetricKey = SymmetricKey([9; 32]);

    fn generated() -> NostrIdentity {
        NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: "Alice".into(),
            created_at: 1_764_633_600,
        }
    }

    fn imported() -> NostrIdentity {
        NostrIdentity::Imported {
            nsec: Nsec::generate(),
            cached_profile: NostrProfile {
                name: Some("Bob".into()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_sealed_identity_opens_with_its_key_and_no_other() {
        for identity in [generated(), imported()] {
            let sealed = SealedIdentity::seal(&identity, KEY).unwrap();
            let reloaded = SealedIdentity::from_row(&sealed.to_row()).unwrap();
            assert_eq!(reloaded, sealed);
            assert_eq!(reloaded.open(KEY).unwrap(), identity);
            assert!(reloaded.open(SymmetricKey([8; 32])).is_err());
        }
    }

    /// Checks the row against the documented format with a separate decryption, so a change to
    /// the layout can't pass by changing both sides at once.
    #[test]
    fn the_sealed_row_follows_the_documented_layout() {
        let identity = generated();
        let nonce = [7u8; NONCE_LEN];
        let sealed = SealedIdentity::seal_with_nonce(&identity, KEY, nonce).unwrap();
        let row: serde_json::Value = serde_json::from_str(&sealed.to_row()).unwrap();

        let pubkey = identity.public_key().unwrap();
        assert_eq!(row["pubkey"], pubkey.to_hex());
        assert_eq!(
            row["mode"],
            serde_json::json!({"generated": {"name": "Alice", "created_at": 1_764_633_600}})
        );
        let sealed_text = row["sealed"].as_str().unwrap();
        assert_eq!(sealed_text.len(), 80);
        let bytes = BASE64.decode(sealed_text).unwrap();
        assert_eq!(bytes.len(), 60);
        assert_eq!(bytes[..12], nonce);

        let mut aad = b"frostsnap/nostr-identity/v1".to_vec();
        assert_eq!(aad.len(), 27);
        aad.extend_from_slice(&pubkey.0);
        let mut secret = bytes[12..44].to_vec();
        ChaCha20Poly1305::new(&KEY.0.into())
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                &aad,
                &mut secret,
                Tag::from_slice(&bytes[44..]),
            )
            .unwrap();
        assert_eq!(
            secret,
            identity.keys().unwrap().secret_key().as_secret_bytes()
        );
    }

    #[test]
    fn a_secret_moved_under_another_pubkey_stays_shut() {
        let sealed = SealedIdentity::seal(&generated(), KEY).unwrap();
        let other = SealedIdentity::seal(&generated(), KEY).unwrap();
        let moved = SealedIdentity {
            pubkey: other.pubkey,
            ..sealed
        };
        assert!(moved.open(KEY).is_err());
    }

    #[test]
    fn a_new_mode_keeps_the_sealed_secret() {
        let identity = imported();
        let sealed = SealedIdentity::seal(&identity, KEY).unwrap();
        let profile = NostrProfile {
            name: Some("Bob Updated".into()),
            ..Default::default()
        };
        let updated = sealed.with_mode(IdentityMode::Imported {
            cached_profile: profile.clone(),
        });
        assert_eq!(updated.sealed, sealed.sealed);
        match updated.open(KEY).unwrap() {
            NostrIdentity::Imported { cached_profile, .. } => assert_eq!(cached_profile, profile),
            other => panic!("expected an imported identity, got {other:?}"),
        }
    }
}
