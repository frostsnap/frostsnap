use anyhow::{anyhow, Result};
use frostsnap_coordinator::persist::Persist;
use frostsnap_core::{AccessStructureId, AccessStructureRef, KeyId};
use frostsnap_nostr::{NostrIdentity, PublicKey};
use nostr_sdk::RelayUrl;
use rusqlite::params;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;

#[derive(Clone, Default)]
pub struct NostrSettingsState {
    pub identity: Option<NostrIdentity>,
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
}

impl std::fmt::Debug for NostrSettingsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NostrSettingsState")
            .field("has_identity", &self.identity.is_some())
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
        self.identity.as_ref().and_then(|id| id.public_key().ok())
    }
}

#[derive(Clone, Debug)]
pub struct AccessStructureSettings {
    pub key_id: KeyId,
    pub coordination_ui_enabled: bool,
}

#[derive(Clone, PartialEq)]
pub enum Mutation {
    SetIdentity {
        identity: Option<NostrIdentity>,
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
}

impl std::fmt::Debug for Mutation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mutation::SetIdentity { identity } => f
                .debug_struct("SetIdentity")
                .field("present", &identity.is_some())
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
    /// Atomically replace the identity record.
    pub fn set_identity(
        &mut self,
        identity: Option<NostrIdentity>,
        mutations: &mut Vec<Mutation>,
    ) -> Result<()> {
        if let Some(id) = &identity {
            // Validate the nsec before staging so apply_mutation is infallible.
            id.keys()?;
        }
        self.mutate(Mutation::SetIdentity { identity }, mutations);
        Ok(())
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
            Mutation::SetIdentity { identity } => {
                self.identity = identity;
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
        tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _: Self::LoadParams) -> Result<Self> {
        let mut state = NostrSettingsState::default();

        // Tolerant of stale/corrupt rows so startup is never blocked.
        let tx = conn.transaction()?;
        let identity_json: Option<String> = tx
            .query_row(
                "SELECT value FROM nostr_settings WHERE key = 'identity'",
                [],
                |row| row.get(0),
            )
            .ok();
        state.identity = match identity_json {
            Some(s) => match serde_json::from_str::<NostrIdentity>(&s) {
                Ok(id) => Some(id),
                Err(_) => {
                    tracing::warn!("stored nostr identity row failed to deserialize; clearing");
                    tx.execute("DELETE FROM nostr_settings WHERE key = 'identity'", [])?;
                    None
                }
            },
            None => None,
        };
        // Legacy standalone nsec row is no longer used — remove if present.
        tx.execute("DELETE FROM nostr_settings WHERE key = 'nsec'", [])?;

        let relays_json: Option<String> = tx
            .query_row(
                "SELECT value FROM nostr_settings WHERE key = 'relay_urls'",
                [],
                |row| row.get(0),
            )
            .ok();
        state.relay_urls = match relays_json {
            Some(s) => match serde_json::from_str::<Vec<String>>(&s)
                .ok()
                .and_then(|urls| validate_relay_urls(&urls).ok())
            {
                Some(urls) => urls,
                None => {
                    tracing::error!(
                        "stored nostr relay_urls row is invalid; refusing to fall back to defaults"
                    );
                    state.relay_urls_corrupt = true;
                    Vec::new()
                }
            },
            None => Vec::new(),
        };

        let proxy_row: Option<String> = tx
            .query_row(
                "SELECT value FROM nostr_settings WHERE key = 'socks5_proxy'",
                [],
                |row| row.get(0),
            )
            .ok();
        state.socks5_proxy = match proxy_row {
            Some(s) => match validate_socks5_proxy(Some(&s)) {
                Ok(proxy) => proxy,
                Err(_) => {
                    tracing::error!(
                        "stored nostr socks5_proxy row is invalid; refusing to fall back to direct clearnet"
                    );
                    state.socks5_proxy_corrupt = true;
                    None
                }
            },
            None => None,
        };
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
                Mutation::SetIdentity { identity } => {
                    match identity {
                        Some(id) => {
                            let json = serde_json::to_string(&id)?;
                            tx.execute(
                                "INSERT OR REPLACE INTO nostr_settings (key, value) VALUES ('identity', ?1)",
                                params![json],
                            )?;
                        }
                        None => {
                            tx.execute("DELETE FROM nostr_settings WHERE key = 'identity'", [])?;
                        }
                    }
                    tx.execute("DELETE FROM nostr_settings WHERE key = 'nsec'", [])?;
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
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frostsnap_coordinator::persist::Persist;
    use frostsnap_nostr::Nsec;
    use rusqlite::params;

    fn conn_with_schema() -> rusqlite::Connection {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        <NostrSettingsState as Persist<rusqlite::Connection>>::migrate(&mut conn).unwrap();
        conn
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
        assert!(state.identity.is_none());
        assert!(state.relay_urls.is_empty());
        assert!(state.socks5_proxy.is_none());
    }

    #[test]
    fn load_valid_new_format() {
        let mut conn = conn_with_schema();
        let nsec = Nsec::generate();
        let id = NostrIdentity::Generated {
            nsec,
            name: "Alice".into(),
            created_at: 1234,
        };
        insert_row(&mut conn, "identity", &serde_json::to_string(&id).unwrap());
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert_eq!(state.identity.as_ref(), Some(&id));
        assert!(state.pubkey().is_some());
    }

    #[test]
    fn load_old_shape_identity_json_clears_row() {
        let mut conn = conn_with_schema();
        insert_row(
            &mut conn,
            "identity",
            r#"{"mode":"imported","pubkey":"0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20","cached_public_profile":null}"#,
        );
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(state.identity.is_none());
        assert!(!row_exists(&conn, "identity"));
    }

    #[test]
    fn load_new_format_with_invalid_nsec_clears_row() {
        let mut conn = conn_with_schema();
        insert_row(
            &mut conn,
            "identity",
            r#"{"Generated":{"nsec":"not-a-real-nsec","name":"Bob","created_at":42}}"#,
        );
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(state.identity.is_none());
        assert!(!row_exists(&conn, "identity"));
    }

    #[test]
    fn load_orphan_nsec_row_cleared() {
        let mut conn = conn_with_schema();
        insert_row(&mut conn, "nsec", "nsec1anything");
        let state = NostrSettingsState::load(&mut conn, ()).unwrap();
        assert!(state.identity.is_none());
        assert!(!row_exists(&conn, "nsec"));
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
        let nsec = Nsec::generate();
        let raw_secret = nsec.0.clone();
        let mut state = NostrSettingsState::default();
        let mut mutations = Vec::new();
        state
            .set_identity(
                Some(NostrIdentity::Generated {
                    nsec,
                    name: "Alice".into(),
                    created_at: 1,
                }),
                &mut mutations,
            )
            .unwrap();

        let state_debug = format!("{state:?}");
        let mut_debug = format!("{mutations:?}");
        assert!(!state_debug.contains(&raw_secret));
        assert!(!mut_debug.contains(&raw_secret));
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
}
