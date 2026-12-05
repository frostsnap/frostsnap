//! Coin control: the unspent coins a key holds, as the user sees them, and the ones the user has
//! frozen.
//!
//! Freezing keeps a coin apart. A coin of known provenance the user does not want linked to the
//! rest, dust sent to trace them, savings set aside — spending any of them alongside other coins
//! links them on-chain, irreversibly. So a frozen coin is not spent until the user unfreezes it:
//! automatic coin selection, the gap-stranded rescue, whole-wallet consolidation and fee bumps
//! (see [`super::fee_bump`]) all leave it where it is, a plan that names it is refused, and so is
//! a PSBT or built transaction that spends a frozen coin or replaces a wallet transaction paying
//! a frozen coin (see [`CoordSuperWallet::template_from_psbt`], [`CoordSuperWallet::frozen_input`]
//! and [`CoordSuperWallet::frozen_replaced_coin`]). A signing session already under way when a
//! coin is frozen stays active because the devices already hold its transaction, and the user can
//! cancel the session.
//!
//! Freezing is a preference of this app's database and nothing else. It is not part of a key's
//! backup and is not shared with another coordinator holding the same key: restore the key
//! elsewhere and every coin is spendable again.

use super::wallet::{ConfirmationTime, CoordSuperWallet, KeychainId, PsbtValidationError};
use crate::persist::{Persist, SqlTxid};
use anyhow::{anyhow, Result};
use bdk_chain::{
    bitcoin::{self, OutPoint, Psbt, Txid},
    rusqlite_impl::migrate_schema,
    CanonicalizationParams, ChainPosition, ConfirmationBlockTime, FullTxOut,
};
use frostsnap_core::{
    bitcoin_transaction::TransactionTemplate,
    tweak::{BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use rusqlite::params;
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    sync::Arc,
};
use tracing::{event, Level};

/// The largest coin flagged as a possible dust attack, in sats: Sparrow's fixed cutoff. It is a
/// heuristic, not a fee calculation.
pub const DUST_ATTACK_MAX_SATS: u64 = 1_000;

/// One unspent coin of a key, described for the coin list.
#[derive(Clone, Debug)]
pub struct Coin {
    pub outpoint: OutPoint,
    pub value: u64,
    pub path: BitcoinBip32Path,
    pub address: bitcoin::Address,
    /// `None` while the coin's transaction is unconfirmed.
    pub confirmation: Option<ConfirmationTime>,
    pub frozen: bool,
    /// At most [`DUST_ATTACK_MAX_SATS`], on an address that has received more than once, and
    /// paid by a transaction with an input from outside this wallet. Someone sends such a coin
    /// hoping the wallet spends it alongside others, which links them on-chain.
    pub possible_dust_attack: bool,
}

/// A frozen coin a transaction would spend or drop through replacement, formatted for a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrozenSpend {
    pub outpoint: OutPoint,
    /// The coin's value and address, the two things the coin list shows it by. Taken from the
    /// wallet's own record of the coin, not from the transaction that claims to spend it. `None`
    /// only if the wallet no longer has the coin's transaction.
    pub shown_as: Option<(u64, bitcoin::Address)>,
}

/// "1,234,567 sats at bc1q w508 … 7kv8 f3t4": the value, and the address shortened as the coin
/// list shortens it — the user finds the coin on that list to unfreeze it, and the list never
/// shows an outpoint. A coin the wallet has lost the transaction of is named by its outpoint.
impl fmt::Display for FrozenSpend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.shown_as {
            Some((value, address)) => write!(
                f,
                "{} sats at {}",
                super::send::group_digits(*value),
                short_address(&address.to_string())
            ),
            None => write!(f, "{}", self.outpoint),
        }
    }
}

/// The app's `shortAddress`: eight characters from each end, in groups of four.
fn short_address(address: &str) -> String {
    const KEEP: usize = 8;
    let grouped = |part: &str| {
        part.as_bytes()
            .chunks(4)
            .map(|group| String::from_utf8_lossy(group).into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    };
    if address.len() <= KEEP * 2 {
        return grouped(address);
    }
    format!(
        "{} … {}",
        grouped(&address[..KEEP]),
        grouped(&address[address.len() - KEEP..])
    )
}

/// The outpoints the user has frozen.
///
/// Keyed by outpoint alone, not by key: an outpoint names one coin, and each network has its own
/// database. A row outlives the coin being spent — only unspent coins are ever listed or selected,
/// so it costs nothing, and a reorg that drops the spend brings the coin back still frozen.
#[derive(Debug, Default)]
pub struct FrozenCoins {
    outpoints: BTreeSet<OutPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrozenCoinsMutation {
    Freeze(OutPoint),
    Unfreeze(OutPoint),
}

impl FrozenCoins {
    pub fn is_empty(&self) -> bool {
        self.outpoints.is_empty()
    }

    pub fn contains(&self, outpoint: &OutPoint) -> bool {
        self.outpoints.contains(outpoint)
    }

    fn apply(&mut self, mutation: FrozenCoinsMutation) {
        match mutation {
            FrozenCoinsMutation::Freeze(outpoint) => self.outpoints.insert(outpoint),
            FrozenCoinsMutation::Unfreeze(outpoint) => self.outpoints.remove(&outpoint),
        };
    }
}

impl Persist<rusqlite::Connection> for FrozenCoins {
    type Update = Vec<FrozenCoinsMutation>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> Result<()> {
        const SCHEMA_NAME: &str = "frostsnap_frozen_coins";
        const MIGRATIONS: &[&str] = &[
            // Version 0
            "CREATE TABLE IF NOT EXISTS fs_frozen_coins ( \
                txid TEXT NOT NULL, \
                vout INTEGER NOT NULL, \
                PRIMARY KEY (txid, vout) \
            )",
        ];

        let db_tx = conn.transaction()?;
        migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    /// A row that does not decode fails the load rather than being skipped: skipping it would
    /// quietly unfreeze a coin the user froze, and the next automatic send could spend it.
    fn load(conn: &mut rusqlite::Connection, _: Self::LoadParams) -> Result<Self> {
        let mut stmt = conn.prepare("SELECT txid, vout FROM fs_frozen_coins")?;
        let outpoints = stmt
            .query_map([], |row| {
                Ok(OutPoint {
                    txid: row.get::<_, SqlTxid>(0)?.0,
                    vout: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { outpoints })
    }

    fn persist_update(&self, conn: &mut rusqlite::Connection, update: Self::Update) -> Result<()> {
        for mutation in update {
            match mutation {
                FrozenCoinsMutation::Freeze(outpoint) => conn.execute(
                    "INSERT OR IGNORE INTO fs_frozen_coins (txid, vout) VALUES (?1, ?2)",
                    params![SqlTxid(outpoint.txid), outpoint.vout],
                )?,
                FrozenCoinsMutation::Unfreeze(outpoint) => conn.execute(
                    "DELETE FROM fs_frozen_coins WHERE txid = ?1 AND vout = ?2",
                    params![SqlTxid(outpoint.txid), outpoint.vout],
                )?,
            };
        }
        Ok(())
    }
}

impl CoordSuperWallet {
    /// Every unspent coin of the key, for the coin list: unconfirmed first, then newest
    /// confirmation first, ties broken by outpoint so the order does not shuffle between rebuilds.
    pub fn list_coins(&mut self, master_appkey: MasterAppkey) -> Vec<Coin> {
        let unspent = self.unspent(master_appkey);
        // Counting receipts walks the key's whole history, which only a small coin needs.
        let any_small = unspent
            .iter()
            .any(|(_, utxo)| utxo.txout.value.to_sat() <= DUST_ATTACK_MAX_SATS);
        let receipts = if any_small {
            self.receipts_per_address(master_appkey)
        } else {
            HashMap::new()
        };
        let mut coins = unspent
            .into_iter()
            .map(|(keychain_index, utxo)| Coin {
                possible_dust_attack: self.is_possible_dust_attack(
                    master_appkey,
                    utxo.txout.value.to_sat(),
                    utxo.outpoint.txid,
                    receipts.get(&keychain_index).copied().unwrap_or(0),
                ),
                outpoint: utxo.outpoint,
                value: utxo.txout.value.to_sat(),
                path: bip32_path(keychain_index),
                address: bitcoin::Address::from_script(&utxo.txout.script_pubkey, self.network)
                    .expect("a taproot script has an address form"),
                confirmation: match utxo.chain_position {
                    ChainPosition::Confirmed { anchor, .. } => Some(ConfirmationTime {
                        height: anchor.block_id.height,
                        time: anchor.confirmation_time,
                    }),
                    ChainPosition::Unconfirmed { .. } => None,
                },
                frozen: self.is_frozen(&utxo.outpoint),
            })
            .collect::<Vec<_>>();
        coins.sort_by_key(|coin| {
            let newest_first = coin.confirmation.as_ref().map(|c| Reverse(c.height));
            (newest_first, coin.outpoint)
        });
        coins
    }

    /// Freeze a coin, or lift a freeze.
    ///
    /// Freezing must name an unspent coin of this key: a freeze is something the user sees in the
    /// coin list, and one stored against a coin the list never shows would protect nothing while
    /// looking like it does. Lifting a freeze restricts nothing, so it is allowed for any outpoint
    /// and does nothing when there is no freeze to lift.
    pub fn set_coin_frozen(
        &mut self,
        master_appkey: MasterAppkey,
        outpoint: OutPoint,
        frozen: bool,
    ) -> Result<()> {
        if frozen
            && !self
                .unspent(master_appkey)
                .iter()
                .any(|(_, utxo)| utxo.outpoint == outpoint)
        {
            return Err(anyhow!("{outpoint} is not an unspent coin of this wallet"));
        }
        let mutation = if frozen {
            FrozenCoinsMutation::Freeze(outpoint)
        } else {
            FrozenCoinsMutation::Unfreeze(outpoint)
        };
        // Written before the set changes, and written even when the set already agrees, so the
        // two only ever differ for the length of a write. Changing the set first would let a
        // failed unfreeze free a coin the database and the coin list still call frozen, and a
        // failed freeze show as one until the next launch quietly dropped it. Both writes are
        // idempotent, so a repeat costs nothing.
        let mut db = self.db.lock().unwrap();
        self.frozen.persist_update(&mut *db, vec![mutation])?;
        self.frozen.MUTATE_NO_PERSIST().apply(mutation);
        Ok(())
    }

    pub(super) fn is_frozen(&self, outpoint: &OutPoint) -> bool {
        self.frozen.contains(outpoint)
    }

    /// Sparrow's rule for a possible dust attack: a coin of at most [`DUST_ATTACK_MAX_SATS`], on
    /// an address that has received more than once (`receipts`, spent coins included), paid by a
    /// transaction with an input from outside this wallet. An attacker picks an address that is
    /// already public, whether or not its first coin has moved. Like Sparrow, the rule doesn't
    /// look at the order of receipts, so once an address is reused every small coin on it is
    /// flagged. The last clause keeps the wallet's own small payments to itself from raising the
    /// flag.
    fn is_possible_dust_attack(
        &self,
        master_appkey: MasterAppkey,
        value: u64,
        txid: Txid,
        receipts: usize,
    ) -> bool {
        value <= DUST_ATTACK_MAX_SATS
            && receipts > 1
            && !self.paid_by_this_wallet(master_appkey, txid)
    }

    /// How many outputs each of the key's addresses has received, spent ones included, counting
    /// only transactions the wallet holds as canonical, so a replaced payment counts once.
    fn receipts_per_address(
        &self,
        master_appkey: MasterAppkey,
    ) -> HashMap<(KeychainId, u32), usize> {
        let outpoints = self
            .tx_graph
            .index
            .keychain_outpoints_in_range(Self::key_index_range(master_appkey));
        let mut receipts = HashMap::new();
        for (keychain_index, _) in self.tx_graph.graph().filter_chain_txouts(
            self.chain.as_ref(),
            self.chain.tip().block_id(),
            CanonicalizationParams::default(),
            outpoints,
        ) {
            *receipts.entry(keychain_index).or_default() += 1;
        }
        receipts
    }

    /// Whether every input of `txid` spends a coin of `master_appkey`. Nobody else chose such a
    /// payment, so it cannot be bait.
    ///
    /// Only this key counts, not every key in the app: the index holds a key's coins only once
    /// something has read that key since launch, so an app-wide check would flag a payment from
    /// another wallet or not depending on which wallets were opened first.
    fn paid_by_this_wallet(&self, master_appkey: MasterAppkey, txid: Txid) -> bool {
        let Some(tx) = self.tx_graph.graph().get_tx(txid) else {
            return false;
        };
        tx.input.iter().all(|input| {
            self.tx_graph
                .index
                .txout(input.previous_output)
                .is_some_and(|(((key, _), _), _)| key == master_appkey)
        })
    }

    /// Read a PSBT `master_appkey` is asked to sign, refusing any transaction that spends a frozen
    /// coin or replaces a wallet transaction paying a frozen coin.
    ///
    /// A PSBT is built elsewhere, often by a watch-only wallet that knows nothing of this app's
    /// freezes, and the signing device shows where the money goes rather than which coins fund the
    /// spend. Reading the PSBT here catches frozen coins before review. Every input is checked,
    /// not only the inputs this key signs, because a frozen outpoint is always a coin this app
    /// holds and replacing a conflicting wallet transaction would end its coin's freeze too.
    pub fn template_from_psbt(
        &mut self,
        psbt: &Psbt,
        master_appkey: MasterAppkey,
    ) -> Result<TransactionTemplate, PsbtValidationError> {
        // Read for this key, so tracked from here on, as every read of a key is: signing it
        // later asks that the wallet track the key, and a PSBT can be the first thing to read it.
        self.lazily_initialize_key(master_appkey);
        let template = TransactionTemplate::from_psbt(psbt, &[master_appkey])?;
        if let Some(frozen) = self.frozen_input(&template) {
            event!(
                Level::DEBUG,
                outpoint = frozen.outpoint.to_string(),
                "refusing a PSBT that spends a frozen coin"
            );
            return Err(PsbtValidationError::Other(format!(
                "This PSBT spends the frozen coin of {frozen}. To sign this PSBT, unfreeze \
                 the coin on the Coins page."
            )));
        }
        if let Some(frozen) = self.frozen_replaced_coin(&template) {
            event!(
                Level::DEBUG,
                outpoint = frozen.outpoint.to_string(),
                "refusing a PSBT that would replace a transaction paying a frozen coin"
            );
            return Err(PsbtValidationError::Other(format!(
                "This PSBT would replace a transaction that pays the frozen coin of {frozen}, \
                 ending the freeze. To sign this PSBT, unfreeze the coin on the Coins page."
            )));
        }
        Ok(template)
    }

    /// The first coin `template` spends that is frozen now, if any.
    ///
    /// For a transaction already built — committed by [`Self::commit_send`] or read from a PSBT —
    /// and about to be signed: it was checked when it was built, but a coin can be frozen between
    /// building and signing. Every input is checked, for the reason
    /// [`Self::template_from_psbt`] gives.
    pub fn frozen_input(&self, template: &TransactionTemplate) -> Option<FrozenSpend> {
        let outpoint = template
            .inputs()
            .iter()
            .map(|input| input.outpoint())
            .find(|outpoint| self.is_frozen(outpoint))?;
        Some(self.describe_frozen(outpoint))
    }

    /// The first unspent frozen coin `template` would drop by replacing an unconfirmed canonical
    /// transaction in this wallet, or `None` when no unconfirmed conflict would end a freeze.
    ///
    /// Any transaction that spends an input already spent by an unconfirmed canonical wallet
    /// transaction conflicts with that wallet transaction and with every unconfirmed canonical
    /// descendant of the conflict. Signing a replacement would drop those transactions and end the
    /// freeze on any unspent frozen coin they pay. Confirmed transactions cannot be replaced,
    /// spent outputs already have no live freeze to end, and a template matching an existing
    /// transaction once scriptSigs and witnesses are stripped does not conflict with that
    /// transaction.
    pub fn frozen_replaced_coin(&self, template: &TransactionTemplate) -> Option<FrozenSpend> {
        if self.frozen.is_empty() {
            return None;
        }
        let graph = self.tx_graph.graph();
        if template
            .inputs()
            .iter()
            .all(|input| graph.outspends(input.outpoint()).is_empty())
        {
            return None;
        }
        let unsigned = template.to_rust_bitcoin_tx();
        let has_conflict = template.inputs().iter().any(|input| {
            graph.outspends(input.outpoint()).iter().any(|&spender| {
                graph
                    .get_tx(spender)
                    .is_none_or(|tx| !same_unsigned_tx(&unsigned, &tx))
            })
        });
        if !has_conflict {
            return None;
        }
        // Confirmed transactions cannot be replaced, and in `bdk_chain` a confirmed descendant
        // anchors its ancestors as confirmed too, so every canonical descendant of an unconfirmed
        // conflict (and every canonical spend of its outputs) is also unconfirmed.
        let unconfirmed: HashMap<Txid, Arc<bitcoin::Transaction>> = graph
            .list_canonical_txs(
                self.chain.as_ref(),
                self.chain.tip().block_id(),
                CanonicalizationParams::default(),
            )
            .filter(|canonical| !canonical.chain_position.is_confirmed())
            .map(|canonical| (canonical.tx_node.txid, canonical.tx_node.tx))
            .collect();
        if unconfirmed.is_empty() {
            return None;
        }
        let is_unconfirmed_conflict = |txid: Txid| {
            unconfirmed
                .get(&txid)
                .is_some_and(|tx| !same_unsigned_tx(&unsigned, tx))
        };
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        for input in template.inputs() {
            for &conflict in graph.outspends(input.outpoint()) {
                if is_unconfirmed_conflict(conflict) && seen.insert(conflict) {
                    queue.push_back(conflict);
                }
            }
        }
        while let Some(conflict) = queue.pop_front() {
            let tx = &unconfirmed[&conflict];
            for (vout, _) in (0u32..).zip(&tx.output) {
                let outpoint = OutPoint::new(conflict, vout);
                if self.is_frozen(&outpoint)
                    && !graph
                        .outspends(outpoint)
                        .iter()
                        .any(|spender| unconfirmed.contains_key(spender))
                {
                    return Some(self.describe_frozen(outpoint));
                }
            }
            for (_, spenders) in graph.tx_spends(conflict) {
                for &spender in spenders {
                    if is_unconfirmed_conflict(spender) && seen.insert(spender) {
                        queue.push_back(spender);
                    }
                }
            }
        }
        None
    }

    fn describe_frozen(&self, outpoint: OutPoint) -> FrozenSpend {
        let shown_as = self.get_txout(outpoint).and_then(|txout| {
            let address = bitcoin::Address::from_script(&txout.script_pubkey, self.network).ok()?;
            Some((txout.value.to_sat(), address))
        });
        FrozenSpend { outpoint, shown_as }
    }

    /// Every unspent coin of the key, frozen or not, in the indexer's terms — the one query each
    /// view of the key's coins is cut from, so the planner, the spendable figure and the coin list
    /// cannot disagree about what the wallet holds.
    pub(super) fn unspent(
        &mut self,
        master_appkey: MasterAppkey,
    ) -> Vec<((KeychainId, u32), FullTxOut<ConfirmationBlockTime>)> {
        self.lazily_initialize_key(master_appkey);
        self.tx_graph
            .graph()
            .filter_chain_unspents(
                self.chain.as_ref(),
                self.chain.tip().block_id(),
                CanonicalizationParams::default(),
                self.tx_graph
                    .index
                    .keychain_outpoints_in_range(Self::key_index_range(master_appkey)),
            )
            .collect()
    }

    /// The coins the wallet may spend without being told which: every unspent coin of the key
    /// that the user has not frozen.
    pub(super) fn unfrozen_unspent(
        &mut self,
        master_appkey: MasterAppkey,
    ) -> Vec<((KeychainId, u32), FullTxOut<ConfirmationBlockTime>)> {
        let mut coins = self.unspent(master_appkey);
        coins.retain(|(_, utxo)| !self.is_frozen(&utxo.outpoint));
        coins
    }
}

pub(super) fn bip32_path(((_, account_keychain), index): (KeychainId, u32)) -> BitcoinBip32Path {
    BitcoinBip32Path {
        account_keychain,
        index: NormalIndex::new(index).expect("bdk never derives a hardened index"),
    }
}

/// Whether `tx` matches `unsigned` once `script_sig` and `witness` data are ignored.
///
/// `TransactionTemplate` does not carry `script_sig`s, so a transaction with a finalized foreign
/// non-Taproot input gets a different `txid` from `template.txid()` even though re-signing this
/// wallet's Taproot inputs changes only witnesses and produces the same transaction.
///
/// The owner of a foreign legacy input can sign it again at any time, which changes the
/// transaction's `txid` and so ends a freeze on one of its outputs. Refusing to sign here
/// couldn't stop that, because a Taproot signature doesn't cover other inputs' `script_sig`s and
/// the owner can reuse the signatures already given.
fn same_unsigned_tx(unsigned: &bitcoin::Transaction, tx: &bitcoin::Transaction) -> bool {
    unsigned.version == tx.version
        && unsigned.lock_time == tx.lock_time
        && unsigned.output == tx.output
        && unsigned.input.len() == tx.input.len()
        && unsigned
            .input
            .iter()
            .zip(&tx.input)
            .all(|(a, b)| a.previous_output == b.previous_output && a.sequence == b.sequence)
}
