use anyhow::{anyhow, Result};
use bitcoin::constants::genesis_block;
use bitcoin::Network as BitcoinNetwork;
use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::backend::ChainBackend;
pub use frostsnap_coordinator::bitcoin::backend::FilterStatus;
use frostsnap_coordinator::bitcoin::chain_sync::{ChainClient, ElectrumConfig, SUPPORTED_NETWORKS};
pub use frostsnap_coordinator::bitcoin::chain_sync::{
    ChainStatus, ChainStatusDetail, ChainStatusState, ConnectionResult, ElectrumStatus,
};
pub use frostsnap_coordinator::bitcoin::tofu::verifier::UntrustedCertificate;
use frostsnap_coordinator::persist::Persisted;
use frostsnap_coordinator::settings::Settings as RSettings;
pub use frostsnap_coordinator::settings::{ChainSource, ElectrumEnabled};
use frostsnap_core::MasterAppkey;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use crate::frb_generated::StreamSink;
use crate::sink_wrap::SinkWrap;

use super::super_wallet::SuperWallet;

#[frb(opaque)]
pub struct Settings {
    settings: Persisted<RSettings>,
    db: Arc<Mutex<rusqlite::Connection>>,
    chain_clients: HashMap<BitcoinNetwork, ChainBackend>,

    #[allow(unused)]
    app_directory: PathBuf,
    loaded_wallets: HashMap<BitcoinNetwork, SuperWallet>,

    developer_settings_stream: Option<StreamSink<DeveloperSettings>>,
    display_settings_stream: Option<StreamSink<DisplaySettings>>,
    electrum_settings_stream: Option<StreamSink<ElectrumSettings>>,
}

/// The callback both chain sources use to push freshly-seen transactions at the UI.
fn tx_sink(
    super_wallet: &SuperWallet,
) -> impl FnMut(frostsnap_core::MasterAppkey, Vec<frostsnap_coordinator::bitcoin::wallet::Transaction>)
       + Send
       + 'static {
    let wallet_streams = super_wallet.wallet_streams.clone();
    move |master_appkey, txs| {
        let wallet_streams = wallet_streams.lock().unwrap();
        if let Some(stream) = wallet_streams.get(&master_appkey) {
            if let Err(err) = stream.add(txs.into()) {
                tracing::error!(
                    {
                        master_appkey = master_appkey.to_redacted_string(),
                        err = err.to_string(),
                    },
                    "Failed to add txs to stream"
                );
            }
        }
    }
}

/// `wallet_keys` are the network's keys. The node watches what the wallet knows when it starts, so
/// each one is registered first; a wallet not opened until later would otherwise miss the blocks
/// the node checks before then.
fn build_compact_filters(
    app_directory: &PathBuf,
    network: BitcoinNetwork,
    wallet_keys: impl IntoIterator<Item = MasterAppkey>,
) -> Result<(ChainBackend, SuperWallet)> {
    use frostsnap_coordinator::bitcoin::compact_filters::node::{self, FilterConfig};
    let (client, handler) = node::new(FilterConfig::new(network))?;
    let chain_api = ChainBackend::CompactFilters(client);
    let super_wallet = SuperWallet::load_or_new(app_directory, network, chain_api.clone())?;
    {
        let mut wallet = super_wallet.inner.lock().unwrap();
        for master_appkey in wallet_keys {
            wallet.initialize_key(master_appkey);
        }
    }
    thread::spawn({
        let super_wallet = super_wallet.clone();
        move || {
            if let Err(err) = handler.run(super_wallet.inner.clone(), tx_sink(&super_wallet)) {
                tracing::error!(err = err.to_string(), "compact filter node stopped");
            }
        }
    });
    Ok((chain_api, super_wallet))
}

macro_rules! settings_impl {
    ($stream_name:ident, $stream_emit_name:ident, $stream_sub:ident, $type_name:ident) => {
        pub fn $stream_sub(&mut self, stream: StreamSink<$type_name>) -> Result<()> {
            self.$stream_name.replace(stream);
            self.$stream_emit_name();
            Ok(())
        }

        fn $stream_emit_name(&self) {
            if let Some(stream) = &self.$stream_name {
                stream
                    .add(<$type_name>::from_settings(&self.settings))
                    .unwrap();
            }
        }
    };
}

impl Settings {
    /// `wallet_keys` are the coordinator's wallet keys with their networks.
    pub(crate) fn new(
        db: Arc<Mutex<rusqlite::Connection>>,
        app_directory: PathBuf,
        wallet_keys: &[(BitcoinNetwork, MasterAppkey)],
    ) -> anyhow::Result<Self> {
        let persisted: Persisted<RSettings> = {
            let mut db_ = db.lock().unwrap();
            Persisted::new(&mut *db_, ())?
        };

        let mut loaded_wallets: HashMap<BitcoinNetwork, SuperWallet> = Default::default();
        let mut chain_apis = HashMap::new();

        for network in SUPPORTED_NETWORKS {
            // The chain source is read once here; a change takes effect at the next launch.
            if persisted.get_chain_source(network) == ChainSource::CompactFilters {
                let keys = wallet_keys
                    .iter()
                    .filter(|(key_network, _)| *key_network == network)
                    .map(|(_, master_appkey)| *master_appkey);
                let (chain_api, super_wallet) =
                    build_compact_filters(&app_directory, network, keys)?;
                loaded_wallets.insert(network, super_wallet);
                chain_apis.insert(network, chain_api);
                continue;
            }

            let electrum_config = ElectrumConfig {
                enabled: persisted.get_electrum_enabled(network),
                primary: persisted.get_electrum_server(network),
                backup: persisted.get_backup_electrum_server(network),
            };

            let genesis_hash = genesis_block(bitcoin::params::Params::new(network)).block_hash();

            // Load trusted certificates for this network from the database
            let trusted_certificates = {
                let mut db_ = db.lock().unwrap();
                use frostsnap_coordinator::bitcoin::tofu::trusted_certs::TrustedCertificates;
                use frostsnap_coordinator::persist::Persisted;
                Persisted::<TrustedCertificates>::new(&mut *db_, network)?
            };

            let (chain_api, conn_handler) =
                ChainClient::new(genesis_hash, electrum_config, trusted_certificates);
            let chain_api = ChainBackend::Electrum(chain_api);
            let super_wallet =
                SuperWallet::load_or_new(&app_directory, network, chain_api.clone())?;
            // FIXME: the dependency relationship here is overly convoluted.
            thread::spawn({
                let super_wallet = super_wallet.clone();
                move || conn_handler.run(super_wallet.inner.clone(), tx_sink(&super_wallet))
            });
            loaded_wallets.insert(network, super_wallet);
            chain_apis.insert(network, chain_api);
        }

        Ok(Self {
            loaded_wallets,
            settings: persisted,
            app_directory,
            chain_clients: chain_apis,
            developer_settings_stream: Default::default(),
            display_settings_stream: Default::default(),
            electrum_settings_stream: Default::default(),
            db,
        })
    }

    settings_impl!(
        developer_settings_stream,
        emit_developer_settings,
        sub_developer_settings,
        DeveloperSettings
    );

    settings_impl!(
        display_settings_stream,
        emit_display_settings,
        sub_display_settings,
        DisplaySettings
    );

    settings_impl!(
        electrum_settings_stream,
        emit_electrum_settings,
        sub_electrum_settings,
        ElectrumSettings
    );

    #[frb(sync)]
    pub fn get_super_wallet(&self, network: BitcoinNetwork) -> Result<SuperWallet> {
        self.loaded_wallets
            .get(&network)
            .cloned()
            .ok_or(anyhow!("unsupported network {:?}", network))
    }

    pub fn set_developer_mode(&mut self, value: bool) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        self.settings.mutate2(&mut *db, |settings, update| {
            settings.set_developer_mode(value, update);
            Ok(())
        })?;

        self.emit_developer_settings();

        Ok(())
    }

    #[frb(sync)]
    pub fn is_in_developer_mode(&self) -> bool {
        self.settings.developer_mode
    }

    pub fn set_hide_balance(&mut self, value: bool) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        self.settings.mutate2(&mut *db, |settings, update| {
            settings.set_hide_balance(value, update);
            Ok(())
        })?;

        self.emit_display_settings();

        Ok(())
    }

    #[frb(sync)]
    pub fn hide_balance(&self) -> bool {
        self.settings.hide_balance
    }

    /// Check that `url` is an electrum server on `network`, without saving it or touching the
    /// live connection.
    pub fn probe_electrum_server(
        &self,
        network: BitcoinNetwork,
        url: String,
    ) -> Result<ConnectionResult> {
        self.chain_client(network)?.probe_electrum_server(&url)
    }

    pub fn trust_electrum_certificate(
        &self,
        network: BitcoinNetwork,
        server_url: String,
        certificate: Vec<u8>,
    ) -> Result<()> {
        let chain_api = self.chain_client(network)?;
        let mut db = self.db.lock().unwrap();
        chain_api.trust_certificate(&mut db, &server_url, certificate)
    }

    pub fn set_electrum_server(
        &mut self,
        network: BitcoinNetwork,
        url: String,
        is_backup: bool,
    ) -> Result<()> {
        // Refused before the write: on a network without an Electrum client the change would be
        // saved and the caller told it failed.
        self.chain_client(network)?;
        // Persisted first, so a failed write never leaves the connection on an unsaved url.
        {
            let mut db = self.db.lock().unwrap();
            self.settings.mutate2(&mut *db, |settings, update| {
                if is_backup {
                    settings.set_backup_electrum_server(network, url.clone(), update);
                } else {
                    settings.set_electrum_server(network, url.clone(), update);
                }
                Ok(())
            })?;
        }
        self.chain_client(network)?.set_electrum_url(url, is_backup);
        self.emit_electrum_settings();
        Ok(())
    }

    /// The network's Electrum client, or an error if it follows the chain some other way.
    fn chain_client(&self, network: BitcoinNetwork) -> Result<&ChainClient> {
        self.chain_clients
            .get(&network)
            .ok_or_else(|| anyhow!("network not supported {}", network))?
            .electrum()
    }

    pub fn subscribe_chain_status(
        &self,
        network: BitcoinNetwork,
        sink: StreamSink<ChainStatus>,
    ) -> Result<()> {
        let chain_api = self
            .chain_clients
            .get(&network)
            .ok_or_else(|| anyhow!("network not supported {}", network))?;

        chain_api.set_status_sink(Box::new(SinkWrap(sink)));
        Ok(())
    }

    pub fn set_electrum_servers(
        &mut self,
        network: BitcoinNetwork,
        primary: String,
        backup: String,
    ) -> Result<()> {
        self.chain_client(network)?;
        let mut db = self.db.lock().unwrap();
        self.settings.mutate2(&mut *db, |settings, update| {
            settings.set_electrum_server(network, primary.clone(), update);
            settings.set_backup_electrum_server(network, backup.clone(), update);
            Ok(())
        })?;

        let chain_api = self.chain_client(network)?;

        chain_api.set_urls(primary, backup);

        self.emit_electrum_settings();
        Ok(())
    }

    pub fn set_electrum_enabled(
        &mut self,
        network: BitcoinNetwork,
        enabled: ElectrumEnabled,
    ) -> Result<()> {
        self.chain_client(network)?;
        let mut db = self.db.lock().unwrap();
        self.settings.mutate2(&mut *db, |settings, update| {
            settings.set_electrum_enabled(network, enabled, update);
            Ok(())
        })?;

        let chain_api = self.chain_client(network)?;

        chain_api.set_enabled(enabled);

        self.emit_electrum_settings();
        Ok(())
    }

    /// Configured chain source; changes apply at the next launch.
    #[frb(sync)]
    pub fn get_chain_source(&self, network: BitcoinNetwork) -> ChainSource {
        self.settings.get_chain_source(network)
    }

    /// Choose the chain source for a network.
    pub fn set_chain_source(&mut self, network: BitcoinNetwork, source: ChainSource) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        self.settings.mutate2(&mut *db, |settings, update| {
            settings.set_chain_source(network, source, update);
            Ok(())
        })?;
        Ok(())
    }

    pub fn connect_to(&self, network: BitcoinNetwork, use_backup: bool) -> Result<()> {
        let chain_api = self.chain_client(network)?;

        chain_api.connect_to(use_backup);
        Ok(())
    }
}

pub struct DeveloperSettings {
    pub developer_mode: bool,
}

impl DeveloperSettings {
    fn from_settings(settings: &RSettings) -> Self {
        DeveloperSettings {
            developer_mode: settings.developer_mode,
        }
    }
}

pub struct DisplaySettings {
    pub hide_balance: bool,
}

impl DisplaySettings {
    fn from_settings(settings: &RSettings) -> Self {
        DisplaySettings {
            hide_balance: settings.hide_balance,
        }
    }
}

pub struct ElectrumServer {
    pub network: BitcoinNetwork,
    pub url: String,
    pub backup_url: String,
    pub enabled: ElectrumEnabled,
}

pub struct ElectrumSettings {
    pub electrum_servers: Vec<ElectrumServer>,
}

impl ElectrumSettings {
    fn from_settings(settings: &RSettings) -> Self {
        let electrum_servers = SUPPORTED_NETWORKS
            .into_iter()
            .map(|network| {
                let url = settings.get_electrum_server(network);
                let backup_url = settings.get_backup_electrum_server(network);
                let enabled = settings.get_electrum_enabled(network);
                ElectrumServer {
                    network,
                    url,
                    backup_url,
                    enabled,
                }
            })
            .collect::<Vec<_>>();
        ElectrumSettings { electrum_servers }
    }
}

#[frb(mirror(ChainStatus))]
pub struct _ChainStatus {
    pub state: ChainStatusState,
    pub detail: ChainStatusDetail,
}

#[frb(mirror(ChainStatusDetail))]
pub enum _ChainStatusDetail {
    Electrum(ElectrumStatus),
    CompactFilters(FilterStatus),
}

#[frb(mirror(ElectrumStatus))]
pub struct _ElectrumStatus {
    pub primary_url: String,
    pub backup_url: String,
    pub on_backup: bool,
}

#[frb(mirror(FilterStatus))]
pub struct _FilterStatus {
    pub peers: u32,
    pub progress: f32,
}

#[frb(mirror(ChainStatusState))]
pub enum _ChainStatusState {
    Idle,
    Connecting,
    Connected,
    Disconnected,
}

#[frb(mirror(ConnectionResult))]
pub enum _ConnectionResult {
    Success,
    CertificatePromptNeeded(UntrustedCertificate),
    Failed(String),
}

#[frb(mirror(UntrustedCertificate))]
pub struct _UntrustedCertificate {
    pub fingerprint: String,
    pub server_url: String,
    pub is_changed: bool,
    pub old_fingerprint: Option<String>,
    pub certificate_der: Vec<u8>,
    pub valid_for_names: Option<Vec<String>>,
}

#[frb(mirror(ElectrumEnabled))]
pub enum _ElectrumEnabled {
    All,
    PrimaryOnly,
    None,
}

/// Dart mirror of `ChainSource`; keep variants in step.
#[frb(mirror(ChainSource))]
pub enum _ChainSource {
    Electrum,
    CompactFilters,
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_coordinator::bitcoin::compact_filters::node::{self, FilterConfig};

    const NETWORK: BitcoinNetwork = BitcoinNetwork::Regtest;

    /// Settings whose only network follows compact filters. The node is never run.
    fn on_compact_filters() -> Settings {
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let settings = Persisted::new(&mut *db.lock().unwrap(), ()).unwrap();
        let (client, _handler) = node::new(FilterConfig::new(NETWORK)).unwrap();
        Settings {
            settings,
            db,
            chain_clients: HashMap::from([(NETWORK, ChainBackend::CompactFilters(client))]),
            app_directory: PathBuf::new(),
            loaded_wallets: Default::default(),
            developer_settings_stream: None,
            display_settings_stream: None,
            electrum_settings_stream: None,
        }
    }

    /// The Electrum settings as saved, read back from the database.
    fn saved_electrum(settings: &Settings) -> (String, String, ElectrumEnabled) {
        let saved: Persisted<RSettings> =
            Persisted::new(&mut *settings.db.lock().unwrap(), ()).unwrap();
        (
            saved.get_electrum_server(NETWORK),
            saved.get_backup_electrum_server(NETWORK),
            saved.get_electrum_enabled(NETWORK),
        )
    }

    #[test]
    fn electrum_settings_are_not_saved_without_an_electrum_client() {
        let mut settings = on_compact_filters();
        let before = saved_electrum(&settings);

        assert!(settings
            .set_electrum_server(NETWORK, "tcp://primary:1".into(), false)
            .is_err());
        assert!(settings
            .set_electrum_servers(NETWORK, before.1.clone(), before.0.clone())
            .is_err());
        assert!(settings
            .set_electrum_enabled(NETWORK, ElectrumEnabled::None)
            .is_err());

        assert_eq!(saved_electrum(&settings), before);
    }
}
