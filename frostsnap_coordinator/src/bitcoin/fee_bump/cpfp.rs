//! Speeding up a pending transaction with a child that pays for both (CPFP).

use super::{
    has_pending_child,
    package::{Ancestry, Pending},
    pending, signed_vsize, sized, BumpRefusal, FeeAndSize, FeeBumpError, FeeBumpKind, FeeBumpPlan,
    Live, PlannedInput, PlannedOutput, SatPerKvb, DUST,
};
use crate::bitcoin::wallet::CoordSuperWallet;
use anyhow::{anyhow, Result};
use bdk_chain::bitcoin::{absolute::LockTime, transaction::Version, OutPoint, Transaction, Txid};
use frostsnap_core::MasterAppkey;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// The most transactions a pending one and its pending ancestors may count, and the most they
/// may weigh in vB, before nodes refuse it.
const MAX_PENDING_ANCESTORS: usize = 25;
const MAX_PENDING_ANCESTORS_VSIZE: u64 = 101_000;

/// A child's size: one taproot keyspend to one taproot output.
const CHILD_VSIZE: u64 = 111;

/// A pending transaction a child can speed up.
pub(super) struct CpfpParent {
    txid: Txid,
    version: Version,
    /// The coin of this wallet the child spends: the parent's largest unspent output of ours that
    /// isn't frozen.
    coin: PlannedInput,
    /// The parent with every pending transaction it spends from.
    ancestry: Ancestry,
}

impl CoordSuperWallet {
    /// `txid` as a parent a child can speed up: pending, with an unspent output of ours that isn't
    /// frozen and a fee the wallet can tell, as can every pending transaction it spends from.
    pub(super) fn cpfp_parent(
        &mut self,
        master_appkey: MasterAppkey,
        txid: Txid,
    ) -> Result<CpfpParent, BumpRefusal> {
        self.lazily_initialize_key(master_appkey);
        let live = self.live_txs();
        self.cpfp_parent_in(&live, master_appkey, txid)
    }

    /// [`Self::cpfp_parent`] against a view of the chain the caller already holds.
    pub(super) fn cpfp_parent_in(
        &self,
        live: &Live,
        master_appkey: MasterAppkey,
        txid: Txid,
    ) -> Result<CpfpParent, BumpRefusal> {
        let tx = pending(live, txid)?;
        let graph = self.tx_graph.graph();
        let ours = (0u32..)
            .zip(&tx.output)
            .filter(|&(vout, _)| {
                let outpoint = OutPoint::new(txid, vout);
                !graph
                    .outspends(outpoint)
                    .iter()
                    .any(|spender| live.contains_key(spender))
            })
            .filter_map(|(vout, txout)| {
                let path = self.spk_path(master_appkey, txout.script_pubkey.clone())?;
                let outpoint = OutPoint::new(txid, vout);
                let txout = txout.clone();
                Some(PlannedInput {
                    path,
                    outpoint,
                    txout,
                })
            })
            .collect::<Vec<_>>();
        if ours.is_empty() {
            return Err(BumpRefusal::NoCoinToSpend);
        }
        let ancestry = self.pending_ancestry(live, tx.clone())?;
        // Nodes keep a version 3 transaction to one pending parent or one pending child (BIP431),
        // so one that already has either can't take a child.
        let v3 = tx.version == Version(3);
        if v3 && (ancestry.ancestor_count() > 0 || has_pending_child(graph, live, txid)) {
            return Err(BumpRefusal::VersionThreeLimit);
        }
        // Nodes also refuse any transaction with more than 25 pending ancestors counting itself,
        // or with those weighing more than 101,000 vB.
        let chain_vsize = ancestry.total().vsize + CHILD_VSIZE;
        if ancestry.txs.len() + 1 > MAX_PENDING_ANCESTORS
            || chain_vsize > MAX_PENDING_ANCESTORS_VSIZE
        {
            return Err(BumpRefusal::ChainTooLong);
        }
        // Last, so a parent that can't take a child anyway isn't sent to the Coins page.
        let coin = ours
            .into_iter()
            .filter(|coin| !self.is_frozen(&coin.outpoint))
            .max_by_key(|coin| coin.txout.value)
            .ok_or(BumpRefusal::CoinsFrozen)?;
        Ok(CpfpParent {
            txid,
            version: tx.version,
            coin,
            ancestry,
        })
    }

    /// `tx` with every pending transaction it spends from, each with what it pays and which of
    /// the others it spends. An ancestor the wallet never saw is taken as confirmed, since the
    /// wallet can't know.
    fn pending_ancestry(&self, live: &Live, tx: Arc<Transaction>) -> Result<Ancestry, BumpRefusal> {
        let graph = self.tx_graph.graph();
        let parent = tx.compute_txid();
        let ancestors = graph.walk_ancestors(tx.clone(), |_, ancestor| {
            let txid = ancestor.compute_txid();
            matches!(live.get(&txid), Some((_, false))).then_some(ancestor)
        });
        let all = std::iter::once(tx).chain(ancestors).collect::<Vec<_>>();
        let txids = all
            .iter()
            .map(|tx| tx.compute_txid())
            .collect::<BTreeSet<_>>();
        let txs = all
            .iter()
            .map(|tx| {
                let fee = graph
                    .calculate_fee(tx)
                    .map_err(|_| BumpRefusal::FeeUnknown)?
                    .to_sat();
                let parents = tx
                    .input
                    .iter()
                    .map(|txin| txin.previous_output.txid)
                    .filter(|txid| txids.contains(txid))
                    .collect();
                let paid = FeeAndSize {
                    fee,
                    vsize: tx.vsize() as u64,
                };
                Ok((tx.compute_txid(), Pending { paid, parents }))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        Ok(Ancestry { parent, txs })
    }

    /// Plan a child of `txid` that spends one of its outputs of ours back to this wallet with a
    /// fee that lifts the transaction, and every pending one it spends from that can't pay its
    /// own way, to `feerate` sat/vB.
    pub fn plan_cpfp(
        &mut self,
        master_appkey: MasterAppkey,
        txid: Txid,
        feerate: f64,
        max_inputs: Option<usize>,
    ) -> Result<FeeBumpPlan> {
        let parent = self
            .cpfp_parent(master_appkey, txid)
            .map_err(FeeBumpError::from)?;
        // Refusals no feerate lifts come first, so none is reported as the feerate's.
        if max_inputs == Some(0) {
            return Err(FeeBumpError::TooManyInputs {
                inputs: 1,
                max_inputs: 0,
            }
            .into());
        }
        let rate = SatPerKvb::from_sat_per_vb(feerate);
        let package =
            parent
                .ancestry
                .package_at(rate)
                .map_err(|paid| FeeBumpError::FeerateTooLow {
                    paying: paid.feerate(),
                })?;
        // Nodes take a child of a version 3 parent only if it is version 3 too.
        let version = match parent.version {
            Version(3) => Version(3),
            _ => Version::TWO,
        };
        let back = |value| vec![PlannedOutput::Change { value, path: None }];
        let vsize = signed_vsize(version, LockTime::ZERO, 1, &sized(master_appkey, &back(0)));
        let fee = rate
            .fee(package.vsize + vsize)
            .checked_sub(package.fee)
            .expect("a rate above the package's prices the package above what it pays");
        let value = parent.coin.txout.value.to_sat();
        let back_value = value
            .checked_sub(fee)
            .filter(|&back| back >= DUST)
            .ok_or(FeeBumpError::CannotPayFee { value, fee })?;
        let mut plan = FeeBumpPlan::new(
            master_appkey,
            FeeBumpKind::Cpfp,
            parent.txid,
            (version, LockTime::ZERO),
            vec![parent.coin],
            0,
            back(back_value),
            package,
        )?;
        plan.child_rate = Some(rate);
        Ok(plan)
    }

    /// The commit-time check for a child: its parent can still take one, the package it pays
    /// for is the one it was priced against, and the coin it spends is still unspent and not
    /// frozen. A pending ancestor that confirmed or appeared since planning changes what the child
    /// must pay.
    pub(super) fn check_child_input(&mut self, plan: &FeeBumpPlan) -> Result<()> {
        self.lazily_initialize_key(plan.master_appkey);
        let live = self.live_txs();
        let parent = self
            .cpfp_parent_in(&live, plan.master_appkey, plan.target)
            .map_err(FeeBumpError::from)?;
        let rate = plan.child_rate.expect("a child plan carries its rate");
        if parent.ancestry.package_at(rate) != Ok(plan.before) {
            return Err(anyhow!(
                "the pending transactions this one spends from changed since the bump was planned"
            ));
        }
        let coin = plan.inputs[0].outpoint;
        let outspends = self.tx_graph.graph().outspends(coin);
        let spent = outspends.iter().any(|spender| live.contains_key(spender));
        if spent || self.is_frozen(&coin) {
            return Err(anyhow!("{coin} is no longer a coin this wallet can spend"));
        }
        Ok(())
    }
}
