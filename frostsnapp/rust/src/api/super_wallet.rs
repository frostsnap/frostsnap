use super::bitcoin::BitcoinNetworkExt as _;
use super::coordinator::Coordinator;
use super::signer_selection::SignerSelection;
use super::transaction::BuildTxState;
use super::{bitcoin::Transaction, signing::UnsignedTx};
use crate::api::broadcast::Broadcast;
use crate::frb_generated::{RustAutoOpaque, StreamSink};
use crate::sink_wrap::SinkWrap;
use anyhow::{Context as _, Result};
use bitcoin::Transaction as RTransaction;
use bitcoin::Txid;
pub use bitcoin::{Address, Network as BitcoinNetwork, Psbt};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::chain_sync::WATCHED_PAST_NEXT;
use frostsnap_coordinator::bitcoin::send::CoinChoice;
pub use frostsnap_coordinator::bitcoin::wallet::AddressInfo;
pub use frostsnap_coordinator::bitcoin::wallet::PsbtValidationError;
pub use frostsnap_coordinator::bitcoin::{chain_sync::ChainClient, wallet::CoordSuperWallet};
pub use frostsnap_coordinator::verify_address::VerifyAddressProtocolState;
use frostsnap_core::tweak::{BitcoinAccount, BitcoinAccountKeychain};

use frostsnap_core::{DeviceId, KeyId, MasterAppkey};
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::RwLock;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};
use tracing::{event, Level};

pub type WalletStreams = BTreeMap<MasterAppkey, StreamSink<TxState>>;

pub struct TxState {
    pub txs: Vec<Transaction>,
    pub balance: i64,
    pub untrusted_pending_balance: i64,
}

#[frb(external)]
impl PsbtValidationError {
    #[frb(sync)]
    pub fn to_string(&self) -> String {}
}

#[derive(Clone)]
#[frb(opaque)]
pub struct SuperWallet {
    pub(crate) inner: Arc<Mutex<CoordSuperWallet>>,
    pub(crate) wallet_streams: Arc<Mutex<WalletStreams>>,
    chain_sync: ChainClient,
    pub network: BitcoinNetwork,
}

impl SuperWallet {
    #[allow(unused)]
    pub(crate) fn load_or_new(
        app_dir: impl AsRef<Path>,
        network: BitcoinNetwork,
        chain_sync: ChainClient,
    ) -> Result<SuperWallet> {
        let db_file = network.bdk_file(app_dir);
        let db = rusqlite::Connection::open(&db_file).context(format!(
            "failed to load database from {}",
            db_file.display()
        ))?;

        let db = Arc::new(Mutex::new(db));

        let super_wallet = CoordSuperWallet::load_or_init(db.clone(), network, chain_sync.clone())
            .with_context(|| format!("loading wallet from data in {}", db_file.display()))?;

        let wallet = SuperWallet {
            inner: Arc::new(Mutex::new(super_wallet)),
            chain_sync,
            wallet_streams: Default::default(),
            network,
        };

        Ok(wallet)
    }

    pub fn sub_tx_state(
        &self,
        master_appkey: MasterAppkey,
        stream: StreamSink<TxState>,
    ) -> Result<()> {
        stream.add(self.tx_state(master_appkey)).unwrap();
        self.wallet_streams
            .lock()
            .unwrap()
            .insert(master_appkey, stream);

        Ok(())
    }

    #[frb(sync)]
    pub fn height(&self) -> u32 {
        self.inner.lock().unwrap().chain_tip().height()
    }

    #[frb(sync)]
    pub fn tx_state(&self, master_appkey: MasterAppkey) -> TxState {
        let txs = self.inner.lock().unwrap().list_transactions(master_appkey);
        txs.into()
    }

    pub fn reconnect(&self) {
        self.chain_sync.reconnect();
    }

    #[frb(sync)]
    pub fn next_address(&self, master_appkey: MasterAppkey) -> AddressInfo {
        self.inner
            .lock()
            .unwrap()
            .next_address(master_appkey)
            .into()
    }
    #[frb(sync)]
    pub fn get_address_info(&self, master_appkey: MasterAppkey, index: u32) -> Option<AddressInfo> {
        self.inner.lock().unwrap().address(master_appkey, index)
    }

    #[frb(sync)]
    pub fn addresses_state(&self, master_appkey: MasterAppkey) -> Vec<AddressInfo> {
        self.inner.lock().unwrap().list_addresses(master_appkey)
    }

    /// The receive or change addresses for the address list, up to and including the next one,
    /// with how many transactions touched each and what it still holds. The change row marked
    /// next skips what in-flight signing sessions hold, as [`Self::commit_send`] does.
    #[frb(sync)]
    pub fn address_rows(
        &self,
        coord: RustAutoOpaque<Coordinator>,
        master_appkey: MasterAppkey,
        change: bool,
    ) -> Vec<AddressRow> {
        let reserved = coord
            .blocking_read()
            .0
            .inner()
            .reserved_change_indices(master_appkey, BitcoinAccount::default());
        self.rows_reserving(master_appkey, change, reserved)
    }

    pub(crate) fn rows_reserving(
        &self,
        master_appkey: MasterAppkey,
        change: bool,
        reserved_change: impl IntoIterator<Item = u32>,
    ) -> Vec<AddressRow> {
        let keychain = if change {
            BitcoinAccountKeychain::internal()
        } else {
            BitcoinAccountKeychain::external()
        };
        self.inner
            .lock()
            .unwrap()
            .address_rows(master_appkey, keychain, reserved_change)
            .into_iter()
            .map(AddressRow::from)
            .collect()
    }

    /// How many addresses past the next one the wallet asks its server about. A payment further
    /// out is not seen until the wallet reaches it.
    #[frb(sync)]
    pub fn address_scan_ahead(&self) -> u32 {
        WATCHED_PAST_NEXT
    }

    #[frb(sync)]
    pub fn test_address_info() -> AddressInfo {
        AddressInfo {
            index: 24,
            address: bitcoin::Address::from_str(
                "bc1pp7w6kxnj7lzgm29pmuhezwl0vjdlcrthqukll5gn9xuqfq5n673smy4m63",
            )
            .unwrap()
            .assume_checked(),
            external: true,
            used: false,
            revealed: false,
            derivation_path: vec![],
        }
    }

    /// How this wallet names `address_str` if it derives it — "Receive #3", "Change #2" —
    /// or `None` when the address is not ours, not this network's, or not an address.
    /// The wording is core's, the same the device's own footnote is built from, so one
    /// output reads identically in the app and on the screen that signs it.
    #[frb(sync)]
    pub fn owned_address_label(
        &self,
        master_appkey: MasterAppkey,
        address_str: String,
    ) -> Option<String> {
        let address = address_str.trim().parse::<bitcoin::Address<_>>().ok()?;
        let address = address.require_network(self.network).ok()?;
        self.inner
            .lock()
            .unwrap()
            .spk_path(master_appkey, address.script_pubkey())
            .map(|path| path.label())
    }

    /// Also pushes a fresh [`TxState`] to the wallet's stream when the address was not shared
    /// yet. Nothing on chain changed, but the address list marks the next address from this, and
    /// an address can be handed out from Receive, Check address or the list itself.
    pub fn mark_address_shared(
        &self,
        master_appkey: MasterAppkey,
        derivation_index: u32,
    ) -> Result<bool> {
        let mut inner = self.inner.lock().unwrap();
        let already_shared = inner.mark_address_shared(master_appkey, derivation_index)?;
        if !already_shared {
            let wallet_streams = self.wallet_streams.lock().unwrap();
            if let Some(stream) = wallet_streams.get(&master_appkey) {
                if let Err(err) = stream.add(inner.list_transactions(master_appkey).into()) {
                    tracing::error!(
                        err = err.to_string(),
                        "failed to push shared-address change"
                    );
                }
            }
        }
        Ok(already_shared)
    }

    pub fn rebroadcast(&self, txid: String) -> Result<()> {
        let txid = Txid::from_str(&txid).expect("Txid must be valid");
        let wallet = self.inner.lock().unwrap();
        let tx = wallet
            .get_tx(txid)
            .ok_or(anyhow::anyhow!("Transaction {txid} does not exist"))?;
        drop(wallet);

        self.chain_sync
            .broadcast(tx.as_ref().clone())
            .context("Rebroadcasting failed")?;
        Ok(())
    }

    /// Returns feerate in sat/vB.
    #[frb(type_64bit_int)]
    pub fn estimate_fee(&self, target_blocks: Vec<u64>) -> Result<Vec<(u64, u64)>> {
        let fee_rate_map = self
            .chain_sync
            .estimate_fee(target_blocks.into_iter().map(|v| v as usize))?;
        Ok(fee_rate_map
            .into_iter()
            .map(|(target, fee_rate)| (target as u64, fee_rate.to_sat_per_vb_ceil()))
            .collect())
    }

    /// Start building transaction.
    ///
    /// Returns `None` if wallet under `master_appkey` is incomplete.
    #[frb(sync)]
    pub fn build_tx(
        &self,
        coord: RustAutoOpaque<Coordinator>,
        master_appkey: MasterAppkey,
    ) -> Option<BuildTxState> {
        let frost_key = coord
            .blocking_read()
            .get_frost_key(master_appkey.key_id())?;
        let state = BuildTxState {
            super_wallet: self.clone(),
            frost_key,
            broadcast: Broadcast::default(),
            is_refreshing: Arc::new(AtomicBool::new(false)),
            inner: Arc::new(RwLock::new(super::transaction::BuildTxInner {
                confirmation_estimates: None,
                confirmation_target: super::transaction::ConfirmationTarget::default(),
                recipients: Vec::new(),
                access_id: None,
                coins: CoinChoice::Automatic,
            })),
        };
        Some(state)
    }

    pub fn broadcast_tx(&self, master_appkey: MasterAppkey, tx: RTransaction) -> Result<()> {
        match self.chain_sync.broadcast(tx.clone()) {
            Ok(_) => {
                event!(
                    Level::INFO,
                    tx = tx.compute_txid().to_string(),
                    "transaction successfully broadcast"
                );
                let mut inner = self.inner.lock().unwrap();
                inner.broadcast_success(tx);
                let wallet_streams = self.wallet_streams.lock().unwrap();
                if let Some(stream) = wallet_streams.get(&master_appkey) {
                    let txs = inner.list_transactions(master_appkey);
                    stream.add(txs.into()).unwrap();
                }
                Ok(())
            }
            Err(e) => {
                use bitcoin::consensus::Encodable;
                use frostsnap_core::schnorr_fun::fun::hex;
                let mut buf = vec![];
                tx.consensus_encode(&mut buf).unwrap();
                let hex_tx = hex::encode(&buf);
                event!(
                    Level::ERROR,
                    tx = tx.compute_txid().to_string(),
                    hex = hex_tx,
                    error = e.to_string(),
                    "unable to broadcast"
                );
                Err(e)
            }
        }
    }

    /// How many spendable coins a standard restore could miss and would be worth rescuing at
    /// `feerate`, and their total sats — the next outgoing transaction whose coins the wallet
    /// chooses consolidates them automatically. Frozen coins are not counted.
    ///
    /// `feerate` is the bar for mentioning a coin at all, not a price: nothing is spent here, and
    /// the caller decides what counts as worth rescuing. What a rescue actually moves is decided
    /// later, at the rate the user picks.
    /// Not `sync`: it walks every unspent coin of the key and simulates a restore's crawl per
    /// keychain, which is sub-millisecond on an ordinary wallet and long enough on a large one to
    /// drop a frame if the render thread waits for it — or to wait on the wallet mutex behind a
    /// sync.
    #[frb(type_64bit_int)]
    pub fn gap_stranded_value(&self, master_appkey: MasterAppkey, feerate: f32) -> (u64, u64) {
        self.inner
            .lock()
            .unwrap()
            .gap_stranded_value(master_appkey, feerate)
    }

    /// Read an imported PSBT for signing. Refused when it spends a frozen coin — see
    /// [`CoordSuperWallet::template_from_psbt`]. Also requires each of `signers` to have a nonce
    /// for every input the wallet signs.
    pub fn psbt_to_unsigned_tx(
        &self,
        psbt: &Psbt,
        master_appkey: MasterAppkey,
        signers: &mut SignerSelection,
    ) -> Result<UnsignedTx, PsbtValidationError> {
        UnsignedTx::from_psbt(
            psbt,
            master_appkey,
            &mut self.inner.lock().unwrap(),
            signers,
        )
    }
}

/// One address as the address list shows it. A plain value on the Dart side, like
/// [`super::coins::Coin`], so reading a row is not a call into Rust.
#[derive(Debug, Clone)]
#[frb(non_opaque, type_64bit_int)]
pub struct AddressRow {
    pub index: u32,
    /// Formatted for the wallet's network.
    pub address: String,
    pub is_change: bool,
    pub used: bool,
    pub tx_count: u32,
    /// Unspent value on the address, frozen coins included.
    pub balance: u64,
    pub is_next: bool,
}

impl From<frostsnap_coordinator::bitcoin::wallet::AddressRow> for AddressRow {
    fn from(row: frostsnap_coordinator::bitcoin::wallet::AddressRow) -> Self {
        Self {
            index: row.index,
            address: row.address.to_string(),
            is_change: !row.external,
            used: row.used,
            tx_count: row.tx_count,
            balance: row.balance,
            is_next: row.is_next,
        }
    }
}

#[frb(mirror(AddressInfo), unignore, opaque)]
pub struct _AddressInfo {
    pub index: u32,
    pub address: bitcoin::Address,
    pub external: bool,
    pub used: bool,
    pub revealed: bool,
    pub derivation_path: Vec<u32>,
}

#[frb(mirror(VerifyAddressProtocolState), unignore)]
pub struct _VerifyAddressProtocolState {
    pub target_devices: Vec<DeviceId>,
    pub connected_devices: std::collections::HashSet<DeviceId>,
}

impl super::coordinator::Coordinator {
    pub fn verify_address(
        &self,
        key_id: KeyId,
        address_index: u32,
        sink: StreamSink<VerifyAddressProtocolState>,
    ) -> Result<()> {
        self.0
            .verify_address(key_id, address_index, SinkWrap(sink))?;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use crate::test_wallet::TestWallet;

    #[test]
    fn address_rows_read_the_keychain_asked_for() {
        let w = TestWallet::new();
        w.fund(1, 20_000);

        let receive = w.super_wallet.rows_reserving(w.master_appkey, false, []);
        assert_eq!(receive.len(), 3, "receive #0 to the next one, #2");
        assert!(receive.iter().all(|row| !row.is_change));
        assert_eq!((receive[1].balance, receive[1].tx_count), (20_000, 1));
        assert!(receive[2].is_next);

        let change = w.super_wallet.rows_reserving(w.master_appkey, true, []);
        assert!(change.iter().all(|row| row.is_change));
        assert_eq!(change.iter().map(|row| row.balance).sum::<u64>(), 0);
    }

    /// The app imports every PSBT through this, so it is where a PSBT spending a frozen coin has
    /// to be refused, and taken again once the coin is unfrozen.
    #[test]
    fn an_imported_psbt_spending_a_frozen_coin_is_refused_until_it_is_unfrozen() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let psbt = w.psbt_spending(coin, 3, 500_000);
        let import = |w: &TestWallet| {
            w.super_wallet.psbt_to_unsigned_tx(
                &psbt,
                w.master_appkey,
                &mut TestWallet::no_signers(),
            )
        };
        assert!(import(&w).is_ok(), "nothing is frozen yet");

        w.set_frozen(coin, true);
        let err = import(&w).expect_err("the coin it spends is frozen");
        assert!(
            err.to_string()
                .starts_with("This PSBT spends the frozen coin of 500,000 sats at "),
            "got: {err}"
        );

        w.set_frozen(coin, false);
        assert!(
            import(&w).is_ok(),
            "and it is taken once the coin is unfrozen"
        );
    }
}
