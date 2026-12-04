use crate::sealed_identity::SealedIdentity;
use anyhow::{anyhow, Result};
use frostsnap_coordinator::persist::Persist;
use frostsnap_core::{AccessStructureId, AccessStructureRef, KeyId};
use frostsnap_nostr::{EventId, NostrIdentity, PublicKey};
use nostr_sdk::RelayUrl;
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;

/// The sealed identity's row. Its secret is sealed under a key from the platform key store.
const IDENTITY_ROW: &str = "identity_v1";
/// The plaintext identity rows from before sealing.
const LEGACY_IDENTITY_ROW: &str = "identity";
const LEGACY_NSEC_ROW: &str = "nsec";

/// The identity as it was found on disk.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum StoredIdentity {
    #[default]
    None,
    /// Read from the `identity_v1` row. It needs the platform key to use.
    Sealed(SealedIdentity),
    /// The plaintext `identity` row from before sealing. The first unlock seals it.
    Legacy(NostrIdentity),
    /// A row that doesn't parse. It stays on disk until the user imports a key or creates a new
    /// identity, so a bug or a newer format never costs the user their key.
    Unreadable,
}

#[derive(Clone, Default)]
pub struct NostrSettingsState {
    pub identity: StoredIdentity,
    /// User-configured relay URLs. Empty means fall back to app defaults.
    pub relay_urls: Vec<String>,
    /// Optional SOCKS5 proxy (`host:port`, e.g. `127.0.0.1:9050` for Tor/Orbot).
    pub socks5_proxy: Option<String>,
    /// Set when persisted relay or proxy rows failed validation on load; blocks
    /// network connections fail-closed instead of silently falling back to clearnet.
    pub config_error: Option<String>,
    relay_urls_corrupt: bool,
    socks5_proxy_corrupt: bool,
    pub access_structure_settings: HashMap<AccessStructureId, AccessStructureSettings>,
    /// Who owns which share of each wallet, as learned from the keygen or recovery this app took
    /// part in, or from the invite it joined with.
    pub share_owners: HashMap<AccessStructureId, ShareOwners>,
    /// The inner id of each wallet channel's creation event, from the invite link the app joined
    /// with or the first one the channel accepted. Later connections accept only that event.
    pub creation_events: HashMap<AccessStructureId, EventId>,
}

/// Each member's public key with the share indices they own.
pub type ShareOwners = Vec<(PublicKey, Vec<u32>)>;

/// Drops every share that more than one member claims. Nobody can be trusted with a share two
/// keys claim, and a member who copied someone's public share must not become its owner.
pub fn without_contested_shares(owners: &ShareOwners) -> ShareOwners {
    let mut claims: HashMap<u32, usize> = HashMap::new();
    for (_, indices) in owners {
        let unique: std::collections::BTreeSet<u32> = indices.iter().copied().collect();
        for index in unique {
            *claims.entry(index).or_default() += 1;
        }
    }
    owners
        .iter()
        .map(|(pubkey, indices)| {
            let mut kept: Vec<u32> = indices
                .iter()
                .copied()
                .filter(|index| claims[index] == 1)
                .collect();
            kept.sort_unstable();
            kept.dedup();
            (*pubkey, kept)
        })
        .filter(|(_, indices)| !indices.is_empty())
        .collect()
}

/// `existing` with the shares from `incoming` that `existing` doesn't name yet.
pub fn merge_share_owners(existing: &ShareOwners, incoming: &ShareOwners) -> ShareOwners {
    let known: std::collections::BTreeSet<u32> = existing
        .iter()
        .flat_map(|(_, indices)| indices.iter().copied())
        .collect();
    let mut merged = existing.clone();
    for (pubkey, indices) in without_contested_shares(incoming) {
        let new: Vec<u32> = indices.into_iter().filter(|i| !known.contains(i)).collect();
        if new.is_empty() {
            continue;
        }
        match merged.iter_mut().find(|(owner, _)| *owner == pubkey) {
            Some((_, owned)) => {
                owned.extend(new);
                owned.sort_unstable();
            }
            None => merged.push((pubkey, new)),
        }
    }
    merged
}

impl std::fmt::Debug for NostrSettingsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NostrSettingsState")
            .field("identity", &self.identity_kind())
            .field("relay_count", &self.relay_urls.len())
            .field("has_socks5_proxy", &self.socks5_proxy.is_some())
            .field("has_config_error", &self.config_error.is_some())
            .field(
                "access_structure_count",
                &self.access_structure_settings.len(),
            )
            .finish()
    }
}

impl NostrSettingsState {
    pub fn pubkey(&self) -> Option<PublicKey> {
        match &self.identity {
            StoredIdentity::Sealed(sealed) => Some(sealed.pubkey),
            StoredIdentity::Legacy(identity) => identity.public_key().ok(),
            StoredIdentity::None | StoredIdentity::Unreadable => None,
        }
    }

    fn identity_kind(&self) -> &'static str {
        match self.identity {
            StoredIdentity::None => "none",
            StoredIdentity::Sealed(_) => "sealed",
            StoredIdentity::Legacy(_) => "legacy",
            StoredIdentity::Unreadable => "unreadable",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccessStructureSettings {
    pub key_id: KeyId,
    pub coordination_ui_enabled: bool,
}

/// The rows the app keeps about one wallet. `None` means the app keeps no such row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WalletSettings {
    pub creation_event: Option<EventId>,
    pub share_owners: Option<ShareOwners>,
    pub access_structure: Option<AccessStructureSettings>,
}

#[derive(Clone, PartialEq)]
pub enum Mutation {
    /// Writes or deletes the sealed identity. Either way, the plaintext rows from before sealing
    /// go too.
    SetSealedIdentity {
        identity: Option<Box<SealedIdentity>>,
    },
    SetRelayUrls {
        relay_urls: Vec<String>,
    },
    SetSocks5Proxy {
        socks5_proxy: Option<String>,
    },
    SetCoordinationUiEnabled {
        access_structure_id: AccessStructureId,
        key_id: KeyId,
        enabled: bool,
    },
    SetShareOwners {
        access_structure_id: AccessStructureId,
        owners: ShareOwners,
    },
    SetCreationEvent {
        access_structure_id: AccessStructureId,
        creation_event_id: EventId,
    },
    /// Puts one wallet's rows back as they were, and removes the rows it didn't have.
    RestoreWalletSettings {
        access_structure_id: AccessStructureId,
        settings: WalletSettings,
    },
}

impl std::fmt::Debug for Mutation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mutation::SetSealedIdentity { identity } => f
                .debug_struct("SetSealedIdentity")
                .field("identity", identity)
                .finish(),
            Mutation::SetRelayUrls { relay_urls } => f
                .debug_struct("SetRelayUrls")
                .field("count", &relay_urls.len())
                .finish(),
            Mutation::SetSocks5Proxy { socks5_proxy } => f
                .debug_struct("SetSocks5Proxy")
                .field("enabled", &socks5_proxy.is_some())
                .finish(),
            Mutation::SetCoordinationUiEnabled {
                access_structure_id,
                key_id,
                enabled,
            } => f
                .debug_struct("SetCoordinationUiEnabled")
                .field("access_structure_id", access_structure_id)
                .field("key_id", key_id)
                .field("enabled", enabled)
                .finish(),
            Mutation::SetShareOwners {
                access_structure_id,
                owners,
            } => f
                .debug_struct("SetShareOwners")
                .field("access_structure_id", access_structure_id)
                .field("member_count", &owners.len())
                .finish(),
            Mutation::SetCreationEvent {
                access_structure_id,
                creation_event_id,
            } => f
                .debug_struct("SetCreationEvent")
                .field("access_structure_id", access_structure_id)
                .field("creation_event_id", creation_event_id)
                .finish(),
            Mutation::RestoreWalletSettings {
                access_structure_id,
                settings,
            } => f
                .debug_struct("RestoreWalletSettings")
                .field("access_structure_id", access_structure_id)
                .field("creation_event", &settings.creation_event)
                .field("has_share_owners", &settings.share_owners.is_some())
                .field("access_structure", &settings.access_structure)
                .finish(),
        }
    }
}

pub fn validate_relay_urls(urls: &[String]) -> Result<Vec<String>> {
    let mut normalized = Vec::with_capacity(urls.len());
    for raw in urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("relay URL must not be empty"));
        }
        let parsed =
            RelayUrl::parse(trimmed).map_err(|e| anyhow!("invalid relay URL '{trimmed}': {e}"))?;
        let canonical = parsed.to_string();
        if !normalized.contains(&canonical) {
            normalized.push(canonical);
        }
    }
    Ok(normalized)
}

pub fn validate_socks5_proxy(proxy: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = proxy else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let addr: SocketAddr = trimmed
        .parse()
        .map_err(|e| anyhow!("invalid SOCKS5 proxy address (expected ip:port): {e}"))?;
    Ok(Some(addr.to_string()))
}

impl NostrSettingsState {
    /// Replaces the identity, or removes it with `None`. Any plaintext identity goes either way.
    pub fn set_sealed_identity(
        &mut self,
        identity: Option<SealedIdentity>,
        mutations: &mut Vec<Mutation>,
    ) {
        let identity = identity.map(Box::new);
        self.mutate(Mutation::SetSealedIdentity { identity }, mutations);
    }

    pub fn set_relay_urls(
        &mut self,
        relay_urls: Vec<String>,
        mutations: &mut Vec<Mutation>,
    ) -> Result<()> {
        let normalized = validate_relay_urls(&relay_urls)?;
        self.mutate(
            Mutation::SetRelayUrls {
                relay_urls: normalized,
            },
            mutations,
        );
        Ok(())
    }

    pub fn set_socks5_proxy(
        &mut self,
        socks5_proxy: Option<String>,
        mutations: &mut Vec<Mutation>,
    ) -> Result<()> {
        let normalized = validate_socks5_proxy(socks5_proxy.as_deref())?;
        self.mutate(
            Mutation::SetSocks5Proxy {
                socks5_proxy: normalized,
            },
            mutations,
        );
        Ok(())
    }

    pub fn set_coordination_ui_enabled(
        &mut self,
        access_structure_ref: AccessStructureRef,
        enabled: bool,
        mutations: &mut Vec<Mutation>,
    ) {
        self.mutate(
            Mutation::SetCoordinationUiEnabled {
                access_structure_id: access_structure_ref.access_structure_id,
                key_id: access_structure_ref.key_id,
                enabled,
            },
            mutations,
        );
    }

    /// Replaces the wallet's list of who owns which share. Only a source this app took part
    /// in may do this: a keygen transcript, or a recovery of a wallet that's new to this app.
    pub fn set_share_owners(
        &mut self,
        access_structure_id: AccessStructureId,
        owners: ShareOwners,
        mutations: &mut Vec<Mutation>,
    ) {
        self.mutate(
            Mutation::SetShareOwners {
                access_structure_id,
                owners: without_contested_shares(&owners),
            },
            mutations,
        );
    }

    /// Saves the wallet channel's creation event, unless one is saved already. The first one the
    /// app trusted stays, so a later forged event can't replace it.
    pub fn remember_creation_event(
        &mut self,
        access_structure_id: AccessStructureId,
        creation_event_id: EventId,
        mutations: &mut Vec<Mutation>,
    ) {
        if self.creation_events.contains_key(&access_structure_id) {
            return;
        }
        self.mutate(
            Mutation::SetCreationEvent {
                access_structure_id,
                creation_event_id,
            },
            mutations,
        );
    }

    /// Adds owners for shares the saved list doesn't name yet, and never changes an owner the
    /// list already has. Used for sources that can't override a keygen, such as an invite or a
    /// recovery of a wallet this app already had.
    pub fn add_share_owners(
        &mut self,
        access_structure_id: AccessStructureId,
        owners: ShareOwners,
        mutations: &mut Vec<Mutation>,
    ) {
        let existing = self
            .share_owners
            .get(&access_structure_id)
            .cloned()
            .unwrap_or_default();
        self.mutate(
            Mutation::SetShareOwners {
                access_structure_id,
                owners: merge_share_owners(&existing, &owners),
            },
            mutations,
        );
    }

    /// The rows the app keeps about one wallet, so a failed save can put them back.
    pub fn wallet_settings(&self, access_structure_id: AccessStructureId) -> WalletSettings {
        WalletSettings {
            creation_event: self.creation_events.get(&access_structure_id).copied(),
            share_owners: self.share_owners.get(&access_structure_id).cloned(),
            access_structure: self
                .access_structure_settings
                .get(&access_structure_id)
                .cloned(),
        }
    }

    /// Puts one wallet's rows back to what [`Self::wallet_settings`] read earlier.
    pub fn restore_wallet_settings(
        &mut self,
        access_structure_id: AccessStructureId,
        settings: WalletSettings,
        mutations: &mut Vec<Mutation>,
    ) {
        self.mutate(
            Mutation::RestoreWalletSettings {
                access_structure_id,
                settings,
            },
            mutations,
        );
    }

    pub fn is_coordination_ui_enabled(&self, asid: AccessStructureId) -> bool {
        self.access_structure_settings
            .get(&asid)
            .is_some_and(|s| s.coordination_ui_enabled)
    }

    fn refresh_config_error(&mut self) {
        self.config_error = match (self.relay_urls_corrupt, self.socks5_proxy_corrupt) {
            (true, true) => Some(
                "Saved relay URLs and SOCKS5 proxy settings are corrupted. Refusing to connect directly — repair or reset them in Settings -> Advanced -> Network & relay settings."
                    .into(),
            ),
            (true, false) => Some(
                "Saved relay URL settings are corrupted. Refusing to fall back to default relays — repair or reset them in Settings -> Advanced -> Network & relay settings."
                    .into(),
            ),
            (false, true) => Some(
                "Saved SOCKS5 proxy setting is corrupted. Refusing to connect directly without your proxy — repair or reset it in Settings -> Advanced -> Network & relay settings."
                    .into(),
            ),
            (false, false) => None,
        };
    }

    pub fn reset_network_settings(&mut self, mutations: &mut Vec<Mutation>) {
        self.mutate(Mutation::SetRelayUrls { relay_urls: vec![] }, mutations);
        self.mutate(Mutation::SetSocks5Proxy { socks5_proxy: None }, mutations);
    }

    fn mutate(&mut self, mutation: Mutation, mutations: &mut Vec<Mutation>) {
        self.apply_mutation(mutation.clone());
        mutations.push(mutation);
    }

    fn apply_mutation(&mut self, mutation: Mutation) {
        match mutation {
            Mutation::SetSealedIdentity { identity } => {
                self.identity = match identity {
                    Some(sealed) => StoredIdentity::Sealed(*sealed),
                    None => StoredIdentity::None,
                };
            }
            Mutation::SetRelayUrls { relay_urls } => {
                self.relay_urls = relay_urls;
                self.relay_urls_corrupt = false;
                self.refresh_config_error();
            }
            Mutation::SetSocks5Proxy { socks5_proxy } => {
                self.socks5_proxy = socks5_proxy;
                self.socks5_proxy_corrupt = false;
                self.refresh_config_error();
            }
            Mutation::SetCoordinationUiEnabled {
                access_structure_id,
                key_id,
                enabled,
            } => {
                self.access_structure_settings
                    .entry(access_structure_id)
                    .and_modify(|s| {
                        s.coordination_ui_enabled = enabled;
                        s.key_id = key_id;
                    })
                    .or_insert(AccessStructureSettings {
                        key_id,
                        coordination_ui_enabled: enabled,
                    });
            }
            Mutation::SetShareOwners {
                access_structure_id,
                owners,
            } => {
                self.share_owners.insert(access_structure_id, owners);
            }
            Mutation::SetCreationEvent {
                access_structure_id,
                creation_event_id,
            } => {
                self.creation_events
                    .insert(access_structure_id, creation_event_id);
            }
            Mutation::RestoreWalletSettings {
                access_structure_id,
                settings,
            } => {
                let id = access_structure_id;
                restore_row(&mut self.creation_events, id, settings.creation_event);
                restore_row(&mut self.share_owners, id, settings.share_owners);
                restore_row(
                    &mut self.access_structure_settings,
                    id,
                    settings.access_structure,
                );
            }
        }
    }
}

fn restore_row<V>(rows: &mut HashMap<AccessStructureId, V>, id: AccessStructureId, row: Option<V>) {
    match row {
        Some(row) => rows.insert(id, row),
        None => rows.remove(&id),
    };
}

/// Reads the sealed row, or the plaintext row from before sealing when there's no sealed one. A
/// row that doesn't parse is reported and kept.
fn load_identity(tx: &rusqlite::Transaction) -> StoredIdentity {
    let row = |key: &str| {
        tx.query_row(
            "SELECT value FROM nostr_settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
    };
    match row(IDENTITY_ROW) {
        Ok(Some(text)) => match SealedIdentity::from_row(&text) {
            Ok(sealed) => return StoredIdentity::Sealed(sealed),
            Err(e) => {
                tracing::error!(error = %e, "the stored nostr identity doesn't parse; keeping it");
                return StoredIdentity::Unreadable;
            }
        },
        Ok(None) => {}
        Err(e) => {
            tracing::error!(error = %e, "the stored nostr identity isn't text; keeping it");
            return StoredIdentity::Unreadable;
        }
    }
    match row(LEGACY_IDENTITY_ROW) {
        Ok(Some(text)) => match serde_json::from_str::<NostrIdentity>(&text) {
            Ok(identity) => StoredIdentity::Legacy(identity),
            Err(_) => {
                tracing::error!("the plaintext nostr identity doesn't parse; keeping it");
                StoredIdentity::Unreadable
            }
        },
        Ok(None) => StoredIdentity::None,
        Err(e) => {
            tracing::error!(error = %e, "the plaintext nostr identity isn't text; keeping it");
            StoredIdentity::Unreadable
        }
    }
}

impl Persist<rusqlite::Connection> for NostrSettingsState {
    type Update = Vec<Mutation>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> Result<()> {
        let tx = conn.transaction()?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS nostr_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
            [],
        )?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS nostr_access_structure_settings (
                access_structure_id TEXT PRIMARY KEY,
                key_id TEXT NOT NULL,
                coordination_ui_enabled INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS nostr_share_owners (
                access_structure_id TEXT PRIMARY KEY,
                owners TEXT NOT NULL
            )",
            [],
        )?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS nostr_creation_events (
                access_structure_id TEXT PRIMARY KEY,
                creation_event_id TEXT NOT NULL
            )",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _: Self::LoadParams) -> Result<Self> {
        let mut state = NostrSettingsState::default();

        // Tolerant of stale/corrupt rows so startup is never blocked.
        let tx = conn.transaction()?;
        state.identity = load_identity(&tx);
        // A standalone nsec row predates the identity row, and nothing reads it.
        tx.execute(
            "DELETE FROM nostr_settings WHERE key = ?1",
            params![LEGACY_NSEC_ROW],
        )?;

        match tx
            .query_row(
                "SELECT value FROM nostr_settings WHERE key = 'relay_urls'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
        {
            Ok(Some(s)) => match serde_json::from_str::<Vec<String>>(&s)
                .ok()
                .and_then(|urls| validate_relay_urls(&urls).ok())
            {
                Some(urls) => state.relay_urls = urls,
                None => {
                    tracing::error!(
                        "stored nostr relay_urls row is invalid; refusing to fall back to defaults"
                    );
                    state.relay_urls_corrupt = true;
                }
            },
            Ok(None) => {}
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "stored nostr relay_urls row could not be decoded as TEXT; refusing to fall back to defaults"
                );
                state.relay_urls_corrupt = true;
            }
        }

        match tx
            .query_row(
                "SELECT value FROM nostr_settings WHERE key = 'socks5_proxy'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
        {
            Ok(Some(s)) => match validate_socks5_proxy(Some(&s)) {
                Ok(Some(proxy)) => state.socks5_proxy = Some(proxy),
                Ok(None) | Err(_) => {
                    tracing::error!(
                        "stored nostr socks5_proxy row is empty or invalid; refusing to fall back to direct clearnet"
                    );
                    state.socks5_proxy_corrupt = true;
                }
            },
            Ok(None) => {}
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "stored nostr socks5_proxy row could not be decoded as TEXT; refusing to fall back to direct clearnet"
                );
                state.socks5_proxy_corrupt = true;
            }
        }
        state.refresh_config_error();
        tx.commit()?;

        let mut stmt = conn.prepare(
            "SELECT access_structure_id, key_id, coordination_ui_enabled
             FROM nostr_access_structure_settings",
        )?;
        let mutations: Vec<Mutation> = stmt
            .query_map([], |row| {
                let raw_asid: String = row.get(0)?;
                let access_structure_id = AccessStructureId::from_str(&raw_asid).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let key_id: KeyId = row.get(1)?;
                let enabled: i64 = row.get(2)?;
                Ok(Mutation::SetCoordinationUiEnabled {
                    access_structure_id,
                    key_id,
                    enabled: enabled != 0,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        for mutation in mutations {
            state.apply_mutation(mutation);
        }

        let mut stmt =
            conn.prepare("SELECT access_structure_id, owners FROM nostr_share_owners")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (raw_asid, raw_owners) in rows {
            // A row that doesn't parse is skipped. The channel then falls back to its creation
            // event's list, the same as for a wallet with no saved owners.
            let parsed = AccessStructureId::from_str(&raw_asid)
                .ok()
                .zip(serde_json::from_str::<ShareOwners>(&raw_owners).ok());
            match parsed {
                Some((access_structure_id, owners)) => {
                    state.share_owners.insert(access_structure_id, owners);
                }
                None => tracing::warn!("skipping a share owners row that failed to parse"),
            }
        }

        let mut stmt = conn
            .prepare("SELECT access_structure_id, creation_event_id FROM nostr_creation_events")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (raw_asid, raw_event_id) in rows {
            // A row that doesn't parse is skipped, and the next channel state saves a new one.
            let parsed = AccessStructureId::from_str(&raw_asid)
                .ok()
                .zip(nostr_sdk::EventId::from_hex(&raw_event_id).ok());
            match parsed {
                Some((access_structure_id, event_id)) => {
                    state
                        .creation_events
                        .insert(access_structure_id, event_id.into());
                }
                None => tracing::warn!("skipping a creation event row that failed to parse"),
            }
        }

        Ok(state)
    }

    fn persist_update(
        &self,
        conn: &mut rusqlite::Connection,
        mutations: Self::Update,
    ) -> Result<()> {
        if mutations.is_empty() {
            return Ok(());
        }
        let tx = conn.transaction()?;
        for mutation in mutations {
            match mutation {
                Mutation::SetSealedIdentity { identity } => {
                    match identity {
                        Some(sealed) => tx.execute(
                            "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES (?1, ?2)",
                            params![IDENTITY_ROW, sealed.to_row()],
                        )?,
                        None => tx.execute(
                            "DELETE FROM nostr_settings WHERE key = ?1",
                            params![IDENTITY_ROW],
                        )?,
                    };
                    tx.execute(
                        "DELETE FROM nostr_settings WHERE key IN (?1, ?2)",
                        params![LEGACY_IDENTITY_ROW, LEGACY_NSEC_ROW],
                    )?;
                }
                Mutation::SetRelayUrls { relay_urls } => {
                    if relay_urls.is_empty() {
                        tx.execute("DELETE FROM nostr_settings WHERE key = 'relay_urls'", [])?;
                    } else {
                        let json = serde_json::to_string(&relay_urls)?;
                        tx.execute(
                            "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES ('relay_urls', ?1)",
                            params![json],
                        )?;
                    }
                }
                Mutation::SetSocks5Proxy { socks5_proxy } => match socks5_proxy {
                    Some(addr) => {
                        tx.execute(
                            "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES ('socks5_proxy', ?1)",
                            params![addr],
                        )?;
                    }
                    None => {
                        tx.execute("DELETE FROM nostr_settings WHERE key = 'socks5_proxy'", [])?;
                    }
                },
                Mutation::SetCoordinationUiEnabled {
                    access_structure_id,
                    key_id,
                    enabled,
                } => {
                    tx.execute(
                        "INSERT INTO nostr_access_structure_settings
                            (access_structure_id, key_id, coordination_ui_enabled)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(access_structure_id) DO UPDATE SET
                            coordination_ui_enabled = excluded.coordination_ui_enabled,
                            key_id = excluded.key_id",
                        params![access_structure_id.to_string(), key_id, enabled as i64],
                    )?;
                }
                Mutation::SetShareOwners {
                    access_structure_id,
                    owners,
                } => {
                    tx.execute(
                        "INSERT OR REPLACE INTO nostr_share_owners (access_structure_id, owners)
                         VALUES (?1, ?2)",
                        params![
                            access_structure_id.to_string(),
                            serde_json::to_string(&owners)?
                        ],
                    )?;
                }
                Mutation::SetCreationEvent {
                    access_structure_id,
                    creation_event_id,
                } => {
                    tx.execute(
                        "INSERT OR REPLACE INTO nostr_creation_events
                            (access_structure_id, creation_event_id)
                         VALUES (?1, ?2)",
                        params![access_structure_id.to_string(), creation_event_id.to_hex()],
                    )?;
                }
                Mutation::RestoreWalletSettings {
                    access_structure_id,
                    settings,
                } => restore_wallet_rows(&tx, access_structure_id, settings)?,
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// Writes one wallet's rows as `settings` holds them, and deletes the rows it doesn't hold.
fn restore_wallet_rows(
    tx: &rusqlite::Transaction,
    access_structure_id: AccessStructureId,
    settings: WalletSettings,
) -> Result<()> {
    let id = access_structure_id.to_string();
    match settings.creation_event {
        Some(event_id) => tx.execute(
            "INSERT OR REPLACE INTO nostr_creation_events (access_structure_id, creation_event_id)
             VALUES (?1, ?2)",
            params![id, event_id.to_hex()],
        )?,
        None => tx.execute(
            "DELETE FROM nostr_creation_events WHERE access_structure_id = ?1",
            params![id],
        )?,
    };
    match settings.share_owners {
        Some(owners) => tx.execute(
            "INSERT OR REPLACE INTO nostr_share_owners (access_structure_id, owners)
             VALUES (?1, ?2)",
            params![id, serde_json::to_string(&owners)?],
        )?,
        None => tx.execute(
            "DELETE FROM nostr_share_owners WHERE access_structure_id = ?1",
            params![id],
        )?,
    };
    match settings.access_structure {
        Some(row) => tx.execute(
            "INSERT OR REPLACE INTO nostr_access_structure_settings
                (access_structure_id, key_id, coordination_ui_enabled)
             VALUES (?1, ?2, ?3)",
            params![id, row.key_id, row.coordination_ui_enabled as i64],
        )?,
        None => tx.execute(
            "DELETE FROM nostr_access_structure_settings WHERE access_structure_id = ?1",
            params![id],
        )?,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use frostsnap_coordinator::persist::Persist;
    use frostsnap_core::SymmetricKey;
    use frostsnap_nostr::Nsec;
    use rusqlite::params;
    use std::path::PathBuf;

    const KEY: SymmetricKey = SymmetricKey([5; 32]);

    fn conn_with_schema() -> rusqlite::Connection {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        <NostrSettingsState as Persist<rusqlite::Connection>>::migrate(&mut conn).unwrap();
        conn
    }

    fn file_conn_with_schema(name: &str) -> (rusqlite::Connection, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "frostsnap-nostr-state-{name}-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        <NostrSettingsState as Persist<rusqlite::Connection>>::migrate(&mut conn).unwrap();
        (conn, path)
    }

    fn generated_identity() -> NostrIdentity {
        NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: "Alice".into(),
            created_at: 1234,
        }
    }

    /// The forms a secret takes in text: the bech32 nsec and the scalar's hex.
    fn secret_texts(identity: &NostrIdentity) -> [String; 2] {
        let keys = identity.keys().unwrap();
        let nsec = match identity {
            NostrIdentity::Generated { nsec, .. } | NostrIdentity::Imported { nsec, .. } => {
                nsec.0.clone()
            }
        };
        [nsec, keys.secret_key().to_secret_hex()]
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    fn insert_row(conn: &mut rusqlite::Connection, key: &str, value: &str) {
        conn.execute(
            "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES (?1, ?2)",
            params![key, value],
        )
        .unwrap();
    }

    fn row_exists(conn: &rusqlite::Connection, key: &str) -> bool {
        conn.query_row(
            "SELECT 1 FROM nostr_settings WHERE key = ?1",
            params![key],
            |_| Ok(()),
        )
        .is_ok()
    }

    #[test]
    fn load_no_rows() {
        let mut conn = conn_with_schema();
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity, StoredIdentity::None);
        assert!(state.relay_urls.is_empty());
        assert!(state.socks5_proxy.is_none());
    }

    /// The plaintext row stays until the first unlock seals it, so a keyring failure can't lose
    /// the key.
    #[test]
    fn a_plaintext_identity_loads_as_legacy_and_stays_on_disk() {
        let mut conn = conn_with_schema();
        let id = generated_identity();
        insert_row(&mut conn, "identity", &serde_json::to_string(&id).unwrap());
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity, StoredIdentity::Legacy(id.clone()));
        assert_eq!(state.pubkey(), Some(id.public_key().unwrap()));
        assert!(row_exists(&conn, "identity"));
    }

    #[test]
    fn an_old_shape_identity_is_kept_as_unreadable() {
        let mut conn = conn_with_schema();
        insert_row(
            &mut conn,
            "identity",
            r#"{"mode":"imported","pubkey":"0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20","cached_public_profile":null}"#,
        );
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity, StoredIdentity::Unreadable);
        assert!(row_exists(&conn, "identity"));
    }

    #[test]
    fn a_plaintext_identity_with_a_bad_nsec_is_kept_as_unreadable() {
        let mut conn = conn_with_schema();
        insert_row(
            &mut conn,
            "identity",
            r#"{"Generated":{"nsec":"not-a-real-nsec","name":"Bob","created_at":42}}"#,
        );
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity, StoredIdentity::Unreadable);
        assert!(row_exists(&conn, "identity"));
    }

    #[test]
    fn a_sealed_row_that_does_not_parse_is_kept_as_unreadable() {
        let mut conn = conn_with_schema();
        insert_row(&mut conn, "identity_v1", "not json");
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity, StoredIdentity::Unreadable);
        assert!(row_exists(&conn, "identity_v1"));
    }

    #[test]
    fn load_orphan_nsec_row_cleared() {
        let mut conn = conn_with_schema();
        insert_row(&mut conn, "nsec", "nsec1anything");
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity, StoredIdentity::None);
        assert!(!row_exists(&conn, "nsec"));
    }

    #[test]
    fn sealed_identity_row_holds_no_secret() {
        let (mut conn, path) = file_conn_with_schema("sealed-row");
        let identities = [
            generated_identity(),
            NostrIdentity::Imported {
                nsec: Nsec::generate(),
                cached_profile: Default::default(),
            },
        ];
        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        for identity in &identities {
            let mut mutations = Vec::new();
            let sealed = SealedIdentity::seal(identity, KEY).unwrap();
            state.set_sealed_identity(Some(sealed), &mut mutations);
            state.persist_update(&mut conn, mutations).unwrap();

            let value: String = conn
                .query_row("SELECT value FROM nostr_settings", [], |row| row.get(0))
                .unwrap();
            assert!(!value.contains("nsec1"));
            for secret in secret_texts(identity) {
                assert!(!value.contains(&secret));
            }
        }
        drop(conn);

        let raw = std::fs::read(&path).unwrap();
        assert!(!contains(&raw, "nsec1"));
        for identity in &identities {
            for secret in secret_texts(identity) {
                assert!(!contains(&raw, &secret));
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sealing_or_clearing_the_identity_drops_the_plaintext_rows() {
        for sealed in [
            Some(SealedIdentity::seal(&generated_identity(), KEY).unwrap()),
            None,
        ] {
            let mut conn = conn_with_schema();
            let legacy = generated_identity();
            insert_row(
                &mut conn,
                "identity",
                &serde_json::to_string(&legacy).unwrap(),
            );
            let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
            insert_row(&mut conn, "nsec", "nsec1anything");

            let mut mutations = Vec::new();
            state.set_sealed_identity(sealed.clone(), &mut mutations);
            state.persist_update(&mut conn, mutations).unwrap();

            assert!(!row_exists(&conn, "identity"));
            assert!(!row_exists(&conn, "nsec"));
            assert_eq!(row_exists(&conn, "identity_v1"), sealed.is_some());
            let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
            assert_eq!(reloaded.identity, state.identity);
        }
    }

    #[test]
    fn relay_urls_and_socks5_proxy_persist_and_validate() {
        let mut conn = conn_with_schema();
        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        let mut mutations = Vec::new();

        assert!(state
            .set_relay_urls(vec!["http://not-a-relay".into()], &mut mutations)
            .is_err());
        assert!(state
            .set_socks5_proxy(Some("not-an-addr".into()), &mut mutations)
            .is_err());
        assert!(mutations.is_empty());

        state
            .set_relay_urls(
                vec![
                    "wss://relay.example.com".into(),
                    "ws://myrelay.onion".into(),
                    "wss://relay.example.com".into(),
                ],
                &mut mutations,
            )
            .unwrap();
        state
            .set_socks5_proxy(Some("127.0.0.1:9050".into()), &mut mutations)
            .unwrap();
        state.persist_update(&mut conn, mutations).unwrap();

        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(
            reloaded.relay_urls,
            vec!["wss://relay.example.com", "ws://myrelay.onion"]
        );
        assert_eq!(reloaded.socks5_proxy.as_deref(), Some("127.0.0.1:9050"));

        let mut clear_mutations = Vec::new();
        let mut reloaded = reloaded;
        reloaded
            .set_relay_urls(vec![], &mut clear_mutations)
            .unwrap();
        reloaded
            .set_socks5_proxy(None, &mut clear_mutations)
            .unwrap();
        reloaded.persist_update(&mut conn, clear_mutations).unwrap();

        let cleared = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(cleared.relay_urls.is_empty());
        assert!(cleared.socks5_proxy.is_none());
        assert!(!row_exists(&conn, "relay_urls"));
        assert!(!row_exists(&conn, "socks5_proxy"));
    }

    #[test]
    fn debug_formatting_redacts_nsec() {
        let identity = generated_identity();
        let mut state = NostrSettingsState::default();
        let mut mutations = Vec::new();
        let sealed = SealedIdentity::seal(&identity, KEY).unwrap();
        state.set_sealed_identity(Some(sealed), &mut mutations);

        let state_debug = format!("{state:?}");
        let mut_debug = format!("{mutations:?}");
        for secret in secret_texts(&identity) {
            assert!(!state_debug.contains(&secret));
            assert!(!mut_debug.contains(&secret));
        }

        let legacy = NostrSettingsState {
            identity: StoredIdentity::Legacy(identity.clone()),
            ..Default::default()
        };
        for secret in secret_texts(&identity) {
            assert!(!format!("{legacy:?}").contains(&secret));
        }
    }

    #[test]
    fn access_structure_settings_persist_roundtrip() {
        let mut conn = conn_with_schema();
        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        let as_ref = AccessStructureRef {
            key_id: KeyId([0x11; 32]),
            access_structure_id: AccessStructureId([0x22; 32]),
        };

        let mut mutations = Vec::new();
        state.set_coordination_ui_enabled(as_ref, true, &mut mutations);
        state.persist_update(&mut conn, mutations).unwrap();

        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(reloaded.is_coordination_ui_enabled(as_ref.access_structure_id));
        assert_eq!(
            reloaded
                .access_structure_settings
                .get(&as_ref.access_structure_id)
                .unwrap()
                .key_id,
            as_ref.key_id
        );
    }

    #[test]
    fn share_owners_persist_roundtrip_and_skip_corrupt_rows() {
        let mut conn = conn_with_schema();
        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        let asid = AccessStructureId([0x22; 32]);
        let owners = vec![
            (PublicKey([1; 32]), vec![1, 3]),
            (PublicKey([2; 32]), vec![2]),
        ];

        let mut mutations = Vec::new();
        state.set_share_owners(asid, owners.clone(), &mut mutations);
        state.persist_update(&mut conn, mutations).unwrap();
        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(reloaded.share_owners.get(&asid), Some(&owners));

        conn.execute(
            "INSERT INTO nostr_share_owners (access_structure_id, owners) VALUES (?1, 'not json')",
            params![AccessStructureId([0x33; 32]).to_string()],
        )
        .unwrap();
        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(reloaded.share_owners.len(), 1);
    }

    #[test]
    fn corrupt_proxy_or_relays_fail_closed_without_deleting_rows() {
        let mut conn = conn_with_schema();
        insert_row(&mut conn, "socks5_proxy", "not-a-valid-proxy");
        insert_row(&mut conn, "relay_urls", "not-valid-json");

        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(
            state.config_error.is_some(),
            "corrupt transport settings must set config_error fail-closed"
        );
        assert!(
            row_exists(&conn, "socks5_proxy"),
            "corrupt socks5_proxy row must not be silently deleted"
        );
        assert!(
            row_exists(&conn, "relay_urls"),
            "corrupt relay_urls row must not be silently deleted"
        );

        // Repairing only the proxy keeps config_error set while relay_urls is still corrupt.
        let mut mutations = Vec::new();
        state
            .set_socks5_proxy(Some("127.0.0.1:9050".into()), &mut mutations)
            .unwrap();
        state.persist_update(&mut conn, mutations).unwrap();
        assert!(state.config_error.is_some());

        // Repairing relay_urls clears config_error.
        let mut mutations = Vec::new();
        state
            .set_relay_urls(vec!["wss://relay.example.com".into()], &mut mutations)
            .unwrap();
        state.persist_update(&mut conn, mutations).unwrap();
        assert!(state.config_error.is_none());

        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(reloaded.config_error.is_none());
        assert_eq!(reloaded.socks5_proxy.as_deref(), Some("127.0.0.1:9050"));
        assert_eq!(reloaded.relay_urls, vec!["wss://relay.example.com"]);
    }

    #[test]
    fn empty_socks5_proxy_row_fails_closed_without_deleting_row() {
        for raw in ["", "   "] {
            let mut conn = conn_with_schema();
            insert_row(&mut conn, "socks5_proxy", raw);

            let state = NostrSettingsState::load(&mut conn, ()).unwrap();
            assert!(
                state.config_error.is_some(),
                "empty socks5_proxy row '{raw}' must fail closed instead of falling back to clearnet"
            );
            assert!(state.socks5_proxy.is_none());
            assert!(row_exists(&conn, "socks5_proxy"));
        }
    }

    #[test]
    fn non_text_blob_transport_rows_fail_closed_without_deleting_rows() {
        let mut conn = conn_with_schema();
        conn.execute(
            "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES (?1, ?2)",
            params!["socks5_proxy", &[0xDEu8, 0xAD, 0xBE, 0xEF][..]],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES (?1, ?2)",
            params!["relay_urls", &[0xCAu8, 0xFE, 0xBA, 0xBE][..]],
        )
        .unwrap();

        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(state.config_error.is_some());
        assert!(state.socks5_proxy.is_none());
        assert!(state.relay_urls.is_empty());
        assert!(row_exists(&conn, "socks5_proxy"));
        assert!(row_exists(&conn, "relay_urls"));

        let mut mutations = Vec::new();
        state.reset_network_settings(&mut mutations);
        state.persist_update(&mut conn, mutations).unwrap();
        assert!(state.config_error.is_none());
        assert!(!row_exists(&conn, "socks5_proxy"));
        assert!(!row_exists(&conn, "relay_urls"));
    }

    #[test]
    fn a_contested_share_is_left_out_of_the_owner_list() {
        let alice = PublicKey([1; 32]);
        let mallory = PublicKey([2; 32]);
        let owners = vec![(mallory, vec![1, 3]), (alice, vec![1, 2])];
        assert_eq!(
            without_contested_shares(&owners),
            vec![(mallory, vec![3]), (alice, vec![2])]
        );
    }

    /// The first creation event the app trusted stays saved, so a later one can't replace it.
    #[test]
    fn the_first_creation_event_stays_saved() {
        let mut conn = conn_with_schema();
        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        let asid = AccessStructureId([0x22; 32]);
        let first = EventId([1; 32]);

        let mut mutations = Vec::new();
        state.remember_creation_event(asid, first, &mut mutations);
        state.remember_creation_event(asid, EventId([2; 32]), &mut mutations);
        assert_eq!(mutations.len(), 1);
        state.persist_update(&mut conn, mutations).unwrap();

        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(reloaded.creation_events.get(&asid), Some(&first));
    }

    /// An invite or a later recovery can fill gaps in a keygen's list but never change an owner
    /// the list already names.
    #[test]
    fn adding_owners_only_fills_gaps() {
        let mut conn = conn_with_schema();
        let mut state = NostrSettingsState::load(&mut conn, ()).unwrap();
        let asid = AccessStructureId([0x22; 32]);
        let alice = PublicKey([1; 32]);
        let bob = PublicKey([2; 32]);
        let mallory = PublicKey([3; 32]);

        let mut mutations = Vec::new();
        state.set_share_owners(asid, vec![(alice, vec![1])], &mut mutations);
        state.add_share_owners(
            asid,
            vec![(mallory, vec![1]), (bob, vec![2])],
            &mut mutations,
        );
        state.persist_update(&mut conn, mutations).unwrap();

        let reloaded = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(
            reloaded.share_owners.get(&asid),
            Some(&vec![(alice, vec![1]), (bob, vec![2])])
        );
    }
}
