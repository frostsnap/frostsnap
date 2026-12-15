//! A real [`SuperWallet`] for tests of the API's own entry points: its database in a temporary
//! directory, and a chain client that is never connected, so nothing reaches the network.

use crate::api::{signer_selection::SignerSelection, super_wallet::SuperWallet};
use crate::coordinator::Signers;
use bitcoin::{
    bip32::{ChildNumber, DerivationPath},
    hashes::Hash,
    psbt, Amount, BlockHash, Network, OutPoint, Psbt, Transaction, TxIn, TxOut, Txid,
    XOnlyPublicKey,
};
use frostsnap_coordinator::{
    bdk_chain::{
        spk_client::FullScanResponse, BlockId, CheckPoint, ConfirmationBlockTime, TxUpdate,
    },
    bitcoin::{
        chain_sync::{ChainClient, ConnectionHandler, ElectrumConfig},
        tofu::trusted_certs::TrustedCertificates,
    },
    persist::Persisted,
    settings::ElectrumEnabled,
};
use frostsnap_core::{
    bitcoin_transaction::LocalSpk,
    schnorr_fun::fun::Point,
    tweak::{AppTweak, AppTweakKind, BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const NETWORK: Network = Network::Bitcoin;

pub(crate) struct TestWallet {
    pub(crate) super_wallet: SuperWallet,
    pub(crate) master_appkey: MasterAppkey,
    /// Receives what the chain client sends; dropping it would make those sends panic.
    _handler: ConnectionHandler,
    _dir: tempfile::TempDir,
}

impl TestWallet {
    pub(crate) fn new() -> Self {
        Self::with_key(MasterAppkey::derive_from_rootkey(Point::random(
            &mut rand::thread_rng(),
        )))
    }

    /// A wallet of `master_appkey`, for a test that also needs the key to sign.
    pub(crate) fn with_key(master_appkey: MasterAppkey) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (super_wallet, handler) = Self::load(dir.path());
        // Touching the key is what derives its scripts, so a payment to one is recognised.
        super_wallet.next_address(master_appkey);
        Self {
            super_wallet,
            master_appkey,
            _handler: handler,
            _dir: dir,
        }
    }

    /// Load the wallet afresh from its database, as relaunching the app does. Nothing has read
    /// the key yet, so the new wallet does not track it until something does.
    pub(crate) fn reload(&mut self) {
        let (super_wallet, handler) = Self::load(self._dir.path());
        self.super_wallet = super_wallet;
        self._handler = handler;
    }

    fn load(dir: &std::path::Path) -> (SuperWallet, ConnectionHandler) {
        let app_db = rusqlite::Connection::open(dir.join("app.sql")).unwrap();
        let app_db = Arc::new(Mutex::new(app_db));
        let trusted: Persisted<TrustedCertificates> =
            Persisted::new(&mut *app_db.lock().unwrap(), NETWORK).unwrap();
        let (chain_client, handler) = ChainClient::new(
            bitcoin::constants::genesis_block(NETWORK).block_hash(),
            ElectrumConfig {
                enabled: ElectrumEnabled::None,
                primary: String::new(),
                backup: String::new(),
            },
            trusted,
        );
        let super_wallet = SuperWallet::load_or_new(dir, NETWORK, chain_client).unwrap();
        (super_wallet, handler)
    }

    /// Pay `value` to receive address `index`, held by the wallet as broadcast and unconfirmed.
    /// Each funding spends its own made-up prevout, so two of them never conflict.
    pub(crate) fn fund(&self, index: u32, value: u64) -> OutPoint {
        let tx = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([index as u8 + 1; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(value),
                script_pubkey: self.spk(index),
            }],
        };
        self.super_wallet
            .inner
            .lock()
            .unwrap()
            .broadcast_success(tx.clone());
        OutPoint::new(tx.compute_txid(), 0)
    }

    /// Broadcast `tx`, a replacement of a transaction broadcast moments ago. A broadcast is
    /// stamped in whole seconds, and of two conflicting transactions seen in the same second the
    /// wallet may keep either, so the replacement is seen a second later.
    pub(crate) fn broadcast_replacement(&self, tx: Transaction) -> Txid {
        let txid = tx.compute_txid();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let mut tx_update = TxUpdate::default();
        tx_update.txs = vec![Arc::new(tx)];
        tx_update.seen_ats = [(txid, now.as_secs() + 1)].into();
        self.apply(tx_update, None);
        txid
    }

    /// Mine `txid` in a new block on the wallet's tip, as a sync reports it. A bump adds only
    /// confirmed coins, so a coin it may add has to be confirmed first.
    pub(crate) fn confirm(&self, txid: Txid) {
        let tip = self.super_wallet.inner.lock().unwrap().chain_tip();
        let height = tip.height() + 1;
        let block = BlockId {
            height,
            hash: BlockHash::from_byte_array([height as u8; 32]),
        };
        let mut tx_update = TxUpdate::default();
        tx_update.anchors = [(
            ConfirmationBlockTime {
                block_id: block,
                confirmation_time: 0,
            },
            txid,
        )]
        .into();
        self.apply(
            tx_update,
            Some(tip.push(block).expect("a new block is above the tip")),
        );
    }

    fn apply(&self, tx_update: TxUpdate<ConfirmationBlockTime>, chain_update: Option<CheckPoint>) {
        self.super_wallet
            .inner
            .lock()
            .unwrap()
            .apply_update(FullScanResponse {
                tx_update,
                last_active_indices: Default::default(),
                chain_update,
            })
            .unwrap();
    }

    pub(crate) fn set_frozen(&self, coin: OutPoint, frozen: bool) {
        self.super_wallet
            .inner
            .lock()
            .unwrap()
            .set_coin_frozen(self.master_appkey, coin, frozen)
            .unwrap();
    }

    /// Broadcast a pending spend of `coin` paying `change_value` to change `change_index` and
    /// `payment_value` to a foreign address. Returns the transaction id.
    pub(crate) fn broadcast_spend(
        &self,
        coin: OutPoint,
        change_index: u32,
        change_value: u64,
        payment_value: u64,
    ) -> Txid {
        let tx = self.spend(coin, change_index, change_value, payment_value);
        self.super_wallet
            .inner
            .lock()
            .unwrap()
            .broadcast_success(tx.clone());
        tx.compute_txid()
    }

    /// The spend [`Self::broadcast_spend`] broadcasts, signed but not broadcast.
    pub(crate) fn spend(
        &self,
        coin: OutPoint,
        change_index: u32,
        change_value: u64,
        payment_value: u64,
    ) -> Transaction {
        let change_spk = LocalSpk {
            master_appkey: self.master_appkey,
            bip32_path: BitcoinBip32Path::internal(
                NormalIndex::new(change_index).expect("test index is below 2^31"),
            ),
        }
        .spk();
        let foreign = bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .require_network(NETWORK)
            .unwrap()
            .script_pubkey();
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: coin,
                sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: bitcoin::Witness::from_slice(&[[7u8; 64]]),
                ..Default::default()
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(change_value),
                    script_pubkey: change_spk,
                },
                TxOut {
                    value: Amount::from_sat(payment_value),
                    script_pubkey: foreign,
                },
            ],
        }
    }

    /// A signer selection with no devices in it, for reading a PSBT where who signs is beside the
    /// point.
    pub(crate) fn no_signers() -> SignerSelection {
        SignerSelection::new(Signers {
            threshold: 1,
            devices: vec![],
        })
    }

    /// A PSBT spending `(coin, receive index, value)` as a watch-only wallet of this key builds
    /// one: the prevout and the key origin that lets the key claim it.
    pub(crate) fn psbt_spending(&self, coin: OutPoint, index: u32, value: u64) -> Psbt {
        let path = Self::path(index);
        let internal_key: XOnlyPublicKey = AppTweak::Bitcoin(path)
            .derive_xonly_key(&self.master_appkey.to_xpub())
            .into();
        let fingerprint = self
            .master_appkey
            .derive_appkey(AppTweakKind::Bitcoin)
            .fingerprint();
        let derivation: DerivationPath = path
            .path_segments_from_bitcoin_appkey()
            .map(|i| ChildNumber::from_normal_idx(i).expect("a wallet path is unhardened"))
            .collect();
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: coin,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(value - 1_000),
                script_pubkey: self.spk(index + 1),
            }],
        })
        .unwrap();
        psbt.inputs[0] = psbt::Input {
            witness_utxo: Some(TxOut {
                value: Amount::from_sat(value),
                script_pubkey: self.spk(index),
            }),
            tap_internal_key: Some(internal_key),
            tap_key_origins: [(internal_key, (vec![], (fingerprint, derivation)))].into(),
            ..Default::default()
        };
        psbt
    }

    fn path(index: u32) -> BitcoinBip32Path {
        BitcoinBip32Path::external(NormalIndex::new(index).expect("test index is below 2^31"))
    }

    fn spk(&self, index: u32) -> bitcoin::ScriptBuf {
        LocalSpk {
            master_appkey: self.master_appkey,
            bip32_path: Self::path(index),
        }
        .spk()
    }
}
