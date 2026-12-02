pub mod keygen_run;
pub mod remote_keygen;
pub mod remote_recovery;

use crate::api::bitcoin::RTransaction;
use crate::api::broadcast::{BehaviorBroadcast, Broadcast};
use crate::api::signing::{signing_details_for_key, validate_binonces, SigningDetails, UnsignedTx};
use crate::frb_generated::{RustAutoOpaque, StreamSink};
use crate::nostr_settings_state::{
    validate_relay_urls, validate_socks5_proxy, Mutation as NostrSettingsMutation,
    NostrSettingsState,
};
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::persist::Persisted;
use frostsnap_core::coordinator::signing::RemoteSignRandomness;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::{
    coordinator::{KeyContext, ParticipantBinonces, ParticipantSignatureShares},
    message::EncodedSignature,
    AccessStructureId, AccessStructureRef, KeyId, MasterAppkey, SignSessionId, SymmetricKey,
    WireSignTask,
};
pub use frostsnap_nostr::NostrProfile;
use frostsnap_nostr::{
    keygen::{LobbyChannelMetadata, LobbyClient},
    ChannelClient, ChannelHandle as InnerChannelHandle, ChannelInitData, ChannelKeys,
    ChannelRunner, Client, Keys, NostrDatabaseExt,
};
use frostsnapp_macros::broadcast_handle;
use nostr_lmdb::NostrLMDB;
use nostr_sdk::client::{ClientOptions, Connection, ConnectionTarget};
use rusqlite::Connection as SqliteConnection;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DEFAULT_GENERATED_DISPLAY_NAME: &str = "Co-signer";
const IMPORT_PROFILE_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_PROFILE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub use frostsnap_nostr::{
    ChannelEvent, ChannelParticipant, ChannelSecret, ConfirmedSubsetEntry, ConnectionState,
    EventId, GroupMember, ObservationKind, ParticipantShares, PublicKey, SigningEvent,
};

#[frb(opaque)]
pub struct ChannelConnectionParams {
    pub(crate) key_context: KeyContext,
    pub(crate) init_data: Option<ChannelInitData>,
    pub(crate) share_owners: Vec<ParticipantShares>,
}

static NOSTR_LMDB: Mutex<Option<Arc<NostrLMDB>>> = Mutex::new(None);

fn init_nostr_lmdb(data_dir: &Path) -> Result<Arc<NostrLMDB>> {
    let mut slot = NOSTR_LMDB.lock().unwrap();
    if let Some(existing) = slot.as_ref() {
        return Ok(existing.clone());
    }
    let lmdb_path = data_dir.join("nostr-lmdb");
    let db = NostrLMDB::open(&lmdb_path)
        .map_err(|e| anyhow!("failed to open nostr lmdb at {}: {e}", lmdb_path.display()))?;
    let db = Arc::new(db);
    *slot = Some(db.clone());
    Ok(db)
}

fn get_nostr_lmdb() -> Result<Arc<NostrLMDB>> {
    NOSTR_LMDB
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| anyhow!("nostr lmdb not initialized"))
}

// ============================================================================
// NostrSettings - Identity, relay/proxy config, and per-wallet UI state
// ============================================================================

#[derive(Clone, Debug)]
pub struct AccessStructureSettings {
    pub key_id: KeyId,
    pub coordination_ui_enabled: bool,
}

impl AccessStructureSettings {
    fn default_for_ref(asref: AccessStructureRef) -> Self {
        Self {
            key_id: asref.key_id,
            coordination_ui_enabled: false,
        }
    }
}

broadcast_handle! { pub struct AccessStructureSettingsBcast(pub BehaviorBroadcast<AccessStructureSettings>); }

broadcast_handle! { pub struct ChannelEventBcast(pub Broadcast<ChannelEvent>); }

#[derive(Clone)]
struct BroadcastSink {
    bcast: Broadcast<ChannelEvent>,
}

impl frostsnap_coordinator::Sink<ChannelEvent> for BroadcastSink {
    fn send(&self, event: ChannelEvent) {
        self.bcast.add(&event);
    }
}

#[frb(opaque)]
pub struct NostrSettings {
    settings: Persisted<NostrSettingsState>,
    db: Arc<Mutex<SqliteConnection>>,
    identity_sink: Option<StreamSink<Option<PublicKey>>>,
    coordination_broadcasts:
        RwLock<HashMap<AccessStructureId, BehaviorBroadcast<AccessStructureSettings>>>,
    /// Why remote features are off for this run, when the settings or the relay cache failed
    /// to load. The rest of the app works without them.
    unavailable: Option<String>,
}

impl NostrSettings {
    /// Loads the settings. A failure turns remote features off with a visible reason instead of
    /// stopping the app, so local wallets keep working.
    pub(crate) fn new(db: Arc<Mutex<SqliteConnection>>, data_dir: PathBuf) -> Self {
        Self::new_with_cache(db, &data_dir, |dir| init_nostr_lmdb(dir).map(|_| ()))
    }

    fn new_with_cache(
        db: Arc<Mutex<SqliteConnection>>,
        data_dir: &Path,
        open_cache: impl FnOnce(&Path) -> Result<()>,
    ) -> Self {
        Self::load(db, data_dir, open_cache).unwrap_or_else(|e| {
            tracing::error!(error = %e, "remote coordination settings failed to load");
            Self::unavailable(format!(
                "Remote features are off because their settings couldn't load. {e}"
            ))
        })
    }

    fn unavailable(reason: String) -> Self {
        let mut conn = SqliteConnection::open_in_memory().expect("an in-memory database opens");
        let settings = Persisted::new(&mut conn, ()).expect("empty settings load");
        Self {
            settings,
            db: Arc::new(Mutex::new(conn)),
            identity_sink: None,
            coordination_broadcasts: RwLock::new(HashMap::new()),
            unavailable: Some(reason),
        }
    }

    fn load(
        db: Arc<Mutex<SqliteConnection>>,
        data_dir: &Path,
        open_cache: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        let settings: Persisted<NostrSettingsState> = {
            let mut conn = db.lock().unwrap();
            Persisted::new(&mut *conn, ())?
        };

        let coordination_broadcasts = RwLock::new(HashMap::new());
        {
            let mut map = coordination_broadcasts.write().unwrap();
            for (asid, settings) in &settings.access_structure_settings {
                map.insert(
                    *asid,
                    BehaviorBroadcast::seeded(AccessStructureSettings {
                        key_id: settings.key_id,
                        coordination_ui_enabled: settings.coordination_ui_enabled,
                    }),
                );
            }
        }

        open_cache(data_dir)?;

        Ok(Self {
            settings,
            db,
            identity_sink: None,
            coordination_broadcasts,
            unavailable: None,
        })
    }

    pub fn sub_identity(&mut self, sink: StreamSink<Option<PublicKey>>) -> Result<()> {
        self.identity_sink.replace(sink);
        self.emit_identity();
        Ok(())
    }

    #[frb(sync)]
    pub fn access_structure(
        &self,
        access_structure_ref: AccessStructureRef,
    ) -> AccessStructureSettingsBcast {
        AccessStructureSettingsBcast::new(self.broadcast_for(access_structure_ref))
    }

    fn broadcast_for(
        &self,
        access_structure_ref: AccessStructureRef,
    ) -> BehaviorBroadcast<AccessStructureSettings> {
        let asid = access_structure_ref.access_structure_id;
        if let Some(b) = self.coordination_broadcasts.read().unwrap().get(&asid) {
            return b.clone();
        }
        let mut map = self.coordination_broadcasts.write().unwrap();
        if let Some(b) = map.get(&asid) {
            return b.clone();
        }
        let initial = self
            .settings
            .access_structure_settings
            .get(&asid)
            .map(|s| AccessStructureSettings {
                key_id: s.key_id,
                coordination_ui_enabled: s.coordination_ui_enabled,
            })
            .unwrap_or_else(|| AccessStructureSettings::default_for_ref(access_structure_ref));
        let broadcast = BehaviorBroadcast::seeded(initial);
        map.insert(asid, broadcast.clone());
        broadcast
    }

    fn emit_identity(&self) {
        if let Some(sink) = &self.identity_sink {
            let _ = sink.add(self.settings.pubkey());
        }
    }

    fn emit_access_structure(&self, asref: AccessStructureRef) {
        let asid = asref.access_structure_id;
        let snapshot = self
            .settings
            .access_structure_settings
            .get(&asid)
            .map(|s| AccessStructureSettings {
                key_id: s.key_id,
                coordination_ui_enabled: s.coordination_ui_enabled,
            })
            .unwrap_or_else(|| AccessStructureSettings::default_for_ref(asref));
        self.broadcast_for(asref).add(&snapshot);
    }

    #[frb(sync)]
    pub fn current(&self) -> Option<PublicKey> {
        self.settings.pubkey()
    }

    #[frb(sync)]
    pub fn current_identity(&self) -> Option<NostrIdentity> {
        self.settings.identity.clone()
    }

    /// Idempotent invisible bootstrap for primary flows: returns the existing
    /// identity unchanged if present, otherwise generates and persists a fresh
    /// private `Generated` identity without prompting for Nostr account setup.
    pub fn ensure_generated_identity(
        &mut self,
        display_name: Option<String>,
    ) -> Result<NostrIdentity> {
        if let Some(existing) = self.settings.identity.clone() {
            return Ok(existing);
        }
        let name = display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GENERATED_DISPLAY_NAME)
            .to_string();
        let identity = NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name,
            created_at: now_secs(),
        };
        self.write(|st, update| st.set_identity(Some(identity.clone()), update))?;
        self.emit_identity();
        tracing::info!("bootstrapped generated remote coordination identity");
        Ok(identity)
    }

    /// Update the local display name on an existing `Generated` identity without
    /// rotating its secret key.
    pub fn update_generated_display_name(&mut self, name: String) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("display name must not be empty"));
        }
        let updated = match self.settings.identity.as_ref() {
            Some(NostrIdentity::Generated { nsec, .. }) => NostrIdentity::Generated {
                nsec: nsec.clone(),
                name: trimmed.to_string(),
                created_at: now_secs(),
            },
            Some(NostrIdentity::Imported { .. }) => {
                return Err(anyhow!(
                    "cannot edit display name on an imported Nostr identity"
                ));
            }
            None => return Err(anyhow!("no identity configured")),
        };
        self.write(|st, update| st.set_identity(Some(updated), update))?;
        self.emit_identity();
        Ok(())
    }

    /// Generate a fresh private `Generated` identity (Advanced Settings / explicit reset).
    pub fn generate_new_identity(&mut self, name: String) -> Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("display name must not be empty"));
        }
        let nsec = Nsec::generate();
        let nsec_str = nsec.0.clone();
        let identity = NostrIdentity::Generated {
            nsec,
            name: trimmed.to_string(),
            created_at: now_secs(),
        };
        self.write(|st, update| st.set_identity(Some(identity), update))?;
        self.emit_identity();
        tracing::info!("generated new remote coordination identity");
        Ok(nsec_str)
    }

    /// Advanced Settings: import an existing `nsec` with optional cached profile.
    pub fn set_imported_identity(
        &mut self,
        nsec: String,
        cached_public_profile: Option<NostrProfile>,
    ) -> Result<()> {
        let nsec = Nsec::parse(nsec)?;
        let identity = NostrIdentity::Imported {
            nsec,
            cached_profile: cached_public_profile.unwrap_or_default(),
        };
        self.write(|st, update| st.set_identity(Some(identity), update))?;
        self.emit_identity();
        tracing::info!("imported external Nostr identity");
        Ok(())
    }

    pub fn clear_identity(&mut self) -> Result<()> {
        self.write(|st, update| st.set_identity(None, update))?;
        self.emit_identity();
        tracing::info!("cleared remote coordination identity");
        Ok(())
    }

    #[frb(sync)]
    pub fn get_nsec(&self) -> Result<String> {
        self.settings
            .identity
            .as_ref()
            .map(|id| match id {
                NostrIdentity::Imported { nsec, .. } | NostrIdentity::Generated { nsec, .. } => {
                    nsec.0.clone()
                }
            })
            .ok_or_else(|| anyhow!("no Nostr identity configured"))
    }

    #[frb(sync)]
    pub fn has_identity(&self) -> bool {
        self.settings.identity.is_some()
    }

    /// Custom user-configured relay URLs (empty means app defaults are used).
    #[frb(sync)]
    pub fn relay_urls(&self) -> Vec<String> {
        self.settings.relay_urls.clone()
    }

    /// Relays the client should connect to: user-configured list if non-empty,
    /// otherwise `default_relay_urls()`.
    #[frb(sync)]
    pub fn effective_relay_urls(&self) -> Vec<String> {
        if self.settings.relay_urls.is_empty() {
            default_relay_urls()
        } else {
            self.settings.relay_urls.clone()
        }
    }

    /// Persist custom/private relay URLs (pass empty vec to revert to defaults).
    pub fn set_relay_urls(&mut self, urls: Vec<String>) -> Result<()> {
        self.write(|st, update| st.set_relay_urls(urls, update))
    }

    /// Optional persisted SOCKS5 proxy address (`ip:port`, e.g. `127.0.0.1:9050`).
    #[frb(sync)]
    pub fn socks5_proxy(&self) -> Option<String> {
        self.settings.socks5_proxy.clone()
    }

    /// Persist or clear the SOCKS5 proxy address. Fails closed on malformed addresses.
    pub fn set_socks5_proxy(&mut self, proxy: Option<String>) -> Result<()> {
        self.write(|st, update| st.set_socks5_proxy(proxy, update))
    }

    /// Non-null when persisted relay/proxy settings were corrupted on load.
    /// Blocks network client creation fail-closed until repaired or reset.
    #[frb(sync)]
    pub fn config_error(&self) -> Option<String> {
        self.unavailable
            .clone()
            .or_else(|| self.settings.config_error.clone())
    }

    /// Atomically reset relay URLs and SOCKS5 proxy back to defaults, clearing
    /// any fail-closed transport `config_error`.
    pub fn reset_network_settings(&mut self) -> Result<()> {
        self.write(|st, update| {
            st.reset_network_settings(update);
            Ok(())
        })
    }

    #[frb(sync)]
    pub fn is_coordination_ui_enabled(&self, access_structure_id: AccessStructureId) -> bool {
        self.settings
            .is_coordination_ui_enabled(access_structure_id)
    }

    pub fn set_coordination_ui_enabled(
        &mut self,
        access_structure_ref: AccessStructureRef,
        enabled: bool,
    ) -> Result<()> {
        self.write(|st, update| {
            st.set_coordination_ui_enabled(access_structure_ref, enabled, update);
            Ok(())
        })?;
        self.emit_access_structure(access_structure_ref);
        Ok(())
    }

    /// A member's profile from the local relay cache. Reads the cache directly, so looking up a
    /// name never connects to a relay.
    pub async fn cached_profile(&self, pubkey: PublicKey) -> Option<NostrProfile> {
        let database = get_nostr_lmdb().ok()?;
        match database.metadata(pubkey.into()).await {
            Ok(Some(metadata)) => Some(NostrProfile::from_metadata(pubkey, metadata)),
            _ => None,
        }
    }

    /// Who owns which share of the wallet, as saved by [`Self::set_share_owners`]. Empty when
    /// this app never learned it.
    #[frb(sync)]
    pub fn share_owners(&self, access_structure_id: AccessStructureId) -> Vec<ChannelParticipant> {
        self.settings
            .share_owners
            .get(&access_structure_id)
            .map(|owners| {
                owners
                    .iter()
                    .map(|(pubkey, share_indices)| ChannelParticipant {
                        pubkey: *pubkey,
                        share_indices: share_indices.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Replaces who owns which share of the wallet. Only for a list this app took part in
    /// making: a keygen, or a recovery of a wallet that was new to this app. Later connections
    /// refuse offers that name another member's share, and the channel can be created with the
    /// full list. A share two members claim is left out.
    pub fn set_share_owners(
        &mut self,
        access_structure_id: AccessStructureId,
        owners: Vec<ChannelParticipant>,
    ) -> Result<()> {
        let owners = owners_list(owners);
        self.write(|st, update| {
            st.set_share_owners(access_structure_id, owners, update);
            Ok(())
        })
    }

    /// Adds owners for shares the saved list doesn't name yet. For lists from an invite or from
    /// a recovery of a wallet this app already had, which must never replace a keygen's owners.
    pub fn add_share_owners(
        &mut self,
        access_structure_id: AccessStructureId,
        owners: Vec<ChannelParticipant>,
    ) -> Result<()> {
        let owners = owners_list(owners);
        self.write(|st, update| {
            st.add_share_owners(access_structure_id, owners, update);
            Ok(())
        })
    }

    /// Applies a settings change and writes it. When the change or its write fails, `mutate2`
    /// puts memory back as it was, so the failed change doesn't linger and a retry writes it
    /// again.
    fn write<R>(
        &mut self,
        change: impl FnOnce(&mut NostrSettingsState, &mut Vec<NostrSettingsMutation>) -> Result<R>,
    ) -> Result<R> {
        if let Some(reason) = &self.unavailable {
            return Err(anyhow!("{reason}"));
        }
        let mut conn = self.db.lock().unwrap();
        self.settings.mutate2(&mut *conn, change)
    }
}

fn owners_list(owners: Vec<ChannelParticipant>) -> crate::nostr_settings_state::ShareOwners {
    owners
        .into_iter()
        .map(|p| (p.pubkey, p.share_indices))
        .collect()
}

// ============================================================================
// ChannelHandle - per-consumer handle returned from connect_to_channel
// ============================================================================

#[frb(opaque)]
pub struct ChannelHandle {
    bcast: Broadcast<ChannelEvent>,
    key_context: KeyContext,
    nostr_client: Client,
    identity: NostrIdentity,
    pending: tokio::sync::Mutex<Option<ChannelClient>>,
    inner: tokio::sync::OnceCell<InnerChannelHandle>,
    closed: AtomicBool,
}

impl ChannelHandle {
    #[frb(sync)]
    pub fn events(&self) -> ChannelEventBcast {
        ChannelEventBcast::new(self.bcast.clone())
    }

    pub async fn start(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) || self.inner.initialized() {
            return Ok(());
        }
        let mut pending = self.pending.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            let _ = pending.take();
            return Ok(());
        }
        if self.inner.initialized() {
            return Ok(());
        }
        let cc = pending
            .take()
            .ok_or_else(|| anyhow!("channel handle has no pending client"))?;
        let sink = BroadcastSink {
            bcast: self.bcast.clone(),
        };
        let inner = cc
            .run(self.nostr_client.clone(), sink, self.identity.clone())
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "failed to start channel runner");
                e
            })?;
        if self.closed.load(Ordering::SeqCst) {
            inner.runner_handle.shutdown();
            return Ok(());
        }
        let _ = self.inner.set(inner);
        // Re-check after publishing into `OnceCell` so a concurrent `close()`
        // that raced before `set()` cannot miss shutting down the runner.
        if self.closed.load(Ordering::SeqCst) {
            if let Some(started) = self.inner.get() {
                started.runner_handle.shutdown();
            }
        }
        Ok(())
    }

    fn require_inner(&self) -> Result<&InnerChannelHandle> {
        self.inner
            .get()
            .ok_or_else(|| anyhow!("channel handle not started — call start() first"))
    }

    pub async fn send_message(
        &self,
        content: String,
        reply_to: Option<EventId>,
    ) -> Result<EventId> {
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        inner.send_message(content, reply_to, &keys).await
    }

    pub async fn send_receive_address(
        &self,
        derivation_index: u32,
        memo: String,
    ) -> Result<EventId> {
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        inner
            .send_receive_address(&keys, derivation_index, memo)
            .await
    }

    /// Propose a transaction for signing. Borrows `unsigned_tx` (#640) so the Dart
    /// handle stays valid for subsequent `wire_sign_task_bitcoin_transaction` calls.
    pub async fn send_sign_request(
        &self,
        unsigned_tx: &UnsignedTx,
        message: String,
    ) -> Result<EventId> {
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        let sign_task = WireSignTask::BitcoinTransaction(unsigned_tx.template_tx().clone());
        inner.send_sign_request(&keys, sign_task, message).await
    }

    pub async fn send_test_sign_request(
        &self,
        test_message: String,
        message: String,
    ) -> Result<EventId> {
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        let sign_task = WireSignTask::Test {
            message: test_message,
        };
        inner.send_sign_request(&keys, sign_task, message).await
    }

    pub async fn send_sign_offer(
        &self,
        request_id: EventId,
        binonces: Vec<RustAutoOpaque<ParticipantBinonces>>,
    ) -> Result<EventId> {
        let owned: Vec<ParticipantBinonces> =
            binonces.iter().map(|b| b.blocking_read().clone()).collect();
        validate_binonces(&owned)?;
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        inner.send_sign_offer(&keys, request_id, owned).await
    }

    pub async fn send_sign_partial(
        &self,
        request_id: EventId,
        offer_subset: Vec<EventId>,
        shares: &ParticipantSignatureShares,
    ) -> Result<EventId> {
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        inner
            .send_sign_partial(&keys, request_id, offer_subset, shares.clone())
            .await
    }

    pub async fn send_sign_cancel(&self, request_id: EventId) -> Result<EventId> {
        let inner = self.require_inner()?;
        let keys = inner.runner_handle.signing_keys().clone();
        inner.send_sign_cancel(&keys, request_id).await
    }

    /// Pump a wallet-stream tx into the channel runner for chat -> tx correlation.
    /// Borrows `tx` (#640) and preserves `confirmations` alongside `first_seen`/`is_mine`.
    pub async fn notify_tx_observed(&self, tx: &crate::api::bitcoin::Transaction) -> Result<()> {
        let wallet_tx = frostsnap_coordinator::bitcoin::wallet::Transaction {
            inner: Arc::new(tx.inner.clone()),
            txid: tx.inner.compute_txid(),
            confirmation_time: tx.confirmation_time.clone(),
            confirmations: tx.confirmations,
            first_seen: tx.first_seen,
            last_seen: tx.last_seen,
            prevouts: tx.prevouts.clone(),
            is_mine: tx.is_mine.clone(),
        };
        self.require_inner()?.notify_tx_observed(wallet_tx).await
    }

    /// Render a `WireSignTask` scoped to this channel's wallet key.
    #[frb(sync)]
    pub fn signing_details(&self, sign_task: &WireSignTask) -> SigningDetails {
        signing_details_for_key(sign_task, self.key_context.master_appkey())
    }

    /// Build a `SealedSigningData` bundle when Dart receives `SigningEvent::RoundConfirmed`.
    /// Borrows `sign_task` and `binonces` (#640) and binds `randomness` (#678).
    #[frb(sync)]
    pub fn seal_round_confirmed(
        &self,
        request_id: EventId,
        sign_task: &WireSignTask,
        binonces: Vec<RustAutoOpaque<ParticipantBinonces>>,
        randomness: RemoteSignRandomness,
    ) -> Result<SealedSigningData> {
        let owned_binonces: Vec<ParticipantBinonces> =
            binonces.iter().map(|b| b.blocking_read().clone()).collect();
        validate_binonces(&owned_binonces)?;
        // Validate binonce counts against the sign task immediately (F12 fail-closed).
        let _ = frostsnap_core::message::GroupSignReq::from_binonces(
            sign_task.clone(),
            self.key_context.access_structure_id(),
            &owned_binonces,
            &randomness,
        )?;
        Ok(SealedSigningData {
            request_id,
            sign_task: sign_task.clone(),
            binonces: owned_binonces,
            randomness,
            key_context: self.key_context.clone(),
        })
    }

    #[frb(sync)]
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(inner) = self.inner.get() {
            inner.runner_handle.shutdown();
        }
    }
}

// ============================================================================
// NostrClient - Unified client for channels, lobbies, and explicit profile ops
// ============================================================================

pub struct NostrClient {
    client: Client,
}

impl NostrClient {
    /// Connect using persisted `NostrSettings`, failing closed if transport
    /// settings were corrupted on load (`config_error.is_some()`).
    pub async fn connect_from_settings(settings: &NostrSettings) -> Result<Self> {
        if let Some(err) = settings.config_error() {
            return Err(anyhow!("{err}"));
        }
        Self::connect_with_config(settings.effective_relay_urls(), settings.socks5_proxy()).await
    }

    /// Connect using explicit relay URLs (falling back to defaults if empty) and
    /// optional SOCKS5 proxy (`ip:port`, e.g. `127.0.0.1:9050`). Fails closed on
    /// malformed relay URLs or proxy addresses. Internal-only so Dart must
    /// connect through fail-closed `connect_from_settings`.
    #[frb(ignore)]
    pub(crate) async fn connect_with_config(
        relays: Vec<String>,
        socks5_proxy: Option<String>,
    ) -> Result<Self> {
        let relay_urls = if relays.is_empty() {
            default_relay_urls()
        } else {
            validate_relay_urls(&relays)?
        };
        let proxy_addr: Option<SocketAddr> = validate_socks5_proxy(socks5_proxy.as_deref())?
            .map(|s| s.parse())
            .transpose()?;

        let database = get_nostr_lmdb()?;
        let mut builder = Client::builder().database(database);
        if let Some(addr) = proxy_addr {
            let opts = ClientOptions::new()
                .connection(Connection::new().proxy(addr).target(ConnectionTarget::All));
            builder = builder.opts(opts);
        }
        let client = builder.build();

        let mut added = 0usize;
        for url in &relay_urls {
            match client.add_relay(url).await {
                Ok(_) => added += 1,
                Err(e) => {
                    tracing::warn!(relay = %url, error = %e, "failed to add relay");
                }
            }
        }
        anyhow::ensure!(added > 0, "failed to add any configured relay");

        client.connect().await;
        Ok(Self { client })
    }

    /// Explicitly shut down all relay connections and background tasks for this client.
    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }

    /// Cache-only profile lookup from local LMDB. Never issues plaintext
    /// public-relay kind-0 queries for channel peers (F13 privacy invariant).
    pub async fn fetch_profile(&self, pubkey: &PublicKey) -> Result<Option<NostrProfile>> {
        let nostr_pk = (*pubkey).into();
        match self.client.database().metadata(nostr_pk).await {
            Ok(Some(metadata)) => Ok(Some(NostrProfile::from_metadata(*pubkey, metadata))),
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::debug!(error = %e, "failed to read cached profile from local db");
                Ok(None)
            }
        }
    }

    /// Explicit user-initiated public-relay kind-0 refresh for an `Imported`
    /// identity (Advanced Settings only).
    pub async fn refresh_imported_profile(
        &self,
        pubkey: &PublicKey,
    ) -> Result<Option<NostrProfile>> {
        self.fetch_public_profile_with_timeout(pubkey, REFRESH_PROFILE_FETCH_TIMEOUT)
            .await
    }

    async fn fetch_public_profile_with_timeout(
        &self,
        pubkey: &PublicKey,
        timeout: Duration,
    ) -> Result<Option<NostrProfile>> {
        let nostr_pk = (*pubkey).into();
        match self.client.fetch_metadata(nostr_pk, timeout).await {
            Ok(Some(metadata)) => Ok(Some(NostrProfile::from_metadata(*pubkey, metadata))),
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::debug!(error = %e, "failed to fetch external kind-0 profile");
                Ok(None)
            }
        }
    }

    /// Explicit user-initiated kind-0 lookup when importing an external `nsec`
    /// in Advanced Settings.
    pub async fn fetch_profile_for_import(&self, nsec: String) -> Result<NostrProfile> {
        let keys = Keys::parse(&nsec).map_err(|_| anyhow!("invalid nsec"))?;
        let pubkey: PublicKey = keys.public_key().into();
        match self
            .fetch_public_profile_with_timeout(&pubkey, IMPORT_PROFILE_FETCH_TIMEOUT)
            .await?
        {
            Some(profile) => Ok(profile),
            None => Err(anyhow!(
                "No public profile found for this nsec. \
                 Publish a kind 0 metadata event in your Nostr client, then try again."
            )),
        }
    }

    pub async fn connect_to_channel(
        &self,
        identity: NostrIdentity,
        params: &ChannelConnectionParams,
    ) -> Result<ChannelHandle> {
        let key_context = params.key_context.clone();
        let channel_client =
            ChannelClient::new(params.key_context.clone(), params.init_data.clone())
                .with_share_owners(params.share_owners.clone());

        Ok(ChannelHandle {
            bcast: Broadcast::<ChannelEvent>::default(),
            key_context,
            nostr_client: self.client.clone(),
            identity,
            pending: tokio::sync::Mutex::new(Some(channel_client)),
            inner: tokio::sync::OnceCell::new(),
            closed: AtomicBool::new(false),
        })
    }

    /// Looks up the wallet a `frostsnap://channel/…` link points to. Nothing is saved: the app
    /// shows the result and saves it with [`ChannelInvite::save`] only after the user agrees.
    /// Only the creation event the link pins counts, so an older forged event can't stand in for
    /// it. Checks that the link's secret belongs to the wallet it names and that every share
    /// index is usable.
    pub async fn fetch_channel_invite(&self, invite: WalletInvite) -> Result<ChannelInvite> {
        let channel_keys = ChannelKeys::from_channel_secret(&invite.secret);
        let pinned_event = ChannelRunner::new(channel_keys.clone())
            .signing_channel()
            .with_creation_check(pinned_invite_check(
                channel_keys.clone(),
                invite.creation_event_id.into(),
            ))
            .fetch_init_event(&self.client)
            .await?;
        if let Some(event) = pinned_event {
            return ChannelInvite::from_event(&channel_keys, &event);
        }
        // Only the error message depends on whether some other wallet answers this link.
        let other_wallet = ChannelRunner::new(channel_keys.clone())
            .signing_channel()
            .with_creation_check(invite_check(channel_keys))
            .fetch_init_event(&self.client)
            .await?;
        Err(match other_wallet {
            Some(_) => anyhow!(
                "The wallet on the relays doesn't match this link. Ask the sender for a new link."
            ),
            None => anyhow!("No wallet was found for this link."),
        })
    }

    /// Opens a keygen lobby hosted by `identity`. Its invite link names the host, so joiners
    /// only trust this identity's creation event.
    pub async fn create_remote_lobby(
        &self,
        identity: NostrIdentity,
        key_name: String,
        purpose: KeyPurpose,
    ) -> Result<self::remote_keygen::RemoteLobbyHandle> {
        let keys = identity.keys()?;
        let invite = new_lobby_invite(&keys);
        let invite_link = invite.keygen_link();
        let lobby_client = LobbyClient::new(invite);
        let metadata = LobbyChannelMetadata { key_name, purpose };
        let init_event = lobby_client.build_creation_event(&keys, &metadata).await?;
        let (bridge, sink) = self::remote_keygen::RemoteLobbyHandle::build_bridge();
        let handle = lobby_client
            .run(self.client.clone(), identity, Some(init_event), sink)
            .await?;
        Ok(self::remote_keygen::RemoteLobbyHandle::new(
            handle,
            keys,
            invite_link,
            self.client.clone(),
            bridge,
        ))
    }

    pub async fn join_remote_lobby(
        &self,
        identity: NostrIdentity,
        invite: LobbyInvite,
    ) -> Result<self::remote_keygen::RemoteLobbyHandle> {
        let keys = identity.keys()?;
        let invite_link = invite.keygen_link();
        let lobby_client = LobbyClient::new(invite);
        let (bridge, sink) = self::remote_keygen::RemoteLobbyHandle::build_bridge();
        let handle = lobby_client
            .run(self.client.clone(), identity, None, sink)
            .await?;
        Ok(self::remote_keygen::RemoteLobbyHandle::new(
            handle,
            keys,
            invite_link,
            self.client.clone(),
            bridge,
        ))
    }

    /// Opens a recovery lobby led by `identity`. Its invite link names the leader.
    pub async fn create_remote_recovery_lobby(
        &self,
        identity: NostrIdentity,
        key_name: String,
        purpose: KeyPurpose,
        threshold_hint: Option<u16>,
    ) -> Result<self::remote_recovery::RemoteRecoveryLobbyHandle> {
        use self::remote_recovery::{RecoveryBridge, RemoteRecoveryLobbyHandle};
        use frostsnap_nostr::recovery::{RecoveryChannelMetadata, RecoveryLobbyClient};

        let metadata = RecoveryChannelMetadata {
            key_name,
            purpose,
            threshold_hint,
        };
        let client =
            RecoveryLobbyClient::new(new_lobby_invite(&identity.keys()?)).with_metadata(metadata);
        let invite_link = client.invite_link();
        let init_event = client.build_creation_event(&identity).await?;
        let bridge = RecoveryBridge::new();
        let sink = bridge.sink();
        let inner = client
            .run(self.client.clone(), identity, Some(init_event), sink)
            .await?;

        let broadcast = await_first_state(&bridge).await?;
        Ok(RemoteRecoveryLobbyHandle::from_bridge(
            inner,
            invite_link,
            self.client.clone(),
            broadcast,
            &bridge,
        ))
    }

    pub async fn join_remote_recovery_lobby(
        &self,
        identity: NostrIdentity,
        invite: LobbyInvite,
    ) -> Result<self::remote_recovery::RemoteRecoveryLobbyHandle> {
        use self::remote_recovery::{RecoveryBridge, RemoteRecoveryLobbyHandle};
        use frostsnap_nostr::recovery::RecoveryLobbyClient;

        let client = RecoveryLobbyClient::new(invite);
        let invite_link = client.invite_link();
        let bridge = RecoveryBridge::new();
        let sink = bridge.sink();
        let inner = client
            .run(self.client.clone(), identity, None, sink)
            .await?;

        let broadcast = await_first_state(&bridge).await?;
        Ok(RemoteRecoveryLobbyHandle::from_bridge(
            inner,
            invite_link,
            self.client.clone(),
            broadcast,
            &bridge,
        ))
    }
}

/// A fresh lobby invite with `host` as its host or leader.
fn new_lobby_invite(host: &Keys) -> LobbyInvite {
    LobbyInvite {
        secret: ChannelSecret::random(&mut rand::thread_rng()),
        host: host.public_key().into(),
    }
}

/// A shared wallet that an invite link points to, looked up but not saved.
#[frb(opaque)]
pub struct ChannelInvite {
    init_data: ChannelInitData,
}

/// Accepts a creation event only when it makes a valid invite for `channel_keys`.
fn invite_check(
    channel_keys: ChannelKeys,
) -> impl Fn(&nostr_sdk::Event) -> bool + Send + Sync + 'static {
    move |event| ChannelInvite::from_event(&channel_keys, event).is_ok()
}

/// Accepts only the creation event an invite link pins, and only when it makes a valid invite.
fn pinned_invite_check(
    channel_keys: ChannelKeys,
    pinned: nostr_sdk::EventId,
) -> impl Fn(&nostr_sdk::Event) -> bool + Send + Sync + 'static {
    let valid = invite_check(channel_keys);
    move |event| event.id == pinned && valid(event)
}

impl ChannelInvite {
    fn from_event(channel_keys: &ChannelKeys, event: &nostr_sdk::Event) -> Result<Self> {
        let init_data = frostsnap_nostr::channel_runner::decode_bincode::<ChannelInitData>(event)?;
        Self::new(channel_keys, init_data)
    }

    fn new(channel_keys: &ChannelKeys, init_data: ChannelInitData) -> Result<Self> {
        anyhow::ensure!(
            ChannelKeys::from_access_structure_id(&init_data.access_structure_id())
                == *channel_keys,
            "This link doesn't match the wallet it names."
        );
        let mut pubkeys = std::collections::BTreeSet::new();
        let mut indices = std::collections::BTreeSet::new();
        for participant in &init_data.participants {
            anyhow::ensure!(
                nostr_sdk::PublicKey::from_byte_array(participant.pubkey.0)
                    .xonly()
                    .is_ok(),
                "The wallet lists a member whose key isn't valid."
            );
            anyhow::ensure!(
                pubkeys.insert(participant.pubkey),
                "The wallet lists the same member twice."
            );
            for share_index in &participant.share_indices {
                let raw = u32::try_from(*share_index)
                    .map_err(|_| anyhow!("The wallet lists a share index that is too large."))?;
                anyhow::ensure!(raw > 0, "The wallet lists a share index of zero.");
                anyhow::ensure!(
                    indices.insert(raw),
                    "The wallet gives the same share to two owners."
                );
            }
        }
        Ok(Self { init_data })
    }

    #[frb(sync)]
    pub fn key_name(&self) -> String {
        self.init_data.key_name.clone()
    }

    #[frb(sync)]
    pub fn purpose(&self) -> KeyPurpose {
        self.init_data.purpose
    }

    #[frb(sync)]
    pub fn threshold(&self) -> usize {
        self.init_data.root_shared_key.threshold()
    }

    #[frb(sync)]
    pub fn access_structure_ref(&self) -> AccessStructureRef {
        self.init_data.access_structure_ref()
    }

    /// Who the wallet's creator listed as owning which share.
    #[frb(sync)]
    pub fn participants(&self) -> Vec<ChannelParticipant> {
        self.init_data
            .participants
            .iter()
            .filter_map(|p| ChannelParticipant::try_from(p).ok())
            .collect()
    }

    /// Whether this app already has the wallet. Fails when it has a wallet with the same key
    /// but a different purpose, which a genuine invite never names.
    #[frb(sync)]
    pub fn already_saved(&self, coord: &super::coordinator::Coordinator) -> Result<bool> {
        let coordinator = coord.0.coordinator.lock().unwrap();
        match coordinator.get_frost_key(self.init_data.key_id()) {
            None => Ok(false),
            Some(key) if key.purpose == self.init_data.purpose => Ok(true),
            Some(_) => Err(anyhow!(
                "This invite names a wallet you already have, but for a different purpose."
            )),
        }
    }

    /// Saves the wallet as one this app watches, with none of our devices holding a share.
    ///
    /// A wallet this app already has is left exactly as it is. Its owner list may come from a
    /// keygen this app took part in, and an invite can't be trusted to change that list or to
    /// turn shared mode on. For a new wallet the invite's owners only fill gaps in the saved
    /// list, and shared mode is turned on.
    pub fn save(
        &self,
        coord: &super::coordinator::Coordinator,
        settings: &mut NostrSettings,
        encryption_key: SymmetricKey,
    ) -> Result<KeyId> {
        let init_data = &self.init_data;
        if self.already_saved(coord)? {
            return Ok(init_data.key_id());
        }
        let as_ref = {
            let mut coordinator = coord.0.coordinator.lock().unwrap();
            let mut db = coord.0.db.lock().unwrap();
            coordinator.staged_mutate(&mut *db, |coordinator| {
                Ok(coordinator.add_key_and_access_structure(
                    init_data.key_name.clone(),
                    init_data.root_shared_key.clone(),
                    init_data.purpose,
                    encryption_key,
                    &mut rand::thread_rng(),
                ))
            })?
        };
        coord.0.emit_key_state();
        settings.add_share_owners(as_ref.access_structure_id, self.participants())?;
        settings.set_coordination_ui_enabled(as_ref, true)?;
        Ok(as_ref.key_id)
    }
}

async fn await_first_state(
    bridge: &self::remote_recovery::RecoveryBridge,
) -> Result<BehaviorBroadcast<frostsnap_nostr::recovery::RecoveryLobbySnapshot>> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let notified = bridge.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if *bridge.cancelled_pre_state.lock().unwrap() {
                return Err(anyhow!(
                    "recovery channel malformed — metadata decode failed"
                ));
            }
            if let Some(bcast) = bridge.broadcast.lock().unwrap().as_ref().cloned() {
                return Ok(bcast);
            }
            notified.await;
        }
    })
    .await
    .map_err(|_| anyhow!("ChannelCreation didn't arrive within 30s"))?
}

// ============================================================================
// FRB mirrors & value helpers
// ============================================================================

pub use frostsnap_nostr::{NostrIdentity, Nsec};

#[frb(mirror(Nsec), non_opaque)]
pub struct _Nsec(pub String);

#[frb(external)]
impl Nsec {
    #[frb(sync)]
    pub fn generate() -> Self {}

    #[frb(sync)]
    pub fn parse(_s: String) -> Result<Self> {}
}

#[frb(mirror(NostrIdentity), non_opaque)]
pub enum _NostrIdentity {
    Imported {
        nsec: Nsec,
        cached_profile: NostrProfile,
    },
    Generated {
        nsec: Nsec,
        name: String,
        created_at: u64,
    },
}

/// Derive the public key from a `NostrIdentity`, failing closed if its `Nsec` is invalid.
#[frb(sync)]
pub fn identity_pubkey(identity: &NostrIdentity) -> Result<PublicKey> {
    identity
        .public_key()
        .map_err(|e| anyhow!("invalid identity secret key: {e}"))
}

#[frb(mirror(ChannelSecret))]
pub struct _ChannelSecret(pub [u8; 16]);

#[frb(external)]
impl ChannelSecret {
    #[frb(sync)]
    pub fn from_access_structure_id(_id: &AccessStructureId) -> Self {}
}

pub use frostsnap_nostr::{InviteLinkError, LobbyInvite, WalletInvite};

#[frb(mirror(LobbyInvite), non_opaque)]
pub struct _LobbyInvite {
    pub secret: ChannelSecret,
    /// The keygen host or the recovery leader.
    pub host: PublicKey,
}

#[frb(external)]
impl LobbyInvite {
    #[frb(sync)]
    pub fn keygen_link(&self) -> String {}

    #[frb(sync)]
    pub fn recovery_link(&self) -> String {}
}

#[frb(mirror(WalletInvite), non_opaque)]
pub struct _WalletInvite {
    pub secret: ChannelSecret,
    pub creation_event_id: EventId,
}

#[frb(external)]
impl WalletInvite {
    #[frb(sync)]
    pub fn link(&self) -> String {}
}

#[frb(mirror(InviteLinkError))]
pub enum _InviteLinkError {
    WrongPrefix,
    Legacy,
    BadHex,
    BadLength,
    NotAPoint,
}

/// Parses a `frostsnap://keygen/` link. Whitespace around the link is ignored.
#[frb(sync)]
pub fn parse_keygen_link(link: String) -> Result<LobbyInvite, InviteLinkError> {
    frostsnap_nostr::channel::parse_keygen_link(link.trim())
}

/// Parses a `frostsnap://recovery/` link. Whitespace around the link is ignored.
#[frb(sync)]
pub fn parse_recovery_link(link: String) -> Result<LobbyInvite, InviteLinkError> {
    frostsnap_nostr::channel::parse_recovery_link(link.trim())
}

/// Parses a `frostsnap://channel/` link. Whitespace around the link is ignored.
#[frb(sync)]
pub fn parse_frostsnap_link(link: String) -> Result<WalletInvite, InviteLinkError> {
    frostsnap_nostr::channel::parse_frostsnap_link(link.trim())
}

#[frb(
    mirror(PublicKey),
    non_opaque,
    non_hash,
    non_eq,
    dart_code = "
  @override
  int get hashCode => Object.hashAll(field0);

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      (other is PublicKey && _listEquals(field0, other.field0));

  static bool _listEquals(List<int> a, List<int> b) {
    if (a.length != b.length) return false;
    for (int i = 0; i < a.length; i++) {
      if (a[i] != b[i]) return false;
    }
    return true;
  }
"
)]
pub struct _PublicKey(pub [u8; 32]);

#[frb(external)]
impl PublicKey {
    #[frb(sync)]
    pub fn to_hex(&self) -> String {}

    #[frb(sync)]
    pub fn to_npub(&self) -> String {}
}

#[frb(
    mirror(EventId),
    non_opaque,
    non_hash,
    non_eq,
    dart_code = "
  @override
  int get hashCode => Object.hashAll(field0);

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      (other is EventId && _listEquals(field0, other.field0));

  static bool _listEquals(List<int> a, List<int> b) {
    if (a.length != b.length) return false;
    for (int i = 0; i < a.length; i++) {
      if (a[i] != b[i]) return false;
    }
    return true;
  }
"
)]
pub struct _EventId(pub [u8; 32]);

#[frb(external)]
impl EventId {
    #[frb(sync)]
    pub fn to_hex(&self) -> String {}
}

#[frb(mirror(GroupMember), non_opaque)]
pub struct _GroupMember {
    pub pubkey: PublicKey,
    pub profile: Option<NostrProfile>,
}

#[frb(mirror(ConnectionState), non_opaque)]
pub enum _ConnectionState {
    Connecting,
    Connected,
    Disconnected { reason: Option<String> },
}

#[frb(mirror(ObservationKind), non_opaque)]
pub enum _ObservationKind {
    Mempool,
    Confirmed,
}

#[frb(mirror(ConfirmedSubsetEntry), non_opaque)]
pub struct _ConfirmedSubsetEntry {
    pub event_id: EventId,
    pub author: PublicKey,
    pub timestamp: u64,
    pub binonces: Vec<ParticipantBinonces>,
}

#[frb(mirror(SigningEvent), non_opaque)]
pub enum _SigningEvent {
    Request {
        event_id: EventId,
        author: PublicKey,
        sign_task: WireSignTask,
        message: String,
        timestamp: u64,
    },
    Offer {
        event_id: EventId,
        author: PublicKey,
        request_id: EventId,
        binonces: Vec<ParticipantBinonces>,
        timestamp: u64,
    },
    RoundConfirmed {
        request_id: EventId,
        subset: Vec<ConfirmedSubsetEntry>,
        session_id: SignSessionId,
        sign_task: WireSignTask,
        randomness: RemoteSignRandomness,
        timestamp: u64,
    },
    RoundPending {
        request_id: EventId,
        observed: Vec<EventId>,
        threshold: usize,
        timestamp: u64,
    },
    Partial {
        event_id: EventId,
        author: PublicKey,
        request_id: EventId,
        offer_subset: Vec<EventId>,
        session_id: SignSessionId,
        signature_shares: ParticipantSignatureShares,
        timestamp: u64,
    },
    Cancel {
        event_id: EventId,
        author: PublicKey,
        request_id: EventId,
        timestamp: u64,
    },
    Rejected {
        event_id: EventId,
        author: PublicKey,
        timestamp: u64,
        reason: String,
    },
}

#[frb(mirror(ChannelEvent), non_opaque)]
pub enum _ChannelEvent {
    ChatMessage {
        message_id: EventId,
        author: PublicKey,
        content: String,
        timestamp: u64,
        reply_to: Option<EventId>,
        pending: bool,
    },
    MessageSent {
        message_id: EventId,
    },
    MessageSendFailed {
        message_id: EventId,
        reason: String,
    },
    ReceiveAddress {
        message_id: EventId,
        author: PublicKey,
        timestamp: u64,
        pending: bool,
        derivation_index: u32,
        memo: String,
    },
    ReceiveAddressSendFailed {
        message_id: EventId,
        reason: String,
    },
    TxObservation {
        txid: String,
        kind: ObservationKind,
        timestamp: u64,
        address_reveal_event: Option<EventId>,
        signing_start_event: Option<EventId>,
    },
    ConnectionState(ConnectionState),
    GroupMetadata {
        members: Vec<GroupMember>,
    },
    Signing {
        event: SigningEvent,
        pending: bool,
    },
    Error {
        event_id: EventId,
        author: PublicKey,
        timestamp: u64,
        reason: String,
    },
    ChannelState {
        creation_event_id: EventId,
        participants: Vec<ChannelParticipant>,
    },
}

#[frb(mirror(ChannelParticipant), non_opaque)]
pub struct _ChannelParticipant {
    pub pubkey: PublicKey,
    pub share_indices: Vec<u32>,
}

/// Compute key-scoped UI `SigningDetails` for a sign task.
#[frb(sync)]
pub fn signing_details(sign_task: &WireSignTask, master_appkey: MasterAppkey) -> SigningDetails {
    signing_details_for_key(sign_task, master_appkey)
}

/// Extract share indices from borrowed `ParticipantBinonces` handles (#640),
/// failing closed on out-of-range share indices instead of panicking.
#[frb(sync)]
pub fn offer_share_indices(binonces: Vec<RustAutoOpaque<ParticipantBinonces>>) -> Result<Vec<u32>> {
    binonces
        .iter()
        .map(|b| {
            let share_index = b.blocking_read().share_index;
            let raw = u32::try_from(share_index)
                .map_err(|_| anyhow!("share index in offer exceeds u32 range"))?;
            anyhow::ensure!(raw > 0, "share index in offer must be non-zero");
            Ok(raw)
        })
        .collect()
}

/// Extract the `u32` share index from a borrowed `ParticipantSignatureShares`
/// handle so multi-device coordinators can key partial signatures per share.
#[frb(sync)]
pub fn partial_share_index(shares: &ParticipantSignatureShares) -> Result<u32> {
    let raw = u32::try_from(shares.share_index)
        .map_err(|_| anyhow!("share index in partial exceeds u32 range"))?;
    anyhow::ensure!(raw > 0, "share index in partial must be non-zero");
    Ok(raw)
}

/// Opaque bundle of round data needed to combine signatures and build a signed
/// Bitcoin transaction without re-querying coordinator state.
#[frb(opaque)]
#[derive(Debug, Clone)]
pub struct SealedSigningData {
    pub(crate) request_id: EventId,
    pub(crate) sign_task: WireSignTask,
    pub(crate) binonces: Vec<ParticipantBinonces>,
    pub(crate) randomness: RemoteSignRandomness,
    pub(crate) key_context: KeyContext,
}

impl SealedSigningData {
    #[frb(sync)]
    pub fn request_id(&self) -> EventId {
        self.request_id
    }

    #[frb(sync)]
    pub fn sign_task(&self) -> WireSignTask {
        self.sign_task.clone()
    }

    #[frb(sync)]
    pub fn access_structure_ref(&self) -> AccessStructureRef {
        self.key_context.access_structure_ref()
    }

    #[frb(sync)]
    pub fn binonces(&self) -> Vec<ParticipantBinonces> {
        self.binonces.clone()
    }

    #[frb(sync)]
    pub fn randomness(&self) -> RemoteSignRandomness {
        self.randomness
    }

    /// Extract the distinct `u32` share indices committed in this confirmed round.
    #[frb(sync)]
    pub fn signer_share_indices(&self) -> Result<Vec<u32>> {
        self.binonces
            .iter()
            .map(|b| {
                let raw = u32::try_from(b.share_index)
                    .map_err(|_| anyhow!("share index in sealed round exceeds u32 range"))?;
                anyhow::ensure!(raw > 0, "share index in sealed round must be non-zero");
                Ok(raw)
            })
            .collect()
    }

    /// Cryptographically verify a participant's partial signature share against
    /// this confirmed round's signing task, key context, aggregate nonces, and randomness.
    #[frb(sync)]
    pub fn verify_signature_shares(&self, shares: &ParticipantSignatureShares) -> bool {
        if !self
            .binonces
            .iter()
            .any(|b| b.share_index == shares.share_index)
        {
            return false;
        }
        frostsnap_core::coordinator::remote_signing::verify_signature_shares(
            &self.sign_task,
            &self.key_context,
            &self.binonces,
            &self.randomness,
            shares,
        )
    }

    #[frb(sync)]
    pub fn sign_session_id(&self) -> Result<SignSessionId> {
        validate_binonces(&self.binonces)?;
        Ok(frostsnap_core::message::GroupSignReq::from_binonces(
            self.sign_task.clone(),
            self.key_context.access_structure_id(),
            &self.binonces,
            &self.randomness,
        )?
        .session_id())
    }

    /// Return the key-scoped `UnsignedTx` if this round signs a Bitcoin transaction
    /// with at least one input belonging to this wallet key.
    #[frb(sync)]
    pub fn unsigned_tx(&self) -> Option<UnsignedTx> {
        match &self.sign_task {
            WireSignTask::BitcoinTransaction(template) => {
                UnsignedTx::new(template.clone(), self.key_context.master_appkey())
            }
            _ => None,
        }
    }

    #[frb(sync)]
    pub fn combine_signatures(
        &self,
        all_shares: Vec<RustAutoOpaque<ParticipantSignatureShares>>,
    ) -> Result<Vec<EncodedSignature>> {
        validate_binonces(&self.binonces)?;
        let guards: Vec<_> = all_shares
            .iter()
            .map(|s: &RustAutoOpaque<ParticipantSignatureShares>| s.blocking_read())
            .collect();
        let share_refs: Vec<&ParticipantSignatureShares> = guards.iter().map(|g| &**g).collect();
        Ok(frostsnap_core::coordinator::signing::combine_signatures(
            self.sign_task.clone(),
            &self.key_context,
            &self.binonces,
            &self.randomness,
            &share_refs,
        )?)
    }

    /// Combine participant shares and witness them directly onto the scoped
    /// Bitcoin transaction ready for `SuperWallet::broadcast_tx`.
    #[frb(sync)]
    pub fn combine_signed_tx(
        &self,
        all_shares: Vec<RustAutoOpaque<ParticipantSignatureShares>>,
    ) -> Result<RTransaction> {
        let unsigned_tx = self
            .unsigned_tx()
            .ok_or_else(|| anyhow!("round is not signing a Bitcoin transaction for this wallet"))?;
        let signatures = self.combine_signatures(all_shares)?;
        unsigned_tx.with_signatures(signatures)
    }
}

#[frb(mirror(NostrProfile), non_opaque)]
pub struct _NostrProfile {
    pub pubkey: Option<PublicKey>,
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub about: Option<String>,
    pub picture: Option<String>,
    pub banner: Option<String>,
    pub nip05: Option<String>,
    pub website: Option<String>,
}

/// Default relay URLs used when no custom relays are configured in Advanced Settings.
#[frb(sync)]
pub fn default_relay_urls() -> Vec<String> {
    vec![
        "wss://relay.damus.io".to_string(),
        "wss://nos.lol".to_string(),
        "wss://relay.primal.net".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use frostsnap_core::schnorr_fun::binonce;
    use frostsnap_core::schnorr_fun::frost::ShareIndex;
    use frostsnap_core::schnorr_fun::fun::{KeyPair, Point, Scalar};
    use std::num::NonZeroU32;

    fn fixed_point(byte: u8) -> Point {
        let mut bytes = [0u8; 32];
        bytes[31] = byte;
        let scalar = Scalar::from_bytes(bytes).unwrap().non_zero().unwrap();
        KeyPair::new(scalar).public_key()
    }

    #[test]
    fn offer_share_indices_borrows_and_rejects_overflow() {
        let valid = RustAutoOpaque::new(ParticipantBinonces {
            share_index: ShareIndex::from(NonZeroU32::new(7).unwrap()),
            binonces: vec![binonce::Nonce([fixed_point(1), fixed_point(2)])],
        });
        assert_eq!(offer_share_indices(vec![valid]).unwrap(), vec![7]);

        let mut big = [0u8; 32];
        big[0] = 1;
        let oversized = Scalar::from_bytes(big).unwrap().non_zero().unwrap();
        let bad = RustAutoOpaque::new(ParticipantBinonces {
            share_index: oversized,
            binonces: vec![binonce::Nonce([fixed_point(3), fixed_point(4)])],
        });
        assert!(offer_share_indices(vec![bad]).is_err());
    }

    #[test]
    fn identity_pubkey_fails_closed_on_malformed_nsec() {
        let bad = NostrIdentity::Generated {
            nsec: Nsec("not-a-valid-nsec".into()),
            name: "Alice".into(),
            created_at: 1,
        };
        assert!(identity_pubkey(&bad).is_err());
    }

    #[test]
    fn ensure_generated_identity_is_idempotent() {
        let tmp = std::env::temp_dir().join(format!(
            "frostsnap-nostr-settings-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let db = Arc::new(Mutex::new(SqliteConnection::open_in_memory().unwrap()));
        let mut settings = NostrSettings::new(db, tmp.clone());

        assert!(!settings.has_identity());
        let first = settings
            .ensure_generated_identity(Some("  Alice  ".into()))
            .unwrap();
        let first_pk = identity_pubkey(&first).unwrap();
        assert!(settings.has_identity());
        assert_eq!(settings.current(), Some(first_pk));

        let second = settings
            .ensure_generated_identity(Some("Bob".into()))
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(settings.current(), Some(first_pk));

        settings
            .update_generated_display_name("Alice Updated".into())
            .unwrap();
        assert_eq!(settings.current(), Some(first_pk));
        match settings.current_identity().unwrap() {
            NostrIdentity::Generated { name, .. } => assert_eq!(name, "Alice Updated"),
            other => panic!("expected Generated identity, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn validate_binonces_rejects_empty_mismatched_and_duplicate() {
        let p1 = ParticipantBinonces {
            share_index: ShareIndex::from(NonZeroU32::new(1).unwrap()),
            binonces: vec![binonce::Nonce([fixed_point(1), fixed_point(2)])],
        };
        let p2_empty = ParticipantBinonces {
            share_index: ShareIndex::from(NonZeroU32::new(2).unwrap()),
            binonces: vec![],
        };
        let p1_dup = p1.clone();

        assert!(validate_binonces(&[]).is_err());
        assert!(validate_binonces(std::slice::from_ref(&p2_empty)).is_err());
        assert!(validate_binonces(&[p1.clone(), p2_empty]).is_err());
        assert!(validate_binonces(&[p1.clone(), p1_dup]).is_err());
        assert!(validate_binonces(&[p1]).is_ok());
    }

    fn settings_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "frostsnap-nostr-settings-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn working_settings() -> (NostrSettings, Arc<Mutex<SqliteConnection>>) {
        let db = Arc::new(Mutex::new(SqliteConnection::open_in_memory().unwrap()));
        let settings = NostrSettings::new(db.clone(), settings_dir());
        assert_eq!(settings.config_error(), None);
        (settings, db)
    }

    fn reload(db: &Arc<Mutex<SqliteConnection>>) -> NostrSettingsState {
        let mut conn = db.lock().unwrap();
        <NostrSettingsState as frostsnap_coordinator::persist::Persist<_>>::load(&mut conn, ())
            .unwrap()
    }

    fn fail_inserts_into(db: &Arc<Mutex<SqliteConnection>>, table: &str) {
        db.lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_write BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;"
            ))
            .unwrap();
    }

    fn allow_writes(db: &Arc<Mutex<SqliteConnection>>) {
        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_write")
            .unwrap();
    }

    #[test]
    fn settings_that_fail_to_load_turn_remote_off_and_keep_the_app_running() {
        let db = Arc::new(Mutex::new(SqliteConnection::open_in_memory().unwrap()));
        db.lock()
            .unwrap()
            .execute_batch("CREATE TABLE nostr_share_owners (wrong_column TEXT)")
            .unwrap();

        let mut settings = NostrSettings::new(db, settings_dir());

        assert!(settings
            .config_error()
            .is_some_and(|e| e.contains("Remote features are off")));
        assert!(settings.ensure_generated_identity(None).is_err());
    }

    #[test]
    fn a_relay_cache_that_fails_to_open_turns_remote_off_and_keeps_the_app_running() {
        let db = Arc::new(Mutex::new(SqliteConnection::open_in_memory().unwrap()));

        let mut settings = NostrSettings::new_with_cache(db, &settings_dir(), |dir| {
            Err(anyhow!(
                "failed to open the relay cache at {}",
                dir.display()
            ))
        });

        assert!(settings
            .config_error()
            .is_some_and(|e| e.contains("Remote features are off")));
        assert!(settings.ensure_generated_identity(None).is_err());
    }

    #[test]
    fn a_failed_identity_write_is_written_on_the_retry() {
        let (mut settings, db) = working_settings();
        fail_inserts_into(&db, "nostr_settings");
        assert!(settings.ensure_generated_identity(None).is_err());
        assert!(
            settings.current_identity().is_none(),
            "memory must match disk"
        );

        allow_writes(&db);
        let identity = settings.ensure_generated_identity(None).unwrap();
        assert_eq!(reload(&db).identity, Some(identity));
    }

    #[test]
    fn a_failed_share_owner_write_is_written_on_the_retry() {
        let (mut settings, db) = working_settings();
        let asid = AccessStructureId([7; 32]);
        let owners = vec![ChannelParticipant {
            pubkey: PublicKey([1; 32]),
            share_indices: vec![1],
        }];
        fail_inserts_into(&db, "nostr_share_owners");
        assert!(settings.set_share_owners(asid, owners.clone()).is_err());
        assert!(settings.share_owners(asid).is_empty());

        allow_writes(&db);
        settings.set_share_owners(asid, owners).unwrap();
        assert_eq!(
            reload(&db).share_owners.get(&asid),
            Some(&vec![(PublicKey([1; 32]), vec![1])])
        );
    }

    fn invite_data(member: PublicKey, secret: u32) -> ChannelInitData {
        use frostsnap_core::schnorr_fun::frost::SharedKey;
        use frostsnap_core::schnorr_fun::fun::{g, marker::*, G};
        let coeff = |n: u32| {
            let s = Scalar::<Public, NonZero>::from(NonZeroU32::new(n).unwrap());
            g!(s * G).normalize().mark_zero()
        };
        ChannelInitData {
            key_name: "shared".into(),
            purpose: KeyPurpose::Test,
            root_shared_key: SharedKey::from_poly(vec![coeff(secret), coeff(7)])
                .non_zero()
                .unwrap(),
            participants: vec![frostsnap_nostr::ParticipantShares {
                pubkey: member,
                share_indices: vec![ShareIndex::from(NonZeroU32::new(1).unwrap())],
            }],
        }
    }

    /// The invite lookup skips creation events that don't make a valid invite, so a junk or
    /// wrong-key event can't stand in for the real wallet.
    #[test]
    fn invite_lookup_only_accepts_valid_creation_events() {
        let member: PublicKey = Keys::generate().public_key().into();
        let data = invite_data(member, 5);
        let keys = ChannelKeys::from_access_structure_id(&data.access_structure_id());
        let check = invite_check(keys.clone());

        assert!(check(&data.to_channel_creation_event().unwrap()));

        let ephemeral = Keys::generate();
        let junk = nostr_sdk::EventBuilder::new(nostr_sdk::Kind::ChannelCreation, "junk")
            .build(ephemeral.public_key())
            .sign_with_keys(&ephemeral)
            .unwrap();
        assert!(!check(&junk));

        let other_wallet = invite_data(member, 6);
        assert!(!check(&other_wallet.to_channel_creation_event().unwrap()));

        let mut bad_member = invite_data(member, 5);
        bad_member.participants[0].pubkey = PublicKey([0xff; 32]);
        assert!(!check(&bad_member.to_channel_creation_event().unwrap()));
    }

    /// A forged creation event for the same wallet, even a valid one, can't stand in for the one
    /// the link pins.
    #[test]
    fn invite_lookup_accepts_only_the_pinned_creation_event() {
        let alice: PublicKey = Keys::generate().public_key().into();
        let mallory: PublicKey = Keys::generate().public_key().into();
        let genuine = invite_data(alice, 5);
        let keys = ChannelKeys::from_access_structure_id(&genuine.access_structure_id());
        let genuine_event = genuine.to_channel_creation_event().unwrap();
        let mut forged = invite_data(alice, 5);
        forged.participants[0].pubkey = mallory;
        let forged_event = forged.to_channel_creation_event().unwrap();

        let check = pinned_invite_check(keys.clone(), genuine_event.id);
        assert!(check(&genuine_event));
        assert!(!check(&forged_event));
        assert!(invite_check(keys)(&forged_event));
    }

    #[test]
    fn channel_invite_rejects_duplicate_indices_and_pubkeys() {
        let alice: PublicKey = Keys::generate().public_key().into();
        let bob: PublicKey = Keys::generate().public_key().into();
        let base = invite_data(alice, 5);
        let keys = ChannelKeys::from_access_structure_id(&base.access_structure_id());
        let share = |n: u32| ShareIndex::from(NonZeroU32::new(n).unwrap());

        let mut two_owners_one_share = base.clone();
        two_owners_one_share
            .participants
            .push(frostsnap_nostr::ParticipantShares {
                pubkey: bob,
                share_indices: vec![share(1)],
            });
        assert!(ChannelInvite::new(&keys, two_owners_one_share).is_err());

        let mut same_member_twice = base.clone();
        same_member_twice
            .participants
            .push(frostsnap_nostr::ParticipantShares {
                pubkey: alice,
                share_indices: vec![share(2)],
            });
        assert!(ChannelInvite::new(&keys, same_member_twice).is_err());

        let mut one_member_one_share_twice = base.clone();
        one_member_one_share_twice.participants[0]
            .share_indices
            .push(share(1));
        assert!(ChannelInvite::new(&keys, one_member_one_share_twice).is_err());

        let mut distinct = base;
        distinct
            .participants
            .push(frostsnap_nostr::ParticipantShares {
                pubkey: bob,
                share_indices: vec![share(2)],
            });
        assert!(ChannelInvite::new(&keys, distinct).is_ok());
    }

    /// An invite for a wallet this app already has must not change the wallet's owner list or
    /// turn shared mode back on, since anyone can backdate a creation event for the wallet.
    #[test]
    fn an_invite_for_a_saved_wallet_changes_nothing() {
        let coord = crate::api::coordinator::Coordinator(
            (*crate::coordinator::test::ffi_coordinator()).clone(),
        );
        let (mut settings, _db) = working_settings();
        let alice: PublicKey = Keys::generate().public_key().into();
        let bob: PublicKey = Keys::generate().public_key().into();
        let mallory: PublicKey = Keys::generate().public_key().into();
        let genuine = invite_data(alice, 13);
        let keys = ChannelKeys::from_access_structure_id(&genuine.access_structure_id());
        let genuine = ChannelInvite::new(&keys, genuine).unwrap();
        let key = SymmetricKey([9; 32]);

        let key_id = genuine.save(&coord, &mut settings, key).unwrap();
        let as_ref = genuine.access_structure_ref();
        assert!(settings.is_coordination_ui_enabled(as_ref.access_structure_id));
        let keygen_owners = vec![
            ChannelParticipant {
                pubkey: alice,
                share_indices: vec![1],
            },
            ChannelParticipant {
                pubkey: bob,
                share_indices: vec![2],
            },
        ];
        settings
            .set_share_owners(as_ref.access_structure_id, keygen_owners)
            .unwrap();
        settings.set_coordination_ui_enabled(as_ref, false).unwrap();
        let owners_before = settings.share_owners(as_ref.access_structure_id);

        let mut forged = invite_data(mallory, 13);
        forged.participants[0]
            .share_indices
            .push(ShareIndex::from(NonZeroU32::new(2).unwrap()));
        let forged = ChannelInvite::new(&keys, forged).unwrap();
        assert!(forged.already_saved(&coord).unwrap());
        assert_eq!(forged.save(&coord, &mut settings, key).unwrap(), key_id);

        let owners_after = settings.share_owners(as_ref.access_structure_id);
        assert_eq!(
            owners_after
                .iter()
                .map(|o| (o.pubkey, o.share_indices.clone()))
                .collect::<Vec<_>>(),
            owners_before
                .iter()
                .map(|o| (o.pubkey, o.share_indices.clone()))
                .collect::<Vec<_>>()
        );
        assert!(!settings.is_coordination_ui_enabled(as_ref.access_structure_id));
    }
}
