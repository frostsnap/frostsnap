//! A planned bump: what it spends, what it pays, and what it improves on.

use super::{signed_vsize, sized, FeeAndSize, SatPerKvb};
use anyhow::{anyhow, Result};
use bdk_chain::bitcoin::{absolute::LockTime, transaction::Version, OutPoint, TxOut, Txid};
use frostsnap_core::{tweak::BitcoinBip32Path, MasterAppkey};

/// Which bump a plan is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeeBumpKind {
    /// Replace the transaction with one that pays every recipient the same and the miner more.
    IncreaseFee,
    /// Replace the transaction with one that pays everything back to this wallet.
    Cancel,
    /// Spend one of the transaction's outputs with a child that pays for both.
    Cpfp,
}

/// A coin a bump spends, pinned by its identity and what it carried when planned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlannedInput {
    pub(super) path: BitcoinBip32Path,
    pub(super) outpoint: OutPoint,
    pub(super) txout: TxOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PlannedOutput {
    /// Paid exactly as the original paid it.
    Keep(TxOut),
    /// Back to this wallet, at the original's change address when there is one and at an
    /// address [`CoordSuperWallet::allocate_change`] picks at commit when there isn't.
    Change {
        value: u64,
        path: Option<BitcoinBip32Path>,
    },
}

impl PlannedOutput {
    pub(super) fn value(&self) -> u64 {
        match self {
            PlannedOutput::Keep(txout) => txout.value.to_sat(),
            PlannedOutput::Change { value, .. } => *value,
        }
    }
}

/// A finished fee bump that has reserved nothing. Only [`CoordSuperWallet::commit_fee_bump`]
/// turns it into a transaction to sign.
#[derive(Clone, Debug)]
pub struct FeeBumpPlan {
    pub(super) master_appkey: MasterAppkey,
    pub(super) kind: FeeBumpKind,
    /// The transaction being bumped.
    pub(super) target: Txid,
    pub(super) version: Version,
    pub(super) lock_time: LockTime,
    pub(super) inputs: Vec<PlannedInput>,
    pub(super) outputs: Vec<PlannedOutput>,
    /// A replacement's own inputs come first, so everything after them was added. A child adds
    /// none.
    pub(super) added_inputs: usize,
    pub(super) fee: u64,
    pub(super) vsize: u64,
    /// The rate a child was priced at. Which ancestors it pays for depends on the rate, so a
    /// commit needs it to price the package again.
    pub(super) child_rate: Option<SatPerKvb>,
    /// What the bump improves on.
    pub(super) before: FeeAndSize,
}

impl FeeBumpPlan {
    /// The only way to make a plan, so what a plan means is checked once: its inputs pay for its
    /// outputs and the fee it reports, exactly.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        master_appkey: MasterAppkey,
        kind: FeeBumpKind,
        target: Txid,
        (version, lock_time): (Version, LockTime),
        inputs: Vec<PlannedInput>,
        added_inputs: usize,
        outputs: Vec<PlannedOutput>,
        before: FeeAndSize,
    ) -> Result<Self> {
        let in_value: u64 = inputs.iter().map(|input| input.txout.value.to_sat()).sum();
        let out_value: u64 = outputs.iter().map(PlannedOutput::value).sum();
        let fee = in_value
            .checked_sub(out_value)
            .ok_or_else(|| anyhow!("bump outputs {out_value} exceed its inputs {in_value}"))?;
        Ok(Self {
            vsize: signed_vsize(
                version,
                lock_time,
                inputs.len(),
                &sized(master_appkey, &outputs),
            ),
            master_appkey,
            kind,
            target,
            version,
            lock_time,
            inputs,
            outputs,
            added_inputs,
            fee,
            child_rate: None,
            before,
        })
    }

    pub fn master_appkey(&self) -> MasterAppkey {
        self.master_appkey
    }

    pub fn kind(&self) -> FeeBumpKind {
        self.kind
    }

    pub fn fee(&self) -> u64 {
        self.fee
    }

    /// The signed size of the transaction this plan commits to.
    pub fn vsize(&self) -> u64 {
        self.vsize
    }

    /// The rate the bump gets the transaction confirmed at, in sat/vB: a replacement's own, or
    /// for a child, the rate of the whole package with it.
    pub fn feerate(&self) -> f64 {
        let own = FeeAndSize {
            fee: self.fee,
            vsize: self.vsize,
        };
        match self.kind {
            FeeBumpKind::IncreaseFee | FeeBumpKind::Cancel => own.feerate(),
            FeeBumpKind::Cpfp => FeeAndSize {
                fee: self.before.fee + own.fee,
                vsize: self.before.vsize + own.vsize,
            }
            .feerate(),
        }
    }

    /// What the transaction pays before the bump. For a child, that is the transaction and every
    /// pending transaction it spends from, since a miner takes the child only with all of them.
    pub fn before(&self) -> FeeAndSize {
        self.before
    }

    /// What comes back to this wallet as change, if anything.
    pub fn change_value(&self) -> Option<u64> {
        self.outputs.iter().find_map(|output| match output {
            PlannedOutput::Change { value, .. } => Some(*value),
            PlannedOutput::Keep(_) => None,
        })
    }

    pub fn input_count(&self) -> usize {
        self.inputs.len()
    }

    /// Coins of this wallet the bump spends that the original did not.
    pub fn added_input_count(&self) -> usize {
        self.added_inputs
    }
}
