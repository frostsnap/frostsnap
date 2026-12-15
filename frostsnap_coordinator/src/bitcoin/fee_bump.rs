//! Fee bumping: getting a pending transaction confirmed sooner by paying more for it.
//!
//! A bump replaces the transaction under BIP125. The replacement spends the same coins, so only
//! one of the two can ever confirm, and nodes take the replacement only if it pays for the
//! bandwidth the original already used. It either pays the same recipients a higher fee or, to
//! cancel, pays everything back to this wallet.
//!
//! A transaction this wallet can't replace, such as a payment it received, can still be sped up
//! by spending one of its outputs with a child that pays for both (CPFP). A miner can take the
//! child only with its parent, so what counts is the rate of the two together.
//!
//! Like a send (see [`super::send`]), a bump is planned and then committed. Planning only reads
//! the wallet, so the fee picker can re-plan at every rate, and committing is where a change
//! address is taken. Which bumps a transaction allows is decided here and nowhere else: the app
//! offers what [`CoordSuperWallet::fee_bump_options`] returns.

mod cpfp;
mod package;
mod plan;
mod refusal;
mod replace;
#[cfg(test)]
mod test;

pub use plan::{FeeBumpKind, FeeBumpPlan};
use plan::{PlannedInput, PlannedOutput};
pub use refusal::{BumpRefusal, FeeBumpError};

use super::{coins::bip32_path, wallet::CoordSuperWallet};
use anyhow::{anyhow, Result};
use bdk_chain::{
    bitcoin::{
        absolute::LockTime, transaction::Version, Amount, ScriptBuf, Transaction, TxIn, TxOut,
        Txid, Witness,
    },
    tx_graph::TxGraph,
    CanonicalizationParams, ConfirmationBlockTime,
};
use bdk_coin_select::TR_DUST_RELAY_MIN_VALUE;
use frostsnap_core::{
    bitcoin_transaction::{LocalSpk, PushInput, TransactionTemplate},
    tweak::{BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use std::{collections::HashMap, sync::Arc};

/// Every transaction in the wallet's current view of the chain, and whether it confirmed.
type Live = HashMap<Txid, (Arc<Transaction>, bool)>;

/// The smallest output a bump creates. Below this a taproot output is dust, which nodes refuse to
/// relay, so a smaller remainder goes to the fee instead.
const DUST: u64 = TR_DUST_RELAY_MIN_VALUE;

/// A feerate in sats per 1000 vB, the unit Bitcoin Core prices in. Every fee here is whole-sat
/// integer arithmetic rounded up the way a node rounds it, so a plan's fee never falls a sat
/// short of the rate it was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SatPerKvb(u64);

impl SatPerKvb {
    /// The app speaks sat/vB as a float. Rounding up keeps every fee at or above the rate asked
    /// for, except within float noise of a whole sat/kvB, where the rate meant that one: `1.1`
    /// arrives as `1.1000000000000001`, and a rate that crossed the bridge as an `f32`, as the
    /// fee picker's does, is off by up to six parts in a hundred million.
    fn from_sat_per_vb(rate: f64) -> Self {
        let kvb = rate * 1000.0;
        let nearest = kvb.round();
        let kvb = if (kvb - nearest).abs() <= kvb.abs() * 1e-7 {
            nearest
        } else {
            kvb.ceil()
        };
        Self(kvb.max(0.0) as u64)
    }

    fn fee(self, vsize: u64) -> u64 {
        self.0.saturating_mul(vsize).div_ceil(1000)
    }
}

/// What a transaction, or a package of them, pays and weighs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeAndSize {
    pub fee: u64,
    pub vsize: u64,
}

impl FeeAndSize {
    /// In sat/vB.
    pub fn feerate(&self) -> f64 {
        self.fee as f64 / self.vsize as f64
    }

    /// Whether `rate` pays strictly more per vB than this.
    fn is_beaten_by(&self, rate: SatPerKvb) -> bool {
        u128::from(rate.0) * u128::from(self.vsize) > u128::from(self.fee) * 1000
    }

    /// Which of the two pays more per vB.
    fn cmp_rate(&self, other: &Self) -> std::cmp::Ordering {
        let ours = u128::from(self.fee) * u128::from(other.vsize);
        let theirs = u128::from(other.fee) * u128::from(self.vsize);
        ours.cmp(&theirs)
    }
}

/// Who chose a pending transaction's outputs, which decides whether its change can be told
/// from its payments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxSource {
    /// A Frostsnap send, or a transaction not known to be imported.
    Send,
    /// A PSBT imported from another program, or a replacement of one, which keeps its outputs.
    /// Any output to this wallet may be a payment.
    ImportedPsbt,
}

/// Which bumps a transaction allows, each with the reason when it doesn't.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FeeBumpOptions {
    pub increase_fee: Result<(), BumpRefusal>,
    pub cancel: Result<(), BumpRefusal>,
    pub cpfp: Result<(), BumpRefusal>,
}

impl CoordSuperWallet {
    /// Which bumps `txid` allows right now. The app shows exactly these.
    pub fn fee_bump_options(&mut self, master_appkey: MasterAppkey, txid: Txid) -> FeeBumpOptions {
        self.lazily_initialize_key(master_appkey);
        let live = self.live_txs();
        let (increase_fee, cancel) = match self.replaceable_in(&live, master_appkey, txid) {
            Ok(original) => {
                let unfrozen = self.check_unfrozen(&original);
                let cancel = self.check_pays_out(master_appkey, &original).and(unfrozen);
                (unfrozen, cancel)
            }
            Err(refusal) => (Err(refusal), Err(refusal)),
        };
        FeeBumpOptions {
            increase_fee,
            cancel,
            cpfp: self.cpfp_parent_in(&live, master_appkey, txid).map(|_| ()),
        }
    }

    /// Turn a [`FeeBumpPlan`] into a signable template.
    ///
    /// The plan can outlive what it was planned against: the transaction can confirm or be
    /// replaced elsewhere, and a coin it adds can be spent. Each is checked again here. The plan
    /// is dead then, and the caller builds a new one.
    pub fn commit_fee_bump(
        &mut self,
        plan: &FeeBumpPlan,
        reserved_change: impl IntoIterator<Item = u32>,
    ) -> Result<TransactionTemplate> {
        let master_appkey = plan.master_appkey;
        match plan.kind {
            FeeBumpKind::IncreaseFee | FeeBumpKind::Cancel => {
                self.check_replacement_inputs(plan)?
            }
            FeeBumpKind::Cpfp => self.check_child_input(plan)?,
        }

        let mut template = TransactionTemplate::new();
        template.set_version(plan.version);
        template.set_lock_time(plan.lock_time);
        for input in &plan.inputs {
            template
                .push_owned_input(
                    PushInput::spend_outpoint(&input.txout, input.outpoint),
                    LocalSpk {
                        master_appkey,
                        bip32_path: input.path,
                    },
                )
                .map_err(|err| anyhow!("{err}"))?;
        }
        let mut reserved_change = Some(reserved_change);
        for output in &plan.outputs {
            match output {
                PlannedOutput::Keep(txout) => {
                    // A recipient can be an address of ours. Claimed the way a send claims it
                    // (see `commit_send`), so the device names it instead of showing a bare
                    // address the app already called ours.
                    match self.spk_path(master_appkey, txout.script_pubkey.clone()) {
                        Some(bip32_path) => template
                            .push_owned_output_checked(
                                txout,
                                LocalSpk {
                                    master_appkey,
                                    bip32_path,
                                },
                            )
                            .expect("spk_path resolved this path from this very script"),
                        None => template.push_foreign_output(txout.clone()),
                    }
                }
                PlannedOutput::Change { value, path } => {
                    let bip32_path = match path {
                        Some(path) => *path,
                        None => self.allocate_change(
                            master_appkey,
                            reserved_change
                                .take()
                                .expect("a bump pays at most one new change output"),
                        )?,
                    };
                    template.push_owned_output(
                        Amount::from_sat(*value),
                        LocalSpk {
                            master_appkey,
                            bip32_path,
                        },
                    );
                }
            }
        }
        if template.fee() != Some(plan.fee) {
            return Err(anyhow!("the committed bump does not pay its planned fee"));
        }
        Ok(template)
    }

    /// Every transaction in the wallet's current view of the chain, and whether it confirmed.
    fn live_txs(&self) -> Live {
        self.tx_graph
            .graph()
            .list_canonical_txs(
                self.chain.as_ref(),
                self.chain.tip().block_id(),
                CanonicalizationParams::default(),
            )
            .map(|canonical| {
                (
                    canonical.tx_node.txid,
                    (
                        canonical.tx_node.tx.clone(),
                        canonical.chain_position.is_confirmed(),
                    ),
                )
            })
            .collect()
    }

    /// This key's coins a bump may add, each with whether it confirmed. A frozen coin is left
    /// out, as every automatic choice of coins leaves it out (see [`super::coins`]). So is a
    /// coinbase output until it matures, since nodes refuse an earlier spend.
    fn spendable_coins(&mut self, master_appkey: MasterAppkey) -> Vec<(PlannedInput, bool)> {
        let tip = self.chain.tip().height();
        self.unfrozen_unspent(master_appkey)
            .into_iter()
            .filter(|(_, utxo)| utxo.is_mature(tip))
            .map(|(keychain_index, utxo)| {
                let input = PlannedInput {
                    path: bip32_path(keychain_index),
                    outpoint: utxo.outpoint,
                    txout: utxo.txout,
                };
                (input, utxo.chain_position.is_confirmed())
            })
            .collect()
    }
}

/// Whether a live transaction spends any output of `txid`.
fn has_pending_child(graph: &TxGraph<ConfirmationBlockTime>, live: &Live, txid: Txid) -> bool {
    graph
        .tx_spends(txid)
        .any(|(_, spenders)| spenders.iter().any(|spender| live.contains_key(spender)))
}

/// `txid` if it is pending in `live`.
fn pending(live: &Live, txid: Txid) -> Result<Arc<Transaction>, BumpRefusal> {
    match live.get(&txid) {
        None => Err(BumpRefusal::NotFound),
        Some((_, true)) => Err(BumpRefusal::Confirmed),
        Some((tx, false)) => Ok(tx.clone()),
    }
}

/// A script with the size of every change output, for sizing one before its address exists.
/// Every address the wallet derives is taproot, so any of them will do.
fn change_spk(master_appkey: MasterAppkey) -> ScriptBuf {
    super::peek_spk(master_appkey, BitcoinBip32Path::internal(NormalIndex::ZERO))
}

/// `outputs` as transaction outputs of the size they will have, a new change output's address
/// not being known before commit.
fn sized(master_appkey: MasterAppkey, outputs: &[PlannedOutput]) -> Vec<TxOut> {
    outputs
        .iter()
        .map(|output| match output {
            PlannedOutput::Keep(txout) => txout.clone(),
            PlannedOutput::Change { value, .. } => TxOut {
                value: Amount::from_sat(*value),
                script_pubkey: change_spk(master_appkey),
            },
        })
        .collect()
}

/// The virtual size a transaction of `inputs` taproot keyspends paying `outputs` has once
/// signed. Each witness is one 64-byte signature, the same assumption the template's `feerate`
/// makes, so the rate a plan reports is the rate the app shows for the signed transaction.
fn signed_vsize(version: Version, lock_time: LockTime, inputs: usize, outputs: &[TxOut]) -> u64 {
    let input = TxIn {
        witness: Witness::from_slice(&[[0u8; 64]]),
        ..Default::default()
    };
    let tx = Transaction {
        version,
        lock_time,
        input: vec![input; inputs],
        output: outputs.to_vec(),
    };
    tx.vsize() as u64
}

/// Whether a wallet output is change rather than a payment, by the keychain it was derived on.
fn is_change(path: &BitcoinBip32Path) -> bool {
    path.account_keychain == BitcoinAccountKeychain::internal()
}
