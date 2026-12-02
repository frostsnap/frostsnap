use super::{
    chain_sync::ChainClient,
    coins::FrozenCoins,
    forget::PendingDeletions,
    handed_out::{HandedOutChange, HandedOutChangeMutation},
    labels::Labels,
    send::CoinChoice,
};
use crate::persist::{Persist, Persisted};
use anyhow::{anyhow, Context, Result};
use bdk_chain::{
    bitcoin::{self, BlockHash, OutPoint, ScriptBuf, TxOut, Txid},
    indexed_tx_graph::{self},
    indexer::keychain_txout::{self, KeychainTxOutIndex},
    local_chain,
    miniscript::{Descriptor, DescriptorPublicKey},
    CanonicalizationParams, ChainPosition, CheckPoint, ConfirmationBlockTime, Indexer, Merge,
};
use frostsnap_core::{
    tweak::{BitcoinAccount, BitcoinAccountKeychain, BitcoinBip32Path, Keychain, NormalIndex},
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
    /// The user's labels, local to this database like freezes. See [`super::labels`].
    pub(super) labels: Persisted<Labels>,
    /// Wallet deletions begun and not finished. See [`super::forget`].
    pub(super) pending_deletions: Persisted<PendingDeletions>,
    /// Change addresses the user handed out. See [`super::handed_out`].
    pub(super) handed_out_change: Persisted<HandedOutChange>,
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
        let labels = Persisted::new(&mut *db_, ()).context("loading labels from the database")?;
        let pending_deletions = Persisted::new(&mut *db_, ())
            .context("loading pending wallet deletions from the database")?;
        let handed_out_change = Persisted::new(&mut *db_, ())
            .context("loading handed-out change addresses from the database")?;
        drop(db_);

        Ok(Self {
            tx_graph,
            chain,
            frozen,
            labels,
            pending_deletions,
            handed_out_change,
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
        // A deletion that couldn't finish once the key was gone finishes before the wallet is
        // used again, as when the user restores it, so the deleted wallet's labels never show.
        if let Err(err) = self.finish_gone_deletion(master_appkey) {
            tracing::error!(
                err = err.to_string(),
                "Finishing the deletion of a wallet whose key is gone failed"
            );
        }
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
            self.mark_handed_out_change_used(master_appkey);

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
    pub(super) fn resync_monitoring(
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
        let spk = super::peek_spk(master_appkey, path);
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

    /// Reveal the receive address `derivation_index`, which the user is handing out. Returns
    /// whether it was revealed already.
    pub fn mark_address_shared(
        &mut self,
        master_appkey: MasterAppkey,
        derivation_index: u32,
    ) -> Result<bool> {
        let path = BitcoinBip32Path::external(
            NormalIndex::new(derivation_index).ok_or(anyhow!("not a normal index"))?,
        );
        self.hand_out_address(master_appkey, path)
    }

    /// Reveal the address at `path`, which the user is handing out, a receive address or a
    /// change address. A change address is also marked used, so no send pays its change there.
    /// Returns whether the address was revealed already.
    pub fn hand_out_address(
        &mut self,
        master_appkey: MasterAppkey,
        path: BitcoinBip32Path,
    ) -> Result<bool> {
        let index = path.index.to_u32();
        let revealed = self.reveal_to(master_appkey, path.account_keychain, index)?;
        if path.account_keychain.keychain == Keychain::Internal {
            self.mark_change_used(master_appkey, index)?;
        }
        Ok(!revealed)
    }

    /// Mark change address `index` used, so `commit_send`, which reuses a revealed change
    /// address nothing has paid, never picks it. The index keeps the mark in memory only, so the
    /// mark is written first, and each launch marks the address used again.
    pub(super) fn mark_change_used(
        &mut self,
        master_appkey: MasterAppkey,
        index: u32,
    ) -> Result<()> {
        let add = HandedOutChangeMutation::Add {
            key: master_appkey,
            index,
        };
        let mut db = self.db.lock().unwrap();
        self.handed_out_change
            .persist_update(&mut db, vec![add.clone()])?;
        drop(db);
        self.handed_out_change.MUTATE_NO_PERSIST().apply(add);
        let _ = self
            .tx_graph
            .MUTATE_NO_PERSIST()
            .index
            .mark_used((master_appkey, BitcoinAccountKeychain::internal()), index);
        Ok(())
    }

    /// Lift the used mark of every change address of `master_appkey` the user handed out, for a
    /// deleted wallet whose marks are forgotten, as a launch would find them.
    pub(super) fn unmark_handed_out_change(&mut self, master_appkey: MasterAppkey) {
        let handed_out = self
            .handed_out_change
            .of_wallet(master_appkey)
            .collect::<Vec<_>>();
        let index = &mut self.tx_graph.MUTATE_NO_PERSIST().index;
        for change in handed_out {
            let _ = index.unmark_used((master_appkey, BitcoinAccountKeychain::internal()), change);
        }
    }

    /// Mark used every change address of `master_appkey` the user handed out, since the index
    /// forgets such marks at every launch.
    fn mark_handed_out_change_used(&mut self, master_appkey: MasterAppkey) {
        let handed_out = self
            .handed_out_change
            .of_wallet(master_appkey)
            .collect::<Vec<_>>();
        let index = &mut self.tx_graph.MUTATE_NO_PERSIST().index;
        for change in handed_out {
            let _ = index.mark_used((master_appkey, BitcoinAccountKeychain::internal()), change);
        }
    }

    /// Reveal the addresses of `keychain` up to `index`, for addresses handed out. Returns whether
    /// anything was revealed.
    ///
    /// The reveal is worked out on a copy of the index, with every coin the wallet already holds
    /// at the newly derived scripts. Such a coin can sit far enough out to move the frontier
    /// again, so the copy is indexed until nothing more turns up. All of it is written in one go
    /// before the wallet's index takes the copy's place. A write the database refuses changes
    /// nothing, so trying again reveals all of it, and the next launch never offers an address
    /// already handed out. The chain source then watches from the new frontier, since an address
    /// far past the last one revealed is outside the window it watches.
    pub fn reveal_to(
        &mut self,
        master_appkey: MasterAppkey,
        keychain: BitcoinAccountKeychain,
        index: u32,
    ) -> Result<bool> {
        self.lazily_initialize_key(master_appkey);
        let keychain_id = (master_appkey, keychain);
        let last = self.tx_graph.index.last_revealed_index(keychain_id);
        if last.is_some_and(|last| last >= index) {
            return Ok(false);
        }
        let mut revealed = self.tx_graph.index.clone();
        let (_, mut changeset) = revealed
            .reveal_to_target(keychain_id, index)
            .ok_or(anyhow!("keychain doesn't exist"))?;
        let graph = self.tx_graph.graph();
        loop {
            let mut found = keychain_txout::ChangeSet::default();
            for tx in graph.full_txs() {
                found.merge(revealed.index_tx(&tx));
            }
            for (outpoint, txout) in graph.floating_txouts() {
                found.merge(revealed.index_txout(outpoint, txout));
            }
            if found.is_empty() {
                break;
            }
            changeset.merge(found);
        }
        let write = WalletIndexedTxGraphChangeSet {
            indexer: changeset,
            ..Default::default()
        };
        let mut db = self.db.lock().unwrap();
        self.tx_graph.mutate(&mut db, |_| Ok(((), write)))?;
        drop(db);
        self.tx_graph.MUTATE_NO_PERSIST().index = revealed;
        self.resync_monitoring(HashMap::new());
        Ok(true)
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

    /// A reveal the database refused moves nothing in memory, so sharing the address again
    /// reveals it for real, and a restart finds it handed out.
    #[test]
    fn a_retried_share_keeps_its_reveal_after_a_restart() {
        use crate::bitcoin::send::test::Fixture;
        let mut f = Fixture::on_disk();
        f.refuse_writes(true);
        assert!(f.wallet.mark_address_shared(f.master_appkey, 0).is_err());
        f.refuse_writes(false);
        assert!(
            !f.wallet.mark_address_shared(f.master_appkey, 0).unwrap(),
            "the refused share left the address unshared"
        );
        f.restart();
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 1);
    }

    /// An address shared far past the last one revealed, as Check address can find one, is
    /// watched from then on. A payment to an address the chain source doesn't watch would never
    /// arrive in the wallet.
    #[test]
    fn an_address_shared_far_out_is_watched() {
        use crate::bitcoin::send::test::Fixture;
        use bdk_electrum_streaming::ClientAction;
        let mut f = Fixture::new();
        f.handler.drain_tracked();
        f.wallet.mark_address_shared(f.master_appkey, 120).unwrap();
        let watched_from = f
            .handler
            .drain_tracked()
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::AddDescriptor {
                    keychain,
                    next_index,
                    ..
                } if keychain == (f.master_appkey, BitcoinAccountKeychain::external()) => {
                    Some(next_index)
                }
                _ => None,
            })
            .max();
        assert_eq!(watched_from, Some(121));
    }

    /// Revealing an address can show coins further out. A payment at a newly derived script
    /// moves the frontier, which can show another payment past that one. Every such coin is the
    /// wallet's at once and stays the wallet's after a restart, whatever order the graph is read
    /// in.
    #[test]
    fn coins_found_past_a_reveal_survive_a_restart() {
        use crate::bitcoin::send::test::Fixture;
        let mut f = Fixture::on_disk();
        let path = |index| BitcoinBip32Path::external(NormalIndex::new(index).unwrap());
        let farthest = f.fund_paths(&[(path(0), 10_000), (path(3200), 30_000)], 100);
        let farther = f.fund_paths(&[(path(1), 10_000), (path(2400), 20_000)], 101);
        let found = [OutPoint::new(farther, 1), OutPoint::new(farthest, 1)];
        let unspent = |f: &mut Fixture| {
            f.wallet
                .unspent(f.master_appkey)
                .into_iter()
                .map(|(_, utxo)| utxo.outpoint)
                .collect::<BTreeSet<_>>()
        };
        assert!(found.iter().all(|coin| !unspent(&mut f).contains(coin)));

        f.wallet.mark_address_shared(f.master_appkey, 1500).unwrap();
        assert!(found.iter().all(|coin| unspent(&mut f).contains(coin)));

        f.restart();
        assert!(
            found.iter().all(|coin| unspent(&mut f).contains(coin)),
            "the frontier the coins moved is on disk"
        );
    }

    /// A reveal can turn up a coin further out that moves the frontier again. The reveal and the
    /// frontier it reaches are written as one, so a database that refuses the second part
    /// changes nothing, and trying again reveals all of it and watches from the new frontier.
    #[test]
    fn a_reveal_whose_discoveries_fail_to_save_is_retried_whole() {
        use crate::bitcoin::send::test::Fixture;
        use bdk_electrum_streaming::ClientAction;
        let mut f = Fixture::on_disk();
        let path = |index| BitcoinBip32Path::external(NormalIndex::new(index).unwrap());
        f.fund_paths(&[(path(0), 10_000), (path(2400), 20_000)], 100);
        f.handler.drain_tracked();
        let db = f.wallet.db.clone();
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_far_reveal BEFORE INSERT ON bdk_descriptor_last_revealed \
                 WHEN NEW.last_revealed > 1500 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        assert!(f.wallet.mark_address_shared(f.master_appkey, 1500).is_err());
        assert_eq!(
            f.wallet.next_address(f.master_appkey).index,
            1,
            "nothing moved"
        );

        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER refuse_far_reveal")
            .unwrap();
        f.wallet.mark_address_shared(f.master_appkey, 1500).unwrap();
        let watched_from = f
            .handler
            .drain_tracked()
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::AddDescriptor {
                    keychain,
                    next_index,
                    ..
                } if keychain == (f.master_appkey, BitcoinAccountKeychain::external()) => {
                    Some(next_index)
                }
                _ => None,
            })
            .max();
        assert_eq!(watched_from, Some(2401));
        f.restart();
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 2401);
    }

    /// A change address handed out by hand is marked used, so no send pays its change there,
    /// and the mark is written, so it holds after a restart whatever happens to the label.
    #[test]
    fn a_handed_out_change_address_is_never_taken_as_change() {
        use crate::bitcoin::{labels::LabelRef, send::test::Fixture};
        let mut f = Fixture::on_disk();
        f.fund(0, 100_000, 100);
        let change = BitcoinBip32Path::internal(NormalIndex::new(0).unwrap());
        let address = bitcoin::Address::from_script(
            &crate::bitcoin::peek_spk(f.master_appkey, change),
            f.wallet.network,
        )
        .unwrap()
        .to_string();
        f.wallet
            .set_label(
                f.master_appkey,
                LabelRef::Addr(address.clone()),
                "Refund from Bob",
            )
            .unwrap();
        f.wallet.hand_out_address(f.master_appkey, change).unwrap();
        let is_used = |f: &Fixture| {
            f.wallet
                .tx_graph
                .index
                .is_used((f.master_appkey, BitcoinAccountKeychain::internal()), 0)
        };
        assert!(is_used(&f));
        // Even a label an import clears since leaves the mark, which is written.
        f.wallet
            .set_label(f.master_appkey, LabelRef::Addr(address), "")
            .unwrap();
        f.restart();
        f.wallet.list_addresses(f.master_appkey);
        assert!(is_used(&f), "the mark is on disk");
    }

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
}
