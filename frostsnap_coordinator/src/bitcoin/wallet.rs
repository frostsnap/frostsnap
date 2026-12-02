use super::{chain_sync::ChainClient, coins::FrozenCoins, send::CoinChoice};
use crate::persist::Persisted;
use anyhow::{anyhow, Context, Result};
use bdk_chain::{
    bitcoin::{self, BlockHash, OutPoint, ScriptBuf, TxOut, Txid},
    indexed_tx_graph::{self},
    indexer::keychain_txout::{self, KeychainTxOutIndex},
    local_chain,
    miniscript::{Descriptor, DescriptorPublicKey},
    CanonicalizationParams, ChainPosition, CheckPoint, ConfirmationBlockTime, Merge,
};
use frostsnap_core::{
    tweak::{BitcoinAccount, BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use std::{
    collections::{BTreeSet, HashMap},
    ops::RangeBounds,
    sync::{Arc, Mutex},
};
use tracing::{event, Level};

/// Scripts derived past each keychain's reveal frontier and indexed against.
///
/// Wide because 0.3 revealed a change address on every `fee()` call, so a transaction it built
/// could pay change well past the frontier its database kept. Those transactions are already
/// stored — we own one of their spent prevouts — so attributing the change is purely a matter of
/// having derived far enough to recognise the script, and `KeychainTxOutIndex` reveals to any index
/// it matches. A wallet whose change is stranded that way heals itself the next time its key is
/// touched.
///
/// This is a parameter, not a limit anything depends on. Nothing records that a database has been
/// searched, so raising this repairs every affected wallet on its next launch. Cost is linear:
/// roughly this many secp derivations per keychain, once per session.
///
/// Deliberately NOT the chain source's subscription window — see `SUBSCRIPTION_LOOKAHEAD`.
/// Deriving a script is local work against our own keys; subscribing to one hands it to a server.
pub const LOOKAHEAD: u32 = 1000;

pub type KeychainId = (MasterAppkey, BitcoinAccountKeychain);
pub type WalletIndexer = KeychainTxOutIndex<KeychainId>;
pub type WalletIndexedTxGraph =
    indexed_tx_graph::IndexedTxGraph<ConfirmationBlockTime, WalletIndexer>;
pub type WalletIndexedTxGraphChangeSet =
    indexed_tx_graph::ChangeSet<ConfirmationBlockTime, keychain_txout::ChangeSet>;

/// Wallet that manages all the frostsnap keys on the same network in a single transaction graph
pub struct CoordSuperWallet {
    pub(super) tx_graph: Persisted<WalletIndexedTxGraph>,
    pub(super) chain: Persisted<local_chain::LocalChain>,
    /// Coins the user has frozen. Local to this database — see [`super::coins`].
    pub(super) frozen: Persisted<FrozenCoins>,
    pub(super) chain_client: ChainClient,
    pub network: bitcoin::Network,
    pub(super) db: Arc<Mutex<rusqlite::Connection>>,
}

impl CoordSuperWallet {
    pub fn load_or_init(
        db: Arc<Mutex<rusqlite::Connection>>,
        network: bitcoin::Network,
        chain_client: ChainClient,
    ) -> anyhow::Result<Self> {
        Self::load_or_init_with_lookahead(db, network, chain_client, LOOKAHEAD)
    }

    /// [`Self::load_or_init`] with the derived window named rather than assumed.
    ///
    /// How far a database is searched is a parameter, not something the database remembers, and the
    /// persistence layer is the wrong place to decide it. Keeping it an argument is also what makes
    /// the promise checkable: raising [`LOOKAHEAD`] in a later release finds what the smaller one
    /// passed over.
    pub fn load_or_init_with_lookahead(
        db: Arc<Mutex<rusqlite::Connection>>,
        network: bitcoin::Network,
        chain_client: ChainClient,
        lookahead: u32,
    ) -> anyhow::Result<Self> {
        event!(
            Level::INFO,
            network = network.to_string(),
            "initializing super wallet"
        );
        let mut db_ = db.lock().unwrap();
        let tx_graph = Persisted::new(&mut *db_, lookahead)
            .context("loading transaction from the database")?;
        let chain = Persisted::new(
            &mut *db_,
            bitcoin::constants::genesis_block(network).block_hash(),
        )
        .context("loading chain from database")?;
        let frozen =
            Persisted::new(&mut *db_, ()).context("loading frozen coins from the database")?;
        drop(db_);

        Ok(Self {
            tx_graph,
            chain,
            frozen,
            chain_client,
            db,
            network,
        })
    }

    /// Get the local chain tip.
    pub fn chain_tip(&self) -> CheckPoint {
        self.chain.tip()
    }

    /// Transaction cache for the chain client.
    pub fn tx_cache(&self) -> impl Iterator<Item = (Txid, Arc<bitcoin::Transaction>)> + '_ {
        self.tx_graph
            .graph()
            .full_txs()
            .map(|tx_node| (tx_node.txid, tx_node.tx))
    }

    pub fn anchor_cache(
        &self,
    ) -> impl Iterator<Item = ((Txid, BlockHash), ConfirmationBlockTime)> + '_ {
        self.tx_graph
            .graph()
            .all_anchors()
            .iter()
            .flat_map(|(&txid, anchors)| {
                anchors
                    .iter()
                    .map(move |&anchor| ((txid, anchor.block_id.hash), anchor))
            })
    }

    /// How far past a frontier the indexer derives. Not what the chain source subscribes to — see
    /// `SUBSCRIPTION_LOOKAHEAD`.
    pub fn lookahead(&self) -> u32 {
        self.tx_graph.index.lookahead()
    }

    pub fn get_tx(&self, txid: Txid) -> Option<Arc<bitcoin::Transaction>> {
        self.tx_graph.graph().get_tx(txid)
    }

    pub fn get_txout(&self, outpoint: OutPoint) -> Option<bitcoin::TxOut> {
        self.tx_graph.graph().get_txout(outpoint).cloned()
    }

    pub fn get_prevouts(
        &self,
        outpoints: impl Iterator<Item = OutPoint>,
    ) -> HashMap<OutPoint, TxOut> {
        outpoints
            .into_iter()
            .filter_map(|op| Some((op, self.get_txout(op)?)))
            .collect()
    }

    /// The derivation this wallet reaches `spk` by, or `None` if it does not reach it.
    /// The keychain is half the answer: receive #5 and change #5 are different scripts,
    /// and an index alone cannot say which one was found.
    pub fn spk_path(
        &self,
        master_appkey: MasterAppkey,
        spk: ScriptBuf,
    ) -> Option<BitcoinBip32Path> {
        let &((key, account_keychain), index) = self.tx_graph.index.index_of_spk(spk)?;
        (key == master_appkey).then(|| BitcoinBip32Path {
            account_keychain,
            index: NormalIndex::new(index)
                .expect("bdk derived this spk, so its index is a normal child"),
        })
    }

    fn descriptors_for_key(
        approot: MasterAppkey,
        network: bitcoin::NetworkKind,
    ) -> Vec<(BitcoinAccountKeychain, Descriptor<DescriptorPublicKey>)> {
        [
            BitcoinAccountKeychain::external(),
            BitcoinAccountKeychain::internal(),
        ]
        .into_iter()
        .zip(
            //XXX: this logic is very brittle and implicit with respect to accounts
            super::multi_x_descriptor_for_account(approot, BitcoinAccount::default(), network)
                .into_single_descriptors()
                .expect("should be well formed"),
        )
        .collect()
    }

    /// Whether this wallet already tracks `master_appkey`. Unlike the reads that start tracking a
    /// key the first time they see it, this one only looks.
    pub fn tracks_key(&self, master_appkey: MasterAppkey) -> bool {
        self.tx_graph
            .index
            .get_descriptor((master_appkey, BitcoinAccountKeychain::external()))
            .is_some()
    }

    pub(super) fn lazily_initialize_key(&mut self, master_appkey: MasterAppkey) {
        if self
            .tx_graph
            .index
            .get_descriptor((master_appkey, BitcoinAccountKeychain::external()))
            .is_none()
        {
            // bdk does not persist the txout index and is not going to, so attribution has to be
            // rebuilt from the stored transactions. That part is permanent; doing it on whichever
            // call happens to touch a key first is not.
            //
            // FIXME: replace this with a formal initialisation step, so a key's descriptors and
            // index are built at a defined point rather than as a side effect of the first reader.
            let mut db = self.db.lock().unwrap();
            self.tx_graph
                .mutate(&mut db, |tx_graph| {
                    for (account_keychain, descriptor) in
                        Self::descriptors_for_key(master_appkey, self.network.into())
                    {
                        tx_graph
                            .index
                            .insert_descriptor((master_appkey, account_keychain), descriptor)
                            .expect("two keychains must not have the same spks");
                    }
                    // insert_descriptor doesn't trigger a re-index of all the
                    // transactions so we trigger it manually. You might think
                    // that this is always a NOOP but because we've changed the
                    // lookahead in versions, the first time it's loaded in a
                    // new wallet it can find things.
                    let changeset = tx_graph.reindex();
                    Ok(((), changeset))
                })
                .expect("rebuilding the index cannot fail");
            drop(db);

            // again in case it found something tell electrum that it's got to start looking further.
            // This is the chain source's first sight of the key, so provide it with
            // `expected_spk_txids` so that evictions (e.g. a tx dropped while we were offline)
            // can be detected against the local tx set.
            // bdk_electrum_streaming only takes expected txids per keychain (`track_descriptor`).
            let mut expected = HashMap::<KeychainId, Vec<(ScriptBuf, Txid)>>::new();
            for (spk, txid) in self.tx_graph.list_expected_spk_txids(
                self.chain.as_ref(),
                self.chain.tip().block_id(),
                ((master_appkey, BitcoinAccountKeychain::external()), 0)
                    ..=(
                        (master_appkey, BitcoinAccountKeychain::internal()),
                        u32::MAX,
                    ),
            ) {
                let &(keychain_id, _) = self
                    .tx_graph
                    .index
                    .index_of_spk(spk.clone())
                    .expect("listed spks are indexed");
                expected.entry(keychain_id).or_default().push((spk, txid));
            }
            self.resync_monitoring(expected);
        }
    }

    /// Tell the chain source where every keychain we know about now ends.
    ///
    /// We actually have a larger lookahead locally than we give to the electrum
    /// client. This saves server bandwidth but if we find something further out
    /// than electrum is looking we have to tell it about it.
    ///
    /// Cheap to over-call: a tracked window only ever widens, and only scripts it does not already
    /// hold become subscribe requests.
    ///
    /// The chain source keeps its expected txids current from server histories, so
    /// `expected_spk_txids` should only hold txids it has never seen: those of a newly tracked key.
    fn resync_monitoring(
        &self,
        mut expected_spk_txids: HashMap<KeychainId, Vec<(ScriptBuf, Txid)>>,
    ) {
        for (keychain_id, _) in self.tx_graph.index.keychains() {
            let next_index = self
                .tx_graph
                .index
                .last_revealed_index(keychain_id)
                .map_or(0, |lr| lr + 1);
            self.chain_client.monitor_keychain(
                keychain_id,
                next_index,
                expected_spk_txids.remove(&keychain_id).unwrap_or_default(),
            );
        }
    }

    pub fn list_addresses(&mut self, master_appkey: MasterAppkey) -> Vec<AddressInfo> {
        self.lazily_initialize_key(master_appkey);
        let keychain = BitcoinAccountKeychain::external();
        let (final_address_index, _) = self
            .tx_graph
            .index
            .next_index((master_appkey, keychain))
            .expect("keychain exists");
        (0..=final_address_index)
            .rev()
            .map(|i| {
                self.address_info(
                    master_appkey,
                    BitcoinBip32Path {
                        account_keychain: keychain,
                        index: NormalIndex::new(i).expect(
                            "i is bounded by next_index, which bdk saturates at BIP32_MAX_INDEX",
                        ),
                    },
                )
            })
            .collect()
    }

    /// One keychain's addresses for the address list: every index up to and including the next
    /// one the wallet will hand out (or use for change), with what each has seen.
    ///
    /// `reserved_change` is what [`Self::commit_send`] is given: change indices that in-flight
    /// signing sessions hold, which the next send skips.
    pub fn address_rows(
        &mut self,
        master_appkey: MasterAppkey,
        account_keychain: BitcoinAccountKeychain,
        reserved_change: impl IntoIterator<Item = u32>,
    ) -> Vec<AddressRow> {
        self.lazily_initialize_key(master_appkey);
        let keychain = (master_appkey, account_keychain);
        let (next_index, _) = self
            .tx_graph
            .index
            .next_index(keychain)
            .expect("keychain exists");
        // Receive hands out the next unrevealed address. Change first reuses a revealed one
        // nothing paid and no signing session holds, as `commit_send` does.
        let next = if account_keychain == BitcoinAccountKeychain::internal() {
            let reserved: BTreeSet<u32> = reserved_change.into_iter().collect();
            self.tx_graph
                .index
                .unused_keychain_spks(keychain)
                .map(|(index, _)| index)
                .find(|index| !reserved.contains(index))
                .unwrap_or(next_index)
        } else {
            next_index
        };

        let mut tx_counts = HashMap::<u32, u32>::new();
        for canonical_tx in self.tx_graph.graph().list_canonical_txs(
            self.chain.as_ref(),
            self.chain.tip().block_id(),
            CanonicalizationParams::default(),
        ) {
            let tx = &canonical_tx.tx_node.tx;
            let paid_to = tx.output.iter().map(|txout| txout.script_pubkey.clone());
            let spent_from = tx.input.iter().filter_map(|txin| {
                self.tx_graph
                    .graph()
                    .get_txout(txin.previous_output)
                    .map(|txout| txout.script_pubkey.clone())
            });
            // A transaction counts once per address however many of its inputs and outputs
            // touch it.
            let touched = paid_to
                .chain(spent_from)
                .filter_map(|spk| self.tx_graph.index.index_of_spk(spk).copied())
                .filter(|&(owner, _)| owner == keychain)
                .map(|(_, index)| index)
                .collect::<BTreeSet<_>>();
            for index in touched {
                *tx_counts.entry(index).or_default() += 1;
            }
        }

        let mut balances = HashMap::<u32, u64>::new();
        for ((owner, index), utxo) in self.unspent(master_appkey) {
            if owner == keychain {
                *balances.entry(index).or_default() += utxo.txout.value.to_sat();
            }
        }

        (0..=next_index)
            .map(|index| {
                let info = self.address_info(
                    master_appkey,
                    BitcoinBip32Path {
                        account_keychain,
                        index: NormalIndex::new(index)
                            .expect("bdk saturates next_index at BIP32_MAX_INDEX"),
                    },
                );
                AddressRow {
                    index,
                    address: info.address,
                    external: info.external,
                    used: info.used,
                    tx_count: tx_counts.get(&index).copied().unwrap_or(0),
                    balance: balances.get(&index).copied().unwrap_or(0),
                    is_next: index == next,
                }
            })
            .collect()
    }

    pub fn address(&mut self, master_appkey: MasterAppkey, index: u32) -> Option<AddressInfo> {
        self.lazily_initialize_key(master_appkey);
        let keychain = BitcoinAccountKeychain::external();
        Some(self.address_info(
            master_appkey,
            BitcoinBip32Path {
                account_keychain: keychain,
                index: NormalIndex::new(index)?,
            },
        ))
    }

    fn address_info(&self, master_appkey: MasterAppkey, path: BitcoinBip32Path) -> AddressInfo {
        let keychain = (master_appkey, path.account_keychain);
        let used = self.tx_graph.index.is_used(keychain, path.index.to_u32());
        let revealed =
            Some(path.index.to_u32()) <= self.tx_graph.index.last_revealed_index(keychain);
        // The index derives every script out to its lookahead already, and deriving one is the
        // costly part of listing many.
        let spk = self
            .tx_graph
            .index
            .spk_at_index(keychain, path.index.to_u32())
            .unwrap_or_else(|| super::peek_spk(master_appkey, path));
        AddressInfo {
            index: path.index.to_u32(),
            address: bitcoin::Address::from_script(&spk, self.network).expect("has address form"),
            external: path.account_keychain == BitcoinAccountKeychain::external(),
            used,
            revealed,
            derivation_path: path.path_segments_from_bitcoin_appkey().collect(),
        }
    }

    pub fn next_address(&mut self, master_appkey: MasterAppkey) -> AddressInfo {
        self.lazily_initialize_key(master_appkey);
        let keychain = BitcoinAccountKeychain::external();
        let (index, _) = self
            .tx_graph
            .index
            .next_index((master_appkey, keychain))
            .expect("keychain exists");

        self.address_info(
            master_appkey,
            BitcoinBip32Path {
                account_keychain: keychain,
                index: NormalIndex::new(index)
                    .expect("bdk saturates next_index at BIP32_MAX_INDEX"),
            },
        )
    }

    pub fn mark_address_shared(
        &mut self,
        master_appkey: MasterAppkey,
        derivation_index: u32,
    ) -> Result<bool> {
        self.lazily_initialize_key(master_appkey);
        let keychain = BitcoinAccountKeychain::external();
        let mut db = self.db.lock().unwrap();
        let already_shared = self.tx_graph.mutate(&mut db, |tx_graph| {
            let (_, changeset) = tx_graph
                .index
                .reveal_to_target((master_appkey, keychain), derivation_index)
                .ok_or(anyhow!("keychain doesn't exist"))?;

            Ok((changeset.is_empty(), changeset))
        })?;
        drop(db);
        // A payment to it must be seen at once, not after some later update widens the window.
        if !already_shared {
            self.resync_monitoring(HashMap::new());
        }
        Ok(already_shared)
    }

    pub fn address_info_for_path(
        &mut self,
        master_appkey: MasterAppkey,
        path: BitcoinBip32Path,
    ) -> AddressInfo {
        self.lazily_initialize_key(master_appkey);
        self.address_info(master_appkey, path)
    }

    pub(super) fn master_appkeys(&self) -> BTreeSet<MasterAppkey> {
        self.tx_graph
            .index
            .keychains()
            .map(|((master_appkey, _), _)| master_appkey)
            .collect()
    }

    pub fn list_transactions(&mut self, master_appkey: MasterAppkey) -> Vec<Transaction> {
        self.lazily_initialize_key(master_appkey);
        let chain_tip = self.chain.tip();
        let chain_tip_height = chain_tip.height();
        // bdk's canonical order is topological (spend-depth), not by time, so reverse it to
        // get child-before-parent, then sort newest-first by chain position (pending first,
        // then confirmed by height). Stable sort keeps the child-before-parent tiebreak.
        let mut canonical = self
            .tx_graph
            .graph()
            .list_ordered_canonical_txs(
                self.chain.as_ref(),
                chain_tip.block_id(),
                CanonicalizationParams::default(),
            )
            .collect::<Vec<_>>();
        canonical.reverse();
        canonical.sort_by_key(|tx| std::cmp::Reverse(tx.chain_position));
        canonical
            .into_iter()
            .filter_map(|canonical_tx| {
                let inner = canonical_tx.tx_node.tx.clone();
                let txid = canonical_tx.tx_node.txid;
                let confirmation_time = match canonical_tx.chain_position {
                    ChainPosition::Confirmed { anchor, .. } => Some(ConfirmationTime {
                        height: anchor.block_id.height,
                        time: anchor.confirmation_time,
                    }),
                    _ => None,
                };
                let confirmations = confirmation_time.as_ref().map_or(0, |confirmation| {
                    confirmation.confirmations_at_tip(chain_tip_height)
                });
                let first_seen = canonical_tx.tx_node.first_seen;
                let last_seen = canonical_tx.tx_node.last_seen;
                let prevouts =
                    self.get_prevouts(inner.input.iter().map(|txin| txin.previous_output));
                let is_mine = inner
                    .output
                    .iter()
                    .chain(prevouts.values())
                    .filter_map(|txout| {
                        let spk = txout.script_pubkey.clone();
                        Some((spk.clone(), self.spk_path(master_appkey, spk)?))
                    })
                    .collect::<HashMap<ScriptBuf, BitcoinBip32Path>>();
                if is_mine.is_empty() {
                    None
                } else {
                    Some(Transaction {
                        inner,
                        txid,
                        confirmation_time,
                        confirmations,
                        first_seen,
                        last_seen,
                        prevouts,
                        is_mine,
                    })
                }
            })
            .collect()
    }

    pub fn apply_update(
        &mut self,
        update: bdk_electrum_streaming::Update<KeychainId>,
    ) -> Result<bool> {
        let mut db = self.db.lock().unwrap();
        let changed = self
            .tx_graph
            .multi(&mut self.chain)
            .mutate(&mut db, |tx_graph, chain| {
                let chain_changeset = match update.chain_update {
                    Some(update) => chain.apply_update(update)?,
                    None => local_chain::ChangeSet::default(),
                };
                let indexer_changeset = tx_graph
                    .index
                    .reveal_to_target_multi(&update.last_active_indices);
                let mut changeset = tx_graph.apply_update(update.tx_update);
                changeset.indexer.merge(indexer_changeset);
                let changed = !(chain_changeset.is_empty() && changeset.is_empty());
                Ok((changed, (changeset, chain_changeset)))
            })?;
        drop(db);
        // A frontier can only move by revealing, which lands in the changeset, so `changed` covers
        // every case worth signalling.
        if changed {
            self.resync_monitoring(HashMap::new());
        }
        Ok(changed)
    }

    pub fn reconnect(&mut self) {
        self.chain_client.reconnect()
    }

    /// The most a send to `target_addresses` can pay at `feerate` from the coins `coins` lets it
    /// draw on, once the fee for spending them is paid: send max's amount, and the ceiling the
    /// amount field checks against. Negative when those coins cannot cover even the fee.
    ///
    /// Automatic counts every unfrozen coin worth more than its own spend cost, the largest
    /// `max_inputs` of them with a cap: what automatic send max spends. Frozen coins are left out
    /// before the cap, so they never take a place under it. Manual counts every named coin
    /// whatever it is worth, because a manual send spends them all, and nothing at all when more
    /// coins are named than `max_inputs`, because the devices could not sign that send. It is
    /// lenient where planning is strict: a named coin since spent or frozen is skipped rather than
    /// refused, so the figure stays a useful hint while the user fixes their choice, and
    /// [`Self::plan_send`] refuses that coin by name. A coin gone that way still counts against
    /// the cap, so the figure does not offer a send the choice as made could not be.
    pub fn calculate_avaliable_value(
        &mut self,
        master_appkey: MasterAppkey,
        target_addresses: impl IntoIterator<Item = bitcoin::Address>,
        feerate: f32,
        max_inputs: Option<usize>,
        coins: &CoinChoice,
    ) -> i64 {
        let values = match coins {
            CoinChoice::Manual(named) if max_inputs.is_some_and(|max| named.len() > max) => {
                return 0
            }
            CoinChoice::Manual(named) => self
                .unfrozen_unspent(master_appkey)
                .into_iter()
                .filter(|(_, utxo)| named.contains(&utxo.outpoint))
                .map(|(_, utxo)| utxo.txout.value.to_sat())
                .collect(),
            CoinChoice::Automatic => self.unfrozen_values(master_appkey),
        };
        let spend = match coins {
            CoinChoice::Automatic => Spend::Spendable { max_inputs },
            CoinChoice::Manual(_) => Spend::All,
        };
        spendable_excess(&values, target_addresses, feerate, spend)
    }

    /// What automatic send max could pay if no coin were frozen and nothing capped the inputs.
    /// Beside [`Self::calculate_avaliable_value`] it tells a form whether an amount the
    /// unfrozen coins cannot cover is one the frozen coins would.
    pub fn calculate_avaliable_value_if_unfrozen(
        &mut self,
        master_appkey: MasterAppkey,
        target_addresses: impl IntoIterator<Item = bitcoin::Address>,
        feerate: f32,
    ) -> i64 {
        let values = self
            .unspent(master_appkey)
            .into_iter()
            .map(|(_, utxo)| utxo.txout.value.to_sat())
            .collect::<Vec<_>>();
        let spend = Spend::Spendable { max_inputs: None };
        spendable_excess(&values, target_addresses, feerate, spend)
    }

    fn unfrozen_values(&mut self, master_appkey: MasterAppkey) -> Vec<u64> {
        self.unfrozen_unspent(master_appkey)
            .into_iter()
            .map(|(_, utxo)| utxo.txout.value.to_sat())
            .collect()
    }

    pub(super) fn key_index_range(
        master_appkey: MasterAppkey,
    ) -> impl RangeBounds<(MasterAppkey, BitcoinAccountKeychain)> {
        (master_appkey, BitcoinAccountKeychain::external())
            ..=(master_appkey, BitcoinAccountKeychain::internal())
    }

    pub fn fee(&self, tx: &bitcoin::Transaction) -> Result<u64> {
        let fee = self.tx_graph.graph().calculate_fee(tx)?;
        Ok(fee.to_sat())
    }

    pub fn broadcast_success(&mut self, tx: bitcoin::Transaction) {
        // We do our best here, if it fails to persist we should recover from this eventually
        let res = self
            .tx_graph
            .mutate(&mut *self.db.lock().unwrap(), |tx_graph| {
                let mut changeset = tx_graph.insert_seen_at(
                    tx.compute_txid(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                );
                changeset.merge(tx_graph.insert_tx(tx));
                Ok(((), changeset))
            });

        if let Err(e) = res {
            event!(
                Level::ERROR,
                error = e.to_string(),
                "failed to persist broadcast"
            );
        }
    }
}

pub use frostsnap_core::psbt::PsbtValidationError;

#[derive(Clone, Debug)]
pub struct AddressInfo {
    pub index: u32,
    pub address: bitcoin::Address,
    pub external: bool,
    pub used: bool,
    pub revealed: bool,
    pub derivation_path: Vec<u32>,
}

/// One address of a keychain as the address list shows it.
#[derive(Clone, Debug)]
pub struct AddressRow {
    pub index: u32,
    pub address: bitcoin::Address,
    pub external: bool,
    /// Whether any transaction has paid to it.
    pub used: bool,
    /// Transactions paying to it or spending from it.
    pub tx_count: u32,
    /// Its unspent value, frozen coins included: frozen is still owned.
    pub balance: u64,
    /// The next address the wallet will hand out, or use for change.
    pub is_next: bool,
}

#[derive(Clone, Debug)]
pub struct Transaction {
    pub inner: Arc<bitcoin::Transaction>,
    pub txid: Txid,

    pub confirmation_time: Option<ConfirmationTime>,
    /// Confirmations against the same chain snapshot that canonicalized this transaction.
    pub confirmations: u32,
    pub first_seen: Option<u64>,
    pub last_seen: Option<u64>,

    pub prevouts: HashMap<OutPoint, TxOut>,
    pub is_mine: HashMap<ScriptBuf, BitcoinBip32Path>,
}

#[derive(Clone, Debug)]
pub struct ConfirmationTime {
    pub height: u32,
    pub time: u64,
}

impl ConfirmationTime {
    fn confirmations_at_tip(&self, chain_tip_height: u32) -> u32 {
        chain_tip_height
            .checked_sub(self.height)
            .map_or(0, |depth| depth + 1)
    }
}

/// Which of the coins a spendable figure counts.
enum Spend {
    /// Every one, whatever it is worth: a manual choice.
    All,
    /// Every one worth more than its own spend cost, the largest `max_inputs` of them with a cap.
    Spendable { max_inputs: Option<usize> },
}

/// What coins worth `values` leave for `target_addresses` at `feerate`, once the fee for spending
/// the ones `spend` counts is paid.
fn spendable_excess(
    values: &[u64],
    target_addresses: impl IntoIterator<Item = bitcoin::Address>,
    feerate: f32,
    spend: Spend,
) -> i64 {
    use super::coin_select::select_spendable;
    use bdk_coin_select::{
        Candidate, CoinSelector, Drain, FeeRate, Target, TargetFee, TargetOutputs,
        TR_KEYSPEND_TXIN_WEIGHT, TXOUT_BASE_WEIGHT,
    };

    let feerate = FeeRate::from_sat_per_vb(feerate);
    let target = Target {
        fee: TargetFee::from_feerate(feerate),
        outputs: TargetOutputs::fund_outputs(
            target_addresses
                .into_iter()
                .map(|addr| (TXOUT_BASE_WEIGHT + addr.script_pubkey().len() as u64 * 4, 0)),
        ),
    };
    let candidates = values
        .iter()
        .map(|&value| Candidate {
            input_count: 1,
            value,
            weight: TR_KEYSPEND_TXIN_WEIGHT,
            is_segwit: true,
        })
        .collect::<Vec<_>>();
    let cs = match spend {
        Spend::Spendable { max_inputs } => select_spendable(&candidates, feerate, max_inputs),
        Spend::All => {
            let mut cs = CoinSelector::new(&candidates);
            cs.select_all();
            cs
        }
    };
    cs.excess(target, Drain::NONE)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::bitcoin::send::test::chain_client;
    use bdk_chain::TxUpdate;
    use bitcoin::key::{Secp256k1, TweakedPublicKey};
    use bitcoin::{hashes::Hash, Amount, TxIn};
    use frostsnap_core::{schnorr_fun::fun::Point, tweak::AppTweak};

    #[test]
    fn a_pending_transaction_keeps_its_first_seen_and_owned_keychains() {
        let network = bitcoin::Network::Bitcoin;
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let (client, _handler) = chain_client(&db);
        let master_appkey =
            MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let mut wallet = CoordSuperWallet::load_or_init(db, network, client).unwrap();
        wallet.list_addresses(master_appkey);

        let receive = BitcoinBip32Path::external(NormalIndex::new(3).unwrap());
        let change = BitcoinBip32Path::internal(NormalIndex::new(3).unwrap());
        let tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([7; 32]), 0),
                ..Default::default()
            }],
            output: [receive, change]
                .map(|path| TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: crate::bitcoin::peek_spk(master_appkey, path),
                })
                .to_vec(),
        };
        let txid = tx.compute_txid();

        for seen_at in [1_000, 2_000] {
            let mut tx_update = TxUpdate::default();
            tx_update.txs = vec![Arc::new(tx.clone())];
            tx_update.seen_ats = [(txid, seen_at)].into();
            wallet
                .apply_update(bdk_electrum_streaming::Update {
                    tx_update,
                    last_active_indices: Default::default(),
                    chain_update: None,
                })
                .unwrap();
        }

        let listed = wallet.list_transactions(master_appkey);
        let listed = listed.iter().find(|t| t.txid == txid).unwrap();
        assert_eq!(listed.first_seen, Some(1_000));
        assert_eq!(listed.last_seen, Some(2_000));
        assert_eq!(
            listed.is_mine.get(&tx.output[0].script_pubkey),
            Some(&receive)
        );
        assert_eq!(
            listed.is_mine.get(&tx.output[1].script_pubkey),
            Some(&change),
            "change at the same index is told apart by its keychain"
        );
    }

    #[test]
    fn confirmation_count_is_derived_from_the_wallet_snapshot_tip() {
        let confirmation = ConfirmationTime {
            height: 100,
            time: 0,
        };

        assert_eq!(confirmation.confirmations_at_tip(100), 1);
        assert_eq!(confirmation.confirmations_at_tip(105), 6);
        assert_eq!(confirmation.confirmations_at_tip(99), 0);
    }

    #[test]
    fn wallet_descriptors_match_our_tweaking() {
        let master_appkey =
            MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let descriptors =
            CoordSuperWallet::descriptors_for_key(master_appkey, bitcoin::NetworkKind::Main);

        let (account_keychain, external_descriptor) = &descriptors[0];
        let xonly = AppTweak::Bitcoin(BitcoinBip32Path {
            account_keychain: *account_keychain,
            index: NormalIndex::new(42).unwrap(),
        })
        .derive_xonly_key(&master_appkey.to_xpub());

        let definite_descriptor = external_descriptor.at_derivation_index(42).unwrap();
        definite_descriptor
            .derived_descriptor(&Secp256k1::default())
            .unwrap()
            .to_string();

        let desc_spk = definite_descriptor.script_pubkey();

        assert_eq!(
            desc_spk,
            bitcoin::ScriptBuf::new_p2tr_tweaked(TweakedPublicKey::dangerous_assume_tweaked(
                xonly.into()
            )),
        );
    }

    /// Handing out an address past what the server watches has to widen the subscription at
    /// once, or a payment to it goes unseen until some later update widens it.
    #[test]
    fn sharing_an_address_widens_what_the_server_watches() {
        use bdk_electrum_streaming::ClientAction;
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let (client, mut handler) = chain_client(&db);
        let master_appkey =
            MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let mut wallet =
            CoordSuperWallet::load_or_init(db, bitcoin::Network::Bitcoin, client).unwrap();
        wallet.list_addresses(master_appkey);
        handler.drain_tracked();

        let far = 120; // past the server's window
        assert!(!wallet.mark_address_shared(master_appkey, far).unwrap());
        let asked = handler
            .drain_tracked()
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::AddDescriptor {
                    keychain,
                    next_index,
                    ..
                } if keychain == (master_appkey, BitcoinAccountKeychain::external()) => {
                    Some(next_index)
                }
                _ => None,
            })
            .max();
        assert_eq!(asked, Some(far + 1));
    }
}

#[cfg(test)]
mod address_rows_test {
    use super::*;
    use crate::bitcoin::send::test::Fixture;

    /// Rows read their scripts from the index, which derives them ahead of time. They must be
    /// the scripts a fresh derivation gives, and an address past the index's reach still has to
    /// come out right.
    #[test]
    fn address_rows_name_the_addresses_the_keys_derive() {
        let mut f = Fixture::new();
        f.wallet.mark_address_shared(f.master_appkey, 30).unwrap();
        for keychain in [
            BitcoinAccountKeychain::external(),
            BitcoinAccountKeychain::internal(),
        ] {
            for row in rows(&mut f, keychain) {
                let path = BitcoinBip32Path {
                    account_keychain: keychain,
                    index: NormalIndex::new(row.index).unwrap(),
                };
                let derived = crate::bitcoin::peek_spk(f.master_appkey, path);
                assert_eq!(
                    row.address.script_pubkey(),
                    derived,
                    "{keychain:?} #{}",
                    row.index
                );
            }
        }

        let far = LOOKAHEAD * 5;
        let info = f.wallet.address(f.master_appkey, far).unwrap();
        let derived = crate::bitcoin::peek_spk(
            f.master_appkey,
            BitcoinBip32Path::external(NormalIndex::new(far).unwrap()),
        );
        assert_eq!(info.address.script_pubkey(), derived);
    }

    fn rows(fixture: &mut Fixture, keychain: BitcoinAccountKeychain) -> Vec<AddressRow> {
        fixture
            .wallet
            .address_rows(fixture.master_appkey, keychain, [])
    }

    #[test]
    fn address_rows_lists_receive_and_change_separately() {
        let mut fixture = Fixture::new();
        fixture.fund_keychain(BitcoinAccountKeychain::external(), 1, 50_000, 1);
        fixture.fund_keychain(BitcoinAccountKeychain::internal(), 0, 7_000, 2);

        let receive = rows(&mut fixture, BitcoinAccountKeychain::external());
        let change = rows(&mut fixture, BitcoinAccountKeychain::internal());

        assert!(receive.iter().all(|row| row.external));
        assert!(change.iter().all(|row| !row.external));
        assert_eq!(
            receive.iter().map(|row| row.index).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            change.iter().map(|row| row.index).collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(receive[1].balance, 50_000);
        assert_eq!(
            change[0].balance, 7_000,
            "change is read from the change keychain"
        );
        for (keychain, list) in [
            (BitcoinAccountKeychain::external(), &receive),
            (BitcoinAccountKeychain::internal(), &change),
        ] {
            for row in list {
                let spk = crate::bitcoin::peek_spk(
                    fixture.master_appkey,
                    BitcoinBip32Path {
                        account_keychain: keychain,
                        index: NormalIndex::new(row.index).unwrap(),
                    },
                );
                assert_eq!(row.address.script_pubkey(), spk);
            }
        }
    }

    #[test]
    fn address_rows_count_transactions_and_balance() {
        let mut fixture = Fixture::new();
        let coin = fixture.fund_keychain(BitcoinAccountKeychain::external(), 0, 50_000, 1);
        fixture.spend_paying_unannounced_change(coin, 0, 30_000, 2);
        fixture.fund_keychain(BitcoinAccountKeychain::external(), 1, 5_000, 3);

        let receive = rows(&mut fixture, BitcoinAccountKeychain::external());
        assert_eq!((receive[0].tx_count, receive[0].balance), (2, 0));
        assert_eq!((receive[1].tx_count, receive[1].balance), (1, 5_000));
        assert!(receive[0].used && receive[1].used);

        let change = rows(&mut fixture, BitcoinAccountKeychain::internal());
        assert_eq!((change[0].tx_count, change[0].balance), (1, 30_000));
    }

    #[test]
    fn address_rows_count_frozen_coins_in_the_balance() {
        let mut fixture = Fixture::new();
        let coin = fixture.fund_keychain(BitcoinAccountKeychain::external(), 0, 50_000, 1);
        let master_appkey = fixture.master_appkey;
        fixture
            .wallet
            .set_coin_frozen(master_appkey, coin, true)
            .unwrap();

        let receive = rows(&mut fixture, BitcoinAccountKeychain::external());
        assert_eq!(receive[0].balance, 50_000, "a frozen coin is still owned");
    }

    #[test]
    fn address_rows_mark_the_change_address_a_send_would_use() {
        let mut fixture = Fixture::new();
        // Change landed on #1, so #0 is revealed but unused: a send reuses it before #2.
        fixture.fund_keychain(BitcoinAccountKeychain::internal(), 1, 5_000, 1);
        let change = rows(&mut fixture, BitcoinAccountKeychain::internal());
        assert_eq!(
            change
                .iter()
                .map(|row| (row.index, row.is_next))
                .collect::<Vec<_>>(),
            [(0, true), (1, false), (2, false)]
        );
    }

    #[test]
    fn address_rows_skip_change_a_signing_session_holds() {
        let mut fixture = Fixture::new();
        fixture.fund_keychain(BitcoinAccountKeychain::internal(), 1, 5_000, 1);
        // A send being signed holds #0, so the next send reveals #2 instead.
        let change = fixture.wallet.address_rows(
            fixture.master_appkey,
            BitcoinAccountKeychain::internal(),
            [0],
        );
        assert_eq!(
            change
                .iter()
                .map(|row| (row.index, row.is_next))
                .collect::<Vec<_>>(),
            [(0, false), (1, false), (2, true)]
        );
    }

    #[test]
    fn address_rows_mark_the_next_unused() {
        let mut fixture = Fixture::new();
        let fresh = rows(&mut fixture, BitcoinAccountKeychain::external());
        assert_eq!(fresh.len(), 1);
        assert!(fresh[0].is_next && !fresh[0].used);

        fixture.fund_keychain(BitcoinAccountKeychain::external(), 2, 1_000, 1);
        let receive = rows(&mut fixture, BitcoinAccountKeychain::external());
        assert_eq!(
            receive
                .iter()
                .map(|row| (row.index, row.used, row.is_next))
                .collect::<Vec<_>>(),
            [
                (0, false, false),
                (1, false, false),
                (2, true, false),
                (3, false, true)
            ],
            "every row up to and including the next one, the gap left unused"
        );
    }
}
