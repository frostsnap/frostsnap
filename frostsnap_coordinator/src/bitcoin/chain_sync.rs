//! We keep chain at arms length from the rest of the code by only communicating through channels.
use anyhow::{anyhow, Result};
pub use bdk_chain::spk_client::SyncRequest;
use bdk_chain::{
    bitcoin::{self, BlockHash},
    spk_client::{self},
    CheckPoint, ConfirmationBlockTime,
};
use bdk_electrum_streaming::{
    electrum_streaming_client::request, AsyncState, Cache, DerivedSpkTracker, ReqCoord, Update,
};
use frostsnap_core::MasterAppkey;
use futures::{channel::mpsc, executor::block_on_stream, stream::FuturesUnordered};
use std::{collections::BTreeMap, fmt::Debug, ops::Deref, sync};
use tokio::sync::watch;
use tracing::{event, Level};

use crate::persist::Persisted;
use crate::settings::ElectrumEnabled;
use crate::Sink;

use super::{
    conn_loop::{self, ConnLoop},
    descriptor_for_account_keychain,
    status_tracker::SharedStatus,
    tofu::{
        connection::{Conn, ServerRefused},
        trusted_certs::{TrustStore, TrustedCertificates},
        verifier::{TofuError, UntrustedCertificate},
    },
    wallet::{CoordSuperWallet, KeychainId},
};

/// Scripts past a keychain's frontier that we subscribe to on the server.
///
/// Slop for activity the frontier doesn't know about yet: another device on the key, a restored
/// wallet, an externally built PSBT paying one of our addresses. The tracker also extends this past
/// any index it sees activity on, so it crawls.
///
/// Kept small on purpose, and deliberately NOT the indexer's [`LOOKAHEAD`]: every script here is
/// one we hand to the server, which costs a subscription, per-block work for every client on it,
/// and a larger fingerprint of our wallet. Finding stranded change is the indexer's job precisely
/// because it can look far without telling anyone.
///
/// [`LOOKAHEAD`]: super::wallet::LOOKAHEAD
const SUBSCRIPTION_LOOKAHEAD: u32 = 50;
const BROADCAST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A broadcast that may have reached the server but got no answer: the server took longer than
/// `BROADCAST_TIMEOUT`, or the connection failed once it was open. The server may still relay
/// the transaction. It is the context of the error that ended the wait, so `{:#}` shows both.
#[derive(Debug)]
pub struct BroadcastUnanswered {
    pub url: String,
}

impl std::fmt::Display for BroadcastUnanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} did not answer the broadcast", self.url)
    }
}

impl std::error::Error for BroadcastUnanswered {}

pub const SUPPORTED_NETWORKS: [bitcoin::Network; 4] = {
    use bitcoin::Network::*;
    [Bitcoin, Signet, Testnet, Regtest]
};

pub type SyncResponse = spk_client::SyncResponse<ConfirmationBlockTime>;
pub type KeychainClient = bdk_electrum_streaming::AsyncClient<KeychainId>;
pub type KeychainClientReceiver = bdk_electrum_streaming::AsyncReceiver<KeychainId>;

/// Result of a connection attempt
#[derive(Debug, Clone)]
pub enum ConnectionResult {
    Success,
    CertificatePromptNeeded(UntrustedCertificate),
    Failed(String),
}

/// The servers the settings choose and whether to use them.
#[derive(Clone, Debug)]
pub struct ElectrumConfig {
    pub enabled: ElectrumEnabled,
    pub primary: String,
    pub backup: String,
}

/// Everything the connection loop acts on. It is the loop's only input, so every change of mind
/// is a write here.
#[derive(Clone, Debug)]
pub(super) struct Desired {
    pub(super) config: ElectrumConfig,
    /// Connections are lazy: nothing is opened until the wallet first needs the chain.
    pub(super) started: bool,
    pub(super) reconnect: ReconnectRequest,
}

/// A request to drop the current session and connect again. A level value rather than an event,
/// so that it can travel in the watch: the loop acts on each new `generation` once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReconnectRequest {
    pub(super) generation: u64,
    /// `Some` to try that server first (`true` = backup); `None` keeps the loop's own order.
    pub(super) prefer_backup: Option<bool>,
}

impl Desired {
    pub(super) fn new(config: ElectrumConfig) -> Self {
        Self {
            config,
            started: false,
            reconnect: ReconnectRequest::default(),
        }
    }

    pub(super) fn should_connect(&self) -> bool {
        self.started && self.config.enabled != ElectrumEnabled::None
    }
}

/// Opaque API to the chain
#[derive(Clone)]
pub struct ChainClient {
    client: KeychainClient,
    genesis_hash: BlockHash,
    desired: watch::Sender<Desired>,
    status: SharedStatus,
    trust: TrustStore,
}

impl ChainClient {
    pub fn new(
        genesis_hash: BlockHash,
        config: ElectrumConfig,
        trusted_certificates: Persisted<TrustedCertificates>,
    ) -> (Self, ConnectionHandler) {
        let (client, client_recv) = KeychainClient::new();
        let (desired, desired_rx) = watch::channel(Desired::new(config));
        let status = SharedStatus::new(desired_rx.clone());
        let trust = TrustStore::new(trusted_certificates);
        (
            Self {
                client: client.clone(),
                genesis_hash,
                desired,
                status: status.clone(),
                trust: trust.clone(),
            },
            ConnectionHandler {
                client,
                client_recv,
                cache: Cache::default(),
                genesis_hash,
                desired: desired_rx,
                status,
                trust,
            },
        )
    }

    /// Check that `url` is an electrum server on our network, without touching the live
    /// connection. Takes at most the connect timeout, whatever the connection is doing.
    pub fn probe_electrum_server(&self, url: &str) -> Result<ConnectionResult> {
        let certificates = self.trust.snapshot();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let probe = Conn::new(
            self.genesis_hash,
            url,
            conn_loop::CONNECT_TIMEOUT,
            &certificates,
        );
        Ok(match rt.block_on(probe) {
            Ok(_conn) => ConnectionResult::Success,
            Err(TofuError::NotTrusted(cert)) => {
                tracing::info!("Certificate not trusted for {}: {}", url, cert.fingerprint);
                ConnectionResult::CertificatePromptNeeded(*cert)
            }
            Err(err @ TofuError::Other(_)) => {
                let err = conn_loop::connection_error_message(&err);
                tracing::error!("Failed to connect to {}: {}", url, err);
                ConnectionResult::Failed(err)
            }
        })
    }

    /// Track `keychain` through `next_index` plus lookahead. Re-calling with a larger
    /// `next_index` widens the live subscription window in place (bdk_electrum_streaming
    /// >= 0.5.3); a smaller one never narrows it.
    ///
    /// `expected_spk_txids` are added to the `(spk, txid)` pairs the chain source expects under
    /// this keychain, whatever `next_index` is. Only expected txids can be reported as evicted.
    pub fn monitor_keychain(
        &self,
        keychain: KeychainId,
        next_index: u32,
        expected_spk_txids: Vec<(bitcoin::ScriptBuf, bitcoin::Txid)>,
    ) {
        self.start();
        let descriptor = descriptor_for_account_keychain(
            keychain,
            // this does not matter
            bitcoin::NetworkKind::Main,
        );
        self.client
            .track_descriptor(keychain, descriptor, next_index, expected_spk_txids)
            .expect("must track keychain");
    }

    /// Send `transaction` to the server a session is live on, over a connection of its own.
    /// Fails at once when there is no live session, and within `BROADCAST_TIMEOUT` of
    /// connecting otherwise: a broadcast is never queued to go out later. A server that received
    /// the transaction before the failure may still relay it, so every failure once connected,
    /// except the server's refusal, is a [`BroadcastUnanswered`].
    pub fn broadcast(&self, transaction: bitcoin::Transaction) -> Result<bitcoin::Txid> {
        self.start();
        let txid = transaction.compute_txid();
        event!(Level::DEBUG, "Broadcasting: {}", txid);
        self.broadcast_on_its_own_connection(transaction)
            .inspect_err(|err| {
                tracing::error!(
                    txid = txid.to_string(),
                    error = format!("{err:#}"),
                    "Failed to broadcast tx"
                )
            })
            .inspect(|txid| tracing::info!(txid = txid.to_string(), "Successfully broadcasted tx"))
    }

    fn broadcast_on_its_own_connection(
        &self,
        transaction: bitcoin::Transaction,
    ) -> Result<bitcoin::Txid> {
        let url = self
            .status
            .connected_url()
            .ok_or_else(|| anyhow!("not connected to an Electrum server"))?;
        let certificates = self.trust.snapshot();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let mut conn = Conn::new(
                self.genesis_hash,
                &url,
                conn_loop::CONNECT_TIMEOUT,
                &certificates,
            )
            .await
            .map_err(|err| anyhow!(conn_loop::connection_error_message(&err)))?;
            let unanswered = || BroadcastUnanswered { url: url.clone() };
            let request = conn.request(request::BroadcastTx(transaction));
            match tokio::time::timeout(BROADCAST_TIMEOUT, request).await {
                Ok(Ok(txid)) => Ok(txid),
                Ok(Err(err)) if err.downcast_ref::<ServerRefused>().is_some() => Err(err),
                Ok(Err(err)) => Err(err.context(unanswered())),
                Err(_) => {
                    Err(anyhow!("no answer within {BROADCAST_TIMEOUT:?}").context(unanswered()))
                }
            }
        })
    }

    pub fn estimate_fee(
        &self,
        target_blocks: impl IntoIterator<Item = usize>,
    ) -> Result<BTreeMap<usize, bitcoin::FeeRate>> {
        self.start();
        use futures::FutureExt;
        block_on_stream(
            target_blocks
                .into_iter()
                .map(|number| {
                    self.client
                        .send_request(request::EstimateFee { number })
                        .map(move |request_result| {
                            request_result
                                .map(|resp| resp.fee_rate.map(|fee_rate| (number, fee_rate)))
                                .transpose()
                        })
                })
                .collect::<FuturesUnordered<_>>(),
        )
        .flatten()
        .collect()
    }

    pub fn set_status_sink(&self, sink: Box<dyn Sink<ChainStatus>>) {
        self.status.set_sink(sink);
    }

    pub fn reconnect(&self) {
        self.request_reconnect(None);
    }

    pub fn trust_certificate(
        &self,
        db: &mut rusqlite::Connection,
        server_url: &str,
        certificate_der: Vec<u8>,
    ) -> Result<()> {
        self.trust.trust(db, server_url, certificate_der)
    }

    fn start(&self) {
        self.desired
            .send_if_modified(|d| !std::mem::replace(&mut d.started, true));
    }

    fn request_reconnect(&self, prefer_backup: Option<bool>) {
        self.desired.send_modify(|d| {
            d.reconnect = ReconnectRequest {
                generation: d.reconnect.generation.wrapping_add(1),
                prefer_backup,
            }
        });
    }

    fn modify_config(&self, change: impl FnOnce(&mut ElectrumConfig)) {
        self.desired.send_modify(|d| change(&mut d.config));
        self.status.refresh();
    }

    pub fn set_urls(&self, primary: String, backup: String) {
        self.modify_config(|c| {
            c.primary = primary;
            c.backup = backup;
        });
    }

    pub fn set_electrum_url(&self, url: String, is_backup: bool) {
        self.modify_config(|c| {
            if is_backup {
                c.backup = url;
            } else {
                c.primary = url;
            }
        });
    }

    pub fn set_enabled(&self, enabled: ElectrumEnabled) {
        self.modify_config(|c| c.enabled = enabled);
    }

    pub fn connect_to(&self, use_backup: bool) {
        self.start();
        self.desired.send_if_modified(|d| {
            if use_backup && d.config.enabled == ElectrumEnabled::PrimaryOnly {
                tracing::warn!("Cannot connect to backup server when only primary is enabled");
                return false;
            }
            d.reconnect = ReconnectRequest {
                generation: d.reconnect.generation.wrapping_add(1),
                prefer_backup: Some(use_backup),
            };
            true
        });
    }
}

pub const fn default_electrum_server(network: bitcoin::Network) -> &'static str {
    // a tooling bug means we need this
    #[allow(unreachable_patterns)]
    match network {
        bitcoin::Network::Bitcoin => "ssl://bitcoin-mainnet.blockstream.info:50002",
        // we're using the tcp:// version since ssl ain't working for some reason
        bitcoin::Network::Testnet => "tcp://electrum.blockstream.info:60001",
        bitcoin::Network::Testnet4 => "ssl://blackie.c3-soft.com:57010",
        bitcoin::Network::Regtest => "tcp://localhost:60401",
        // tcp:// because most public signet servers' SSL certs are rejected by rustls
        // (old X.509 versions), and mempool.space's signet electrum is currently unreliable.
        bitcoin::Network::Signet => "tcp://signet.musdomworks.com:50001",
        _ => panic!("Unknown network"),
    }
}

pub const fn default_backup_electrum_server(network: bitcoin::Network) -> &'static str {
    // a tooling bug means we need this
    #[allow(unreachable_patterns)]
    match network {
        bitcoin::Network::Bitcoin => "ssl://electrum.bitaroo.net:50002",
        bitcoin::Network::Testnet => "ssl://blockstream.info:993",
        bitcoin::Network::Testnet4 => "ssl://mempool.space:40002",
        // Standard fallback: backend is currently down, but it has a valid cert and is
        // expected to recover. The primary (musdom) is the signet server that works today.
        bitcoin::Network::Signet => "ssl://mempool.space:60602",
        bitcoin::Network::Regtest => "tcp://127.0.0.1:51001",
        _ => panic!("Unknown network"),
    }
}

pub struct ConnectionHandler {
    client: KeychainClient,
    client_recv: KeychainClientReceiver,
    cache: Cache,
    genesis_hash: BlockHash,
    desired: watch::Receiver<Desired>,
    status: SharedStatus,
    trust: TrustStore,
}

impl ConnectionHandler {
    /// The tracking messages the client has queued and nothing has consumed. Tests never run the
    /// handler, so this queue is where `monitor_keychain` ends up, and reading it needs no server.
    #[cfg(test)]
    pub(super) fn drain_tracked(
        &mut self,
    ) -> Vec<bdk_electrum_streaming::AsyncClientAction<KeychainId>> {
        let mut drained = vec![];
        while let Ok(action) = self.client_recv.try_recv() {
            drained.push(action);
        }
        drained
    }

    pub fn run<SW, F>(mut self, super_wallet: SW, update_action: F)
    where
        SW: Deref<Target = sync::Mutex<CoordSuperWallet>> + Clone + Send + 'static,
        F: FnMut(MasterAppkey, Vec<crate::bitcoin::wallet::Transaction>) + Send + 'static,
    {
        let chain_tip: CheckPoint;
        let network: bitcoin::Network;
        {
            let super_wallet = super_wallet.lock().expect("must lock");
            network = super_wallet.network;
            chain_tip = super_wallet.chain_tip();
            self.cache.tx_cache.txs.extend(super_wallet.tx_cache());
            self.cache
                .tx_cache
                .anchors
                .extend(super_wallet.anchor_cache());
        }

        tracing::info!("Running ConnectionHandler for {} network", network);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("cannot build tokio runtime");

        let (update_sender, update_recv) = mpsc::unbounded::<Update<KeychainId>>();

        let _wallet_updates_jh = rt.spawn_blocking({
            let super_wallet = super_wallet.clone();
            move || Self::handle_wallet_updates(super_wallet, update_recv, update_action)
        });

        rt.block_on(self.into_conn_loop(chain_tip, update_sender).run());
    }

    fn into_conn_loop(
        self,
        chain_tip: CheckPoint,
        update_sender: mpsc::UnboundedSender<Update<KeychainId>>,
    ) -> ConnLoop {
        ConnLoop {
            genesis_hash: self.genesis_hash,
            desired: self.desired,
            status: self.status,
            trust: self.trust,
            client: self.client,
            client_recv: self.client_recv,
            update_sender,
            electrum_state: AsyncState::<KeychainId>::new(
                ReqCoord::new(rand::random::<u32>()),
                self.cache,
                DerivedSpkTracker::new(SUBSCRIPTION_LOOKAHEAD),
                chain_tip,
            ),
        }
    }

    fn handle_wallet_updates<SW, F>(
        super_wallet: SW,
        update_recv: mpsc::UnboundedReceiver<Update<KeychainId>>,
        mut action: F,
    ) where
        SW: Deref<Target = sync::Mutex<CoordSuperWallet>> + Clone + Send + 'static,
        F: FnMut(MasterAppkey, Vec<crate::bitcoin::wallet::Transaction>) + Send,
    {
        for update in block_on_stream(update_recv) {
            let mut wallet = super_wallet.lock().unwrap();
            let changed = match wallet.apply_update(update) {
                Ok(changed) => changed,
                Err(err) => {
                    tracing::error!("Failed to apply wallet update: {}", err);
                    continue;
                }
            };
            if changed {
                // The update can't tell us whose txs changed: the chain source reports a spk's
                // activity and its txs in separate updates. bdk's changeset should say which
                // keychains it affected; until it does, we notify every wallet.
                for master_appkey in wallet.master_appkeys() {
                    let txs = wallet.list_transactions(master_appkey);
                    action(master_appkey, txs);
                }
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ChainStatus {
    pub primary_url: String,
    pub backup_url: String,
    pub on_backup: bool,
    pub state: ChainStatusState,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChainStatusState {
    /// No connection has been attempted yet
    Idle,
    Connecting,
    Connected,
    Disconnected,
}

#[cfg(test)]
mod test {
    use super::*;
    use bdk_electrum_streaming::electrum_streaming_client::ElectrumScriptHash;
    use frostsnap_core::schnorr_fun::fun::Point;
    use frostsnap_core::tweak::{BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn spk_hash_at(keychain: KeychainId, index: u32) -> ElectrumScriptHash {
        let spk = crate::bitcoin::peek_spk(
            keychain.0,
            BitcoinBip32Path {
                account_keychain: keychain.1,
                index: NormalIndex::new(index).unwrap(),
            },
        );
        ElectrumScriptHash::new(&spk)
    }

    /// Pins the upstream contract `monitor_keychain` rides on (bdk_electrum_streaming >= 0.5.3):
    /// re-inserting the SAME descriptor with a larger `next_index` widens the tracked window in
    /// place, and equal or smaller never narrows it. Before 0.5.3 an unchanged descriptor was an
    /// early return, so the window could not grow.
    #[test]
    fn re_tracking_a_descriptor_widens_and_never_narrows() {
        let master_appkey =
            MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let keychain = (master_appkey, BitcoinAccountKeychain::internal());
        let lookahead = 50;
        let descriptor = descriptor_for_account_keychain(keychain, bitcoin::NetworkKind::Main);

        let mut tracker = DerivedSpkTracker::new(lookahead);
        tracker.insert_descriptor(keychain, descriptor.clone(), 5, []);
        assert_eq!(
            tracker
                .indices_of_spk_hash(spk_hash_at(keychain, 900))
                .next(),
            None
        );

        let widened = tracker.insert_descriptor(keychain, descriptor.clone(), 901, []);
        assert!(
            !widened.is_empty(),
            "widening must hand back new hashes to subscribe"
        );
        assert_eq!(
            tracker
                .indices_of_spk_hash(spk_hash_at(keychain, 900))
                .next(),
            Some((keychain, 900)),
            "the matched index must be watched"
        );
        assert_eq!(
            tracker
                .indices_of_spk_hash(spk_hash_at(keychain, 901 + lookahead + 1))
                .next(),
            Some((keychain, 901 + lookahead + 1)),
            "lookahead extends past next_index"
        );
        assert_eq!(
            tracker
                .indices_of_spk_hash(spk_hash_at(keychain, 901 + lookahead + 2))
                .next(),
            None
        );

        assert!(
            tracker
                .insert_descriptor(keychain, descriptor, 5, [])
                .is_empty(),
            "a smaller next_index must be a no-op"
        );
        assert_eq!(
            tracker
                .indices_of_spk_hash(spk_hash_at(keychain, 900))
                .next(),
            Some((keychain, 900)),
            "the window must never narrow"
        );
    }

    struct StatusChannel(sync::Mutex<std::sync::mpsc::Sender<ChainStatus>>);

    impl Sink<ChainStatus> for StatusChannel {
        fn send(&self, state: ChainStatus) {
            let _ = self.0.lock().unwrap().send(state);
        }
    }

    /// Async test servers on their own runtime thread, stopped when dropped.
    struct Servers {
        stop: Option<futures::channel::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Servers {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn start_servers<T, Fut>(make: impl FnOnce() -> Fut + Send + 'static) -> (T, Servers)
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = T>,
    {
        let (made_tx, made_rx) = std::sync::mpsc::channel();
        let (stop, stopped) = futures::channel::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                made_tx.send(make().await).unwrap();
                let _ = stopped.await;
            })
        });
        let made = made_rx.recv().unwrap();
        (
            made,
            Servers {
                stop: Some(stop),
                thread: Some(thread),
            },
        )
    }

    struct LiveLoop {
        client: ChainClient,
        statuses: std::sync::mpsc::Receiver<ChainStatus>,
        thread: std::thread::JoinHandle<()>,
    }

    fn live_loop(enabled: ElectrumEnabled, primary: String, backup: String) -> LiveLoop {
        live_loop_after(enabled, primary, backup, |_| {})
    }

    fn live_loop_after(
        enabled: ElectrumEnabled,
        primary: String,
        backup: String,
        before_the_loop_runs: impl FnOnce(&ChainClient),
    ) -> LiveLoop {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        let certs =
            Persisted::<TrustedCertificates>::new(&mut db, bitcoin::Network::Signet).unwrap();
        let genesis = conn_loop::tests::signet_genesis();
        let (client, handler) = ChainClient::new(
            genesis,
            ElectrumConfig {
                enabled,
                primary,
                backup,
            },
            certs,
        );
        let (status_tx, statuses) = std::sync::mpsc::channel();
        client.set_status_sink(Box::new(StatusChannel(sync::Mutex::new(status_tx))));
        before_the_loop_runs(&client);
        let thread = std::thread::spawn(move || {
            let (update_sender, _update_recv) = mpsc::unbounded();
            let chain_tip = CheckPoint::new(bdk_chain::BlockId {
                height: 0,
                hash: genesis,
            });
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(handler.into_conn_loop(chain_tip, update_sender).run());
        });
        LiveLoop {
            client,
            statuses,
            thread,
        }
    }

    impl LiveLoop {
        fn wait_for(&self, within: Duration, what: &str, pred: impl Fn(&ChainStatus) -> bool) {
            let deadline = std::time::Instant::now() + within;
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                match self.statuses.recv_timeout(left) {
                    Ok(status) if pred(&status) => return,
                    Ok(_) => {}
                    Err(_) => panic!("status never became {what} within {within:?}"),
                }
            }
        }

        fn broadcast_within(&self, within: Duration) -> Result<bitcoin::Txid> {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn({
                let client = self.client.clone();
                move || {
                    let _ = tx.send(client.broadcast(bitcoin::Transaction {
                        version: bitcoin::transaction::Version::TWO,
                        lock_time: bitcoin::absolute::LockTime::ZERO,
                        input: vec![],
                        output: vec![],
                    }));
                }
            });
            rx.recv_timeout(within)
                .unwrap_or_else(|_| panic!("the broadcast was not answered within {within:?}"))
        }

        fn probe_within(&self, url: &str, within: Duration) -> ConnectionResult {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn({
                let client = self.client.clone();
                let url = url.to_string();
                move || {
                    let result = client.probe_electrum_server(&url);
                    let _ = tx.send(result);
                }
            });
            rx.recv_timeout(within)
                .unwrap_or_else(|_| panic!("the probe of {url} was not answered within {within:?}"))
                .unwrap()
        }
    }

    fn connected_to(url: &str, on_backup: bool) -> impl Fn(&ChainStatus) -> bool + '_ {
        move |s| {
            s.state == ChainStatusState::Connected
                && s.on_backup == on_backup
                && (if on_backup {
                    &s.backup_url
                } else {
                    &s.primary_url
                }) == url
        }
    }

    /// The v0.4.1 settings hang: with both configured servers unreachable, a server edit made in
    /// settings is answered and applied.
    #[test]
    fn server_edit_applies_while_every_server_is_failing() {
        let ((primary, backup, healthy), _servers) = start_servers(|| async {
            (
                conn_loop::tests::refused_url().await,
                conn_loop::tests::refused_url().await,
                conn_loop::tests::spawn_fake_signet_server().await,
            )
        });
        let live = live_loop(ElectrumEnabled::All, primary, backup);

        live.client.start();
        live.wait_for(Duration::from_secs(10), "Disconnected", |s| {
            s.state == ChainStatusState::Disconnected
        });

        let probe = live.probe_within(&healthy, Duration::from_secs(10));
        assert!(matches!(probe, ConnectionResult::Success), "{probe:?}");

        live.client.set_electrum_url(healthy.clone(), false);
        live.wait_for(
            conn_loop::RECONNECT_DELAY,
            "Connected to the edited server",
            connected_to(&healthy, false),
        );
    }

    /// The probe doesn't wait for the loop even mid-connect, where the loop is busy for up to
    /// two connect timeouts.
    #[test]
    fn probe_answers_while_the_loop_is_stuck_connecting() {
        let ((primary, backup, healthy), _servers) = start_servers(|| async {
            (
                conn_loop::tests::spawn_hanging_server().await,
                conn_loop::tests::spawn_hanging_server().await,
                conn_loop::tests::spawn_fake_signet_server().await,
            )
        });
        let live = live_loop(ElectrumEnabled::All, primary, backup);

        live.client.start();
        live.wait_for(Duration::from_secs(2), "Connecting", |s| {
            s.state == ChainStatusState::Connecting
        });

        let probe = live.probe_within(&healthy, conn_loop::CONNECT_TIMEOUT / 5);
        assert!(matches!(probe, ConnectionResult::Success), "{probe:?}");
    }

    #[test]
    fn choosing_the_backup_mid_connect_takes_effect_at_once() {
        let ((primary, backup), _servers) = start_servers(|| async {
            (
                conn_loop::tests::spawn_hanging_server().await,
                conn_loop::tests::spawn_fake_signet_server().await,
            )
        });
        let live = live_loop(ElectrumEnabled::All, primary, backup.clone());

        live.client.start();
        live.wait_for(Duration::from_secs(2), "Connecting to the primary", |s| {
            s.state == ChainStatusState::Connecting && !s.on_backup
        });

        live.client.connect_to(true);
        live.wait_for(
            conn_loop::CONNECT_TIMEOUT / 5,
            "Connected to the backup",
            connected_to(&backup, true),
        );
    }

    #[test]
    fn disabling_mid_connect_parks_at_once() {
        let ((primary, backup), _servers) = start_servers(|| async {
            (
                conn_loop::tests::spawn_hanging_server().await,
                conn_loop::tests::spawn_hanging_server().await,
            )
        });
        let live = live_loop(ElectrumEnabled::All, primary, backup);

        live.client.start();
        live.wait_for(Duration::from_secs(2), "Connecting", |s| {
            s.state == ChainStatusState::Connecting
        });

        live.client.set_enabled(ElectrumEnabled::None);
        live.wait_for(conn_loop::CONNECT_TIMEOUT / 5, "Idle", |s| {
            s.state == ChainStatusState::Idle
        });
    }

    #[test]
    fn opens_no_connection_before_start_or_while_disabled() {
        let ((url, accepted), _servers) =
            start_servers(conn_loop::tests::spawn_counting_signet_server);
        let live = live_loop(ElectrumEnabled::All, url.clone(), url.clone());

        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "connected before start");

        live.client.set_enabled(ElectrumEnabled::None);
        live.client.start();
        live.client.reconnect();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "connected while disabled"
        );

        live.client.set_enabled(ElectrumEnabled::All);
        live.wait_for(
            Duration::from_secs(2),
            "Connected once enabled",
            connected_to(&url, false),
        );
    }

    /// The #508 regression: changing the slot we are not on must not disturb the session.
    #[test]
    fn changing_the_other_slot_leaves_the_session_alone() {
        let (((primary, primary_accepted), backup, other_backup), _servers) =
            start_servers(|| async {
                (
                    conn_loop::tests::spawn_counting_signet_server().await,
                    conn_loop::tests::spawn_fake_signet_server().await,
                    conn_loop::tests::spawn_fake_signet_server().await,
                )
            });
        let live = live_loop(ElectrumEnabled::All, primary.clone(), backup);

        live.client.start();
        live.wait_for(
            Duration::from_secs(2),
            "Connected to the primary",
            connected_to(&primary, false),
        );
        let sessions = primary_accepted.load(Ordering::SeqCst);

        live.client.set_enabled(ElectrumEnabled::PrimaryOnly);
        live.client.set_electrum_url(other_backup.clone(), true);
        live.client.set_enabled(ElectrumEnabled::All);
        std::thread::sleep(Duration::from_millis(500));

        assert_eq!(primary_accepted.load(Ordering::SeqCst), sessions);
        let after: Vec<ChainStatus> = live.statuses.try_iter().collect();
        assert!(
            after.iter().all(|s| s.state == ChainStatusState::Connected),
            "{:?}",
            after.iter().map(|s| s.state).collect::<Vec<_>>()
        );
        assert_eq!(
            after.last().map(|s| s.backup_url.as_str()),
            Some(other_backup.as_str())
        );
    }

    #[test]
    fn reconnect_replaces_a_healthy_session() {
        let ((url, accepted), _servers) =
            start_servers(conn_loop::tests::spawn_counting_signet_server);
        let live = live_loop(ElectrumEnabled::PrimaryOnly, url.clone(), url.clone());

        live.client.start();
        live.wait_for(
            Duration::from_secs(2),
            "Connected",
            connected_to(&url, false),
        );
        let sessions = accepted.load(Ordering::SeqCst);

        live.client.reconnect();
        live.wait_for(Duration::from_secs(2), "Disconnected", |s| {
            s.state == ChainStatusState::Disconnected
        });
        live.wait_for(
            Duration::from_secs(2),
            "Connected again",
            connected_to(&url, false),
        );
        assert!(accepted.load(Ordering::SeqCst) > sessions);
    }

    #[test]
    fn a_session_the_server_ends_fails_over_and_backs_off() {
        let (((primary, primary_accepts), (backup, backup_accepts)), _servers) =
            start_servers(|| async {
                (
                    conn_loop::tests::spawn_closing_signet_server().await,
                    conn_loop::tests::spawn_closing_signet_server().await,
                )
            });
        let live = live_loop(ElectrumEnabled::All, primary.clone(), backup);

        live.client.start();
        live.wait_for(
            Duration::from_secs(2),
            "Connected to the primary",
            connected_to(&primary, false),
        );
        let deadline = std::time::Instant::now() + 4 * conn_loop::RECONNECT_DELAY;
        while primary_accepts.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        let primary_accepts = primary_accepts.lock().unwrap().clone();
        let backup_accepts = backup_accepts.lock().unwrap().clone();
        assert!(
            primary_accepts.len() >= 2 && !backup_accepts.is_empty(),
            "expected primary, backup, primary; primary {primary_accepts:?}, backup {backup_accepts:?}"
        );
        let (first, retry, other) = (primary_accepts[0], primary_accepts[1], backup_accepts[0]);
        assert!(
            first < other && other < retry,
            "the primary was retried before the backup was tried"
        );
        assert!(
            other - first >= conn_loop::RECONNECT_DELAY,
            "the backup was tried {:?} after the primary's session ended, without backing off",
            other - first
        );
        assert!(
            retry - other >= conn_loop::RECONNECT_DELAY,
            "the primary was retried {:?} after the backup's session ended, without backing off",
            retry - other
        );
    }

    #[test]
    fn a_broadcast_while_disconnected_is_refused_and_never_sent_later() {
        let ((dead, (server, broadcasts)), _servers) = start_servers(|| async {
            (
                conn_loop::tests::refused_url().await,
                conn_loop::tests::spawn_broadcast_recording_signet_server().await,
            )
        });
        let live = live_loop(ElectrumEnabled::PrimaryOnly, dead.clone(), dead);
        live.client.start();
        live.wait_for(Duration::from_secs(2), "Disconnected", |s| {
            s.state == ChainStatusState::Disconnected
        });

        let refused = live
            .broadcast_within(Duration::from_secs(1))
            .expect_err("a broadcast with no live session must fail");
        assert!(
            refused.downcast_ref::<BroadcastUnanswered>().is_none(),
            "a broadcast that reached no server was reported as unanswered: {refused:#}"
        );

        live.client.set_electrum_url(server.clone(), false);
        live.wait_for(
            Duration::from_secs(2),
            "Connected",
            connected_to(&server, false),
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            broadcasts.lock().unwrap().is_empty(),
            "the refused broadcast reached the server once it connected"
        );

        live.broadcast_within(Duration::from_secs(2)).unwrap();
        assert_eq!(broadcasts.lock().unwrap().len(), 1);
    }

    /// The server may still relay a broadcast it took and never answered, so the error must say
    /// that apart from a refusal.
    #[test]
    fn a_broadcast_the_server_never_answers_is_reported_as_unanswered() {
        let (server, _servers) = start_servers(conn_loop::tests::spawn_fake_signet_server);
        let live = live_loop(ElectrumEnabled::PrimaryOnly, server.clone(), server.clone());
        live.client.start();
        live.wait_for(
            Duration::from_secs(2),
            "Connected",
            connected_to(&server, false),
        );

        let unanswered = live
            .broadcast_within(BROADCAST_TIMEOUT + Duration::from_secs(2))
            .expect_err("a server that never answers can't confirm the broadcast");
        assert!(
            unanswered.downcast_ref::<BroadcastUnanswered>().is_some(),
            "the unanswered broadcast was reported as {unanswered:#}"
        );
        assert!(
            format!("{unanswered:#}").contains("no answer within"),
            "the broadcast ended before its timeout: {unanswered:#}"
        );
    }

    fn live_loop_on_server_that(
        on_broadcast: conn_loop::tests::OnBroadcast,
    ) -> (LiveLoop, std::sync::Arc<sync::Mutex<Vec<String>>>, Servers) {
        let ((server, broadcasts), servers) = start_servers(move || {
            conn_loop::tests::spawn_broadcast_handling_signet_server(on_broadcast)
        });
        let live = live_loop(ElectrumEnabled::PrimaryOnly, server.clone(), server.clone());
        live.client.start();
        live.wait_for(
            Duration::from_secs(2),
            "Connected",
            connected_to(&server, false),
        );
        (live, broadcasts, servers)
    }

    /// A server that read the broadcast and dropped the connection may still relay it.
    #[test]
    fn a_broadcast_whose_connection_is_lost_is_reported_as_unanswered() {
        let (live, broadcasts, _servers) =
            live_loop_on_server_that(conn_loop::tests::OnBroadcast::HangUp);

        let unanswered = live
            .broadcast_within(Duration::from_secs(2))
            .expect_err("a server that hangs up can't confirm the broadcast");
        assert_eq!(broadcasts.lock().unwrap().len(), 1);
        assert!(
            unanswered.downcast_ref::<BroadcastUnanswered>().is_some(),
            "the broadcast with its connection lost was reported as {unanswered:#}"
        );
    }

    #[test]
    fn a_refused_broadcast_is_not_reported_as_unanswered() {
        let (live, broadcasts, _servers) = live_loop_on_server_that(
            conn_loop::tests::OnBroadcast::Refuse("min relay fee not met"),
        );

        let refused = live
            .broadcast_within(Duration::from_secs(2))
            .expect_err("the server refused the broadcast");
        assert_eq!(broadcasts.lock().unwrap().len(), 1);
        assert!(
            refused.downcast_ref::<BroadcastUnanswered>().is_none(),
            "the refused broadcast was reported as unanswered: {refused:#}"
        );
        assert!(
            format!("{refused:#}").contains("min relay fee not met"),
            "the refusal lost the server's reason: {refused:#}"
        );
    }

    #[test]
    fn choosing_the_backup_before_the_loop_runs_takes_effect() {
        let ((primary, backup), _servers) = start_servers(|| async {
            (
                conn_loop::tests::spawn_fake_signet_server().await,
                conn_loop::tests::spawn_fake_signet_server().await,
            )
        });
        let live = live_loop_after(ElectrumEnabled::All, primary, backup.clone(), |client| {
            client.connect_to(true)
        });

        live.wait_for(
            Duration::from_secs(2),
            "Connected to the backup",
            connected_to(&backup, true),
        );
    }

    #[test]
    fn the_loop_stops_when_every_client_is_gone() {
        let live = live_loop(
            ElectrumEnabled::All,
            "tcp://127.0.0.1:1".into(),
            "tcp://127.0.0.1:1".into(),
        );
        drop(live.client);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !live.thread.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the loop kept running with no client"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn should_connect_requires_started_and_enabled() {
        let mut desired = Desired::new(ElectrumConfig {
            enabled: ElectrumEnabled::All,
            primary: "tcp://p:1".into(),
            backup: "tcp://b:1".into(),
        });
        assert!(!desired.should_connect(), "not started");
        desired.started = true;
        assert!(desired.should_connect());
        desired.config.enabled = ElectrumEnabled::None;
        assert!(!desired.should_connect(), "disabled");
    }
}
