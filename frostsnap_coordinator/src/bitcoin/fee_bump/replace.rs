//! Replacing a pending transaction under BIP125.

use super::{
    has_pending_child, is_change, pending, signed_vsize, sized, BumpRefusal, FeeAndSize,
    FeeBumpError, FeeBumpKind, FeeBumpPlan, Live, PlannedInput, PlannedOutput, SatPerKvb, TxSource,
    DUST,
};
use crate::bitcoin::wallet::CoordSuperWallet;
use anyhow::{anyhow, Result};
use bdk_chain::bitcoin::{
    absolute::LockTime, transaction::Version, OutPoint, Sequence, Transaction, TxOut, Txid,
};
use frostsnap_core::{tweak::BitcoinBip32Path, MasterAppkey};
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

/// What a node asks a replacement to pay for its own size on top of the fee it displaces (BIP125
/// rule 4). Recent Bitcoin Core releases lowered the default to 100 sat/kvB, and older nodes
/// still ask 1000. Paying the higher one relays through both.
const INCREMENTAL_RELAY: SatPerKvb = SatPerKvb(1_000);

/// The most a standard transaction may weigh, in vB (400,000 WU).
const MAX_STANDARD_VSIZE: u64 = 100_000;

/// The most a version 3 transaction may weigh, in vB, and the most one with a pending parent may
/// weigh (BIP431).
const V3_MAX_VSIZE: u64 = 10_000;
const V3_CHILD_MAX_VSIZE: u64 = 1_000;

/// A pending transaction this wallet can replace, with what a replacement needs from it.
pub(super) struct Replaceable {
    txid: Txid,
    tx: Arc<Transaction>,
    paid: FeeAndSize,
    /// Every input, each a coin of this wallet.
    inputs: Vec<PlannedInput>,
    /// How large nodes let a replacement grow.
    max_vsize: u64,
}

/// What a replacement pays besides the fee.
struct Payments {
    /// Every payment of the original, in its order.
    kept: Vec<TxOut>,
    /// Where change sits among the outputs.
    change_at: usize,
    /// The original's change address, kept so the replacement pays change to the same one.
    change_path: Option<BitcoinBip32Path>,
}

impl Payments {
    fn outputs(&self, change: Option<u64>) -> Vec<PlannedOutput> {
        let mut outputs = self
            .kept
            .iter()
            .cloned()
            .map(PlannedOutput::Keep)
            .collect::<Vec<_>>();
        if let Some(value) = change {
            let path = self.change_path;
            outputs.insert(self.change_at, PlannedOutput::Change { value, path });
        }
        outputs
    }

    fn value(&self) -> u64 {
        self.kept.iter().map(|txout| txout.value.to_sat()).sum()
    }
}

impl Replaceable {
    /// The outputs a replacement spending `inputs` pays at `rate`: the payments and change when
    /// the change clears dust, the payments alone when it doesn't, or how many sats are missing
    /// when even that is short.
    fn fund(
        &self,
        master_appkey: MasterAppkey,
        rate: SatPerKvb,
        inputs: &[PlannedInput],
        payments: &Payments,
    ) -> Result<Vec<PlannedOutput>, u64> {
        let in_value: u64 = inputs.iter().map(|input| input.txout.value.to_sat()).sum();
        let fee_paying = |outputs: &[PlannedOutput]| {
            let txouts = sized(master_appkey, outputs);
            let vsize = signed_vsize(self.tx.version, self.tx.lock_time, inputs.len(), &txouts);
            payments.value() + self.required_fee(rate, vsize)
        };

        let needed = fee_paying(&payments.outputs(Some(0)));
        if let Some(change) = in_value.checked_sub(needed).filter(|&c| c >= DUST) {
            return Ok(payments.outputs(Some(change)));
        }
        if payments.kept.is_empty() {
            return Err(needed + DUST - in_value);
        }
        let outputs = payments.outputs(None);
        let needed = fee_paying(&outputs);
        if in_value >= needed {
            Ok(outputs)
        } else {
            Err(needed - in_value)
        }
    }

    /// The inputs and outputs of a replacement at `rate`: the original's own inputs, and as few of
    /// `extra`, largest first, as it takes to pay the fee.
    ///
    /// A coin joins only if it brings the replacement closer to paid, so one worth less than what
    /// spending it adds to the fee is never spent, and a shortfall reports the least any choice
    /// leaves. The device cap counts only against a coin that would help.
    fn fund_adding(
        &self,
        master_appkey: MasterAppkey,
        rate: SatPerKvb,
        payments: &Payments,
        extra: Vec<PlannedInput>,
        max_inputs: usize,
    ) -> Result<(Vec<PlannedInput>, Vec<PlannedOutput>), FeeBumpError> {
        let mut inputs = self.inputs.clone();
        let mut missing = match self.fund(master_appkey, rate, &inputs, payments) {
            Ok(outputs) => return Ok((inputs, outputs)),
            Err(short) => short,
        };
        for coin in extra {
            inputs.push(coin);
            let funded = self.fund(master_appkey, rate, &inputs, payments);
            if matches!(funded, Err(short) if short >= missing) {
                inputs.pop();
                continue;
            }
            if inputs.len() > max_inputs {
                return Err(FeeBumpError::NeedsMoreInputs { max_inputs });
            }
            match funded {
                Ok(outputs) => return Ok((inputs, outputs)),
                Err(short) => missing = short,
            }
        }
        Err(FeeBumpError::InsufficientFunds { missing })
    }

    /// The least a replacement of `vsize` may pay at `rate`. A node wants the rate, and on top of
    /// the fee it displaces, the incremental relay rate for the replacement's own size.
    fn required_fee(&self, rate: SatPerKvb, vsize: u64) -> u64 {
        rate.fee(vsize)
            .max(self.paid.fee + INCREMENTAL_RELAY.fee(vsize))
    }

    /// A node also wants the replacement's rate above the original's. A rate that isn't can't be
    /// what the user meant, so it is refused rather than raised.
    fn check_rate(&self, rate: SatPerKvb) -> Result<(), FeeBumpError> {
        if self.paid.is_beaten_by(rate) {
            Ok(())
        } else {
            Err(FeeBumpError::FeerateTooLow {
                paying: self.paid.feerate(),
            })
        }
    }

    /// Nodes refuse a transaction past its size limit, however much it pays.
    fn check_size(&self, plan: &FeeBumpPlan) -> Result<(), FeeBumpError> {
        let (vsize, max_vsize) = (plan.vsize, self.max_vsize);
        if vsize > max_vsize {
            return Err(FeeBumpError::TooLarge { vsize, max_vsize });
        }
        Ok(())
    }

    fn check_input_cap(&self, max_inputs: usize) -> Result<(), FeeBumpError> {
        let inputs = self.inputs.len();
        if inputs > max_inputs {
            return Err(FeeBumpError::TooManyInputs { inputs, max_inputs });
        }
        Ok(())
    }

    fn plan(
        &self,
        master_appkey: MasterAppkey,
        kind: FeeBumpKind,
        inputs: Vec<PlannedInput>,
        outputs: Vec<PlannedOutput>,
    ) -> Result<FeeBumpPlan> {
        let added = inputs.len() - self.inputs.len();
        // An original whose every input is final ignores its locktime, and a replacement's inputs
        // signal replaceability, which makes a locktime count. Keeping one the original ignored
        // could leave the replacement unminable, so it keeps only one the original enforced.
        let lock_time = if self
            .tx
            .input
            .iter()
            .all(|txin| txin.sequence == Sequence::MAX)
        {
            LockTime::ZERO
        } else {
            self.tx.lock_time
        };
        let plan = FeeBumpPlan::new(
            master_appkey,
            kind,
            self.txid,
            (self.tx.version, lock_time),
            inputs,
            added,
            outputs,
            self.paid,
        )?;
        self.check_size(&plan)?;
        Ok(plan)
    }
}

impl CoordSuperWallet {
    /// `txid` as a transaction this wallet can replace: pending, every input ours, signalling
    /// replaceability, and with nothing pending that spends it.
    pub(super) fn replaceable(
        &mut self,
        master_appkey: MasterAppkey,
        txid: Txid,
    ) -> Result<Replaceable, BumpRefusal> {
        self.lazily_initialize_key(master_appkey);
        let live = self.live_txs();
        self.replaceable_in(&live, master_appkey, txid)
    }

    /// [`Self::replaceable`] against a view of the chain the caller already holds.
    pub(super) fn replaceable_in(
        &self,
        live: &Live,
        master_appkey: MasterAppkey,
        txid: Txid,
    ) -> Result<Replaceable, BumpRefusal> {
        let tx = pending(live, txid)?;
        let inputs = tx
            .input
            .iter()
            .map(|txin| {
                let outpoint = txin.previous_output;
                let txout = self.get_txout(outpoint).ok_or(BumpRefusal::ForeignInput)?;
                let path = self
                    .spk_path(master_appkey, txout.script_pubkey.clone())
                    .ok_or(BumpRefusal::ForeignInput)?;
                Ok(PlannedInput {
                    path,
                    outpoint,
                    txout,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !tx.is_explicitly_rbf() && tx.version != Version(3) {
            return Err(BumpRefusal::DoesNotSignal);
        }
        if has_pending_child(self.tx_graph.graph(), live, txid) {
            return Err(BumpRefusal::HasDescendants);
        }
        let in_value: u64 = inputs.iter().map(|input| input.txout.value.to_sat()).sum();
        let out_value: u64 = tx.output.iter().map(|txout| txout.value.to_sat()).sum();
        let fee = in_value
            .checked_sub(out_value)
            .ok_or(BumpRefusal::FeeUnknown)?;
        let vsize = tx.vsize() as u64;
        let has_pending_parent = inputs
            .iter()
            .any(|input| matches!(live.get(&input.outpoint.txid), Some((_, false))));
        let max_vsize = match (tx.version == Version(3), has_pending_parent) {
            (false, _) => MAX_STANDARD_VSIZE,
            (true, false) => V3_MAX_VSIZE,
            (true, true) => V3_CHILD_MAX_VSIZE,
        };
        Ok(Replaceable {
            txid,
            tx,
            paid: FeeAndSize { fee, vsize },
            inputs,
            max_vsize,
        })
    }

    /// Plan a replacement of `txid` that pays every recipient exactly what it paid and the miner
    /// at `feerate` sat/vB.
    ///
    /// The fee comes out of change first. When the change can't cover it, the wallet's largest
    /// confirmed coins that aren't frozen join until they do, since BIP125 lets a replacement add
    /// an unconfirmed coin only if the original spent it. Change that would be dust goes to the
    /// fee. No payment is ever lowered or dropped to pay the fee, because the recipient was
    /// promised that amount. `source` says who chose the outputs, and with it whether one of them
    /// can be taken for change at all.
    pub fn plan_increase_fee(
        &mut self,
        master_appkey: MasterAppkey,
        txid: Txid,
        feerate: f64,
        max_inputs: Option<usize>,
        source: TxSource,
    ) -> Result<FeeBumpPlan> {
        let original = self
            .replaceable(master_appkey, txid)
            .map_err(FeeBumpError::from)?;
        self.check_unfrozen(&original).map_err(FeeBumpError::from)?;
        // Refusals no feerate lifts come first, so none is reported as the feerate's.
        let max_inputs = max_inputs.unwrap_or(usize::MAX);
        original.check_input_cap(max_inputs)?;
        let rate = SatPerKvb::from_sat_per_vb(feerate);
        original.check_rate(rate)?;
        let payments = self.payments(master_appkey, &original, source);

        let mut extra = self
            .spendable_coins(master_appkey)
            .into_iter()
            .filter_map(|(coin, confirmed)| confirmed.then_some(coin))
            .collect::<Vec<_>>();
        extra.sort_by_key(|coin| Reverse(coin.txout.value));
        let (inputs, outputs) =
            original.fund_adding(master_appkey, rate, &payments, extra, max_inputs)?;
        original.plan(master_appkey, FeeBumpKind::IncreaseFee, inputs, outputs)
    }

    /// Every other transaction this wallet has seen whose every input `txid` spends too and whose
    /// every output `txid` pays too, or none if it never saw `txid`.
    ///
    /// A replacement keeps every input of what it replaces, and a bump of an import keeps every
    /// output too (see [`TxSource::ImportedPsbt`]), so this finds the import behind any chain of
    /// bumps of it, which stays known after it left the chain. A later spend of one of its coins
    /// that leaves out another of them or pays somebody else, such as a send made once the import
    /// was evicted, isn't one.
    pub fn txids_replaced_keeping_outputs(&self, txid: Txid) -> Vec<Txid> {
        let graph = self.tx_graph.graph();
        let Some(tx) = graph.get_tx(txid) else {
            return Vec::new();
        };
        let conflicts = graph
            .direct_conflicts(&tx)
            .map(|(_, conflict)| conflict)
            .collect::<BTreeSet<_>>();
        conflicts
            .into_iter()
            .filter(|&conflict| {
                graph
                    .get_tx(conflict)
                    .is_some_and(|replaced| keeps_everything_of(&tx, &replaced))
            })
            .collect()
    }

    /// The original's outputs as a replacement keeps them: every payment as it was, and the
    /// change to take the fee from. Change is the one output on this key's change keychain, beside
    /// another output. With two or more, or with it alone, it could be a payment the user sent to a
    /// change address, such as a send max, and nothing says which, so none is taken for change and
    /// every one is kept as it was. An imported PSBT's outputs were chosen by another program, which
    /// can pay a change address of ours on purpose beside a payment, so none of them is taken for
    /// change either.
    fn payments(
        &self,
        master_appkey: MasterAppkey,
        original: &Replaceable,
        source: TxSource,
    ) -> Payments {
        let internal = original
            .tx
            .output
            .iter()
            .enumerate()
            .filter_map(|(vout, txout)| {
                let path = self.spk_path(master_appkey, txout.script_pubkey.clone())?;
                is_change(&path).then_some((vout, path))
            })
            .collect::<Vec<_>>();
        let change = match internal[..] {
            [only] if source == TxSource::Send && original.tx.output.len() > 1 => Some(only),
            _ => None,
        };
        // A new change output goes last. A send puts change first, but last moves none of the
        // outputs the original is known by.
        let (change_at, change_path) = match change {
            Some((vout, path)) => (vout, Some(path)),
            None => (original.tx.output.len(), None),
        };
        let kept = original
            .tx
            .output
            .iter()
            .enumerate()
            .filter(|&(vout, _)| vout != change_at)
            .map(|(_, txout)| txout.clone())
            .collect();
        Payments {
            kept,
            change_at,
            change_path,
        }
    }

    /// Plan a replacement of `txid` that pays everything it spends, less a fee of `feerate`
    /// sat/vB, to a fresh change address of this wallet. The payment is canceled if the
    /// replacement confirms first.
    pub fn plan_cancel(
        &mut self,
        master_appkey: MasterAppkey,
        txid: Txid,
        feerate: f64,
        max_inputs: Option<usize>,
    ) -> Result<FeeBumpPlan> {
        let original = self
            .cancellable(master_appkey, txid)
            .map_err(FeeBumpError::from)?;
        original.check_input_cap(max_inputs.unwrap_or(usize::MAX))?;
        let rate = SatPerKvb::from_sat_per_vb(feerate);
        original.check_rate(rate)?;

        let back = |value| vec![PlannedOutput::Change { value, path: None }];
        let txouts = sized(master_appkey, &back(0));
        let vsize = signed_vsize(
            original.tx.version,
            original.tx.lock_time,
            original.inputs.len(),
            &txouts,
        );
        let fee = original.required_fee(rate, vsize);
        let value: u64 = original
            .inputs
            .iter()
            .map(|input| input.txout.value.to_sat())
            .sum();
        let back_value = value
            .checked_sub(fee)
            .filter(|&back| back >= DUST)
            .ok_or(FeeBumpError::CannotPayFee { value, fee })?;
        let inputs = original.inputs.clone();
        original.plan(master_appkey, FeeBumpKind::Cancel, inputs, back(back_value))
    }

    /// `txid` as a transaction this wallet can cancel: replaceable, paying somebody else, and
    /// with no coin it spends or pays frozen.
    fn cancellable(
        &mut self,
        master_appkey: MasterAppkey,
        txid: Txid,
    ) -> Result<Replaceable, BumpRefusal> {
        let original = self.replaceable(master_appkey, txid)?;
        self.check_pays_out(master_appkey, &original)?;
        self.check_unfrozen(&original)?;
        Ok(original)
    }

    /// Whether a replacement of `original` leaves every frozen coin as it is. Checked after every
    /// refusal about the transaction itself, so a transaction that can't be bumped anyway isn't
    /// sent to the Coins page.
    pub(super) fn check_unfrozen(&self, original: &Replaceable) -> Result<(), BumpRefusal> {
        // A coin frozen while the original was being signed stays frozen once spent, and signing
        // refuses any transaction that spends a frozen coin.
        if original
            .inputs
            .iter()
            .any(|input| self.is_frozen(&input.outpoint))
        {
            return Err(BumpRefusal::SpendsFrozenCoin);
        }
        // A replacement drops every output of the original, a frozen coin among them, and the
        // coin it pays instead isn't frozen.
        let pays_frozen = (0..original.tx.output.len() as u32)
            .any(|vout| self.is_frozen(&OutPoint::new(original.txid, vout)));
        if pays_frozen {
            return Err(BumpRefusal::PaysFrozenCoin);
        }
        Ok(())
    }

    /// A cancel needs a payment to cancel: an output this wallet doesn't own.
    pub(super) fn check_pays_out(
        &self,
        master_appkey: MasterAppkey,
        original: &Replaceable,
    ) -> Result<(), BumpRefusal> {
        let pays_out = original.tx.output.iter().any(|txout| {
            self.spk_path(master_appkey, txout.script_pubkey.clone())
                .is_none()
        });
        if pays_out {
            Ok(())
        } else {
            Err(BumpRefusal::NothingToCancel)
        }
    }

    /// The commit-time check for a replacement ensures the original is still replaceable with no
    /// frozen input or output, the plan still fits the size limit, and every added coin is still a
    /// confirmed, unspent coin of this wallet that is not frozen.
    ///
    /// Signing start checks again under the wallet lock for both frozen inputs and frozen coins
    /// paid by any conflicting wallet transaction, closing the window between commit and signing.
    pub(super) fn check_replacement_inputs(&mut self, plan: &FeeBumpPlan) -> Result<()> {
        let original = self
            .replaceable(plan.master_appkey, plan.target)
            .map_err(FeeBumpError::from)?;
        self.check_unfrozen(&original).map_err(FeeBumpError::from)?;
        let own = original.inputs.len();
        if plan.inputs.get(..own) != Some(&original.inputs[..]) {
            return Err(anyhow!(
                "the plan no longer spends what the original spends"
            ));
        }
        // Whether the original has a pending parent, and so how large a version 3 replacement
        // may grow, can change too.
        original.check_size(plan)?;
        let added = &plan.inputs[own..];
        let confirmed = self
            .spendable_coins(plan.master_appkey)
            .into_iter()
            .filter_map(|(coin, confirmed)| confirmed.then_some(coin.outpoint))
            .collect::<HashSet<OutPoint>>();
        if let Some(gone) = added
            .iter()
            .find(|coin| !confirmed.contains(&coin.outpoint))
        {
            return Err(anyhow!(
                "{} is no longer a confirmed coin this wallet can spend",
                gone.outpoint
            ));
        }
        Ok(())
    }
}

/// Whether `tx` spends every coin `replaced` spends and pays every output of it.
fn keeps_everything_of(tx: &Transaction, replaced: &Transaction) -> bool {
    let spends = |coin| tx.input.iter().any(|txin| txin.previous_output == coin);
    let spends_every_input = replaced
        .input
        .iter()
        .all(|txin| spends(txin.previous_output));
    spends_every_input && pays_every_output_of(tx, replaced)
}

/// Whether `tx` pays every output of `replaced`, each to an output of its own: the same
/// payment twice in `replaced` has to be there twice in `tx`.
fn pays_every_output_of(tx: &Transaction, replaced: &Transaction) -> bool {
    let mut unmatched = tx.output.iter().collect::<Vec<_>>();
    replaced.output.iter().all(|txout| {
        match unmatched.iter().position(|&candidate| candidate == txout) {
            Some(at) => {
                unmatched.swap_remove(at);
                true
            }
            None => false,
        }
    })
}
