//! What a child has to pay for: its parent, and the pending ancestors a miner wouldn't take
//! without it at the rate the child aims for.

use super::{FeeAndSize, SatPerKvb};
use bdk_chain::bitcoin::Txid;
use std::collections::{BTreeMap, BTreeSet};

/// A pending transaction in a parent's ancestry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pending {
    pub(super) paid: FeeAndSize,
    /// The other transactions of the ancestry it spends from.
    pub(super) parents: BTreeSet<Txid>,
}

/// A pending parent with every pending transaction it spends from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ancestry {
    pub(super) parent: Txid,
    pub(super) txs: BTreeMap<Txid, Pending>,
}

impl Ancestry {
    /// What a child aiming at `rate` pays for, or, as the error, what the parent and its
    /// ancestors already pay when that reaches `rate` without a child.
    ///
    /// A miner takes a transaction once it and its pending ancestors pay their way, so an
    /// ancestor paying more than `rate` goes into a block on its own, and a child's fee would
    /// buy none of it. Pricing the child against the whole ancestry would let such an ancestor
    /// make the parent look paid for. So the ancestor set paying the best rate is taken out while
    /// that rate reaches `rate`, the order a miner fills a block in. What is left of the
    /// parent's ancestor set is what the child pays for.
    ///
    /// Bitcoin Core's wallet scores a set by the lower of its own rate and its last
    /// transaction's, which charges more when a low-rate transaction rides on high-rate
    /// ancestors. Block assembly, and the chunking of newer mempools, take such a set at its
    /// combined rate, which is what the child has to beat.
    pub(super) fn package_at(&self, rate: SatPerKvb) -> Result<FeeAndSize, FeeAndSize> {
        let mut left = self.txs.clone();
        loop {
            let mined = left
                .keys()
                .map(|&txid| {
                    let set = ancestor_set(&left, txid);
                    let paid = total(&left, &set);
                    (set, paid)
                })
                .filter(|(_, paid)| !paid.is_beaten_by(rate))
                .max_by(|(_, a), (_, b)| a.cmp_rate(b));
            match mined {
                None => return Ok(total(&left, &ancestor_set(&left, self.parent))),
                Some((set, paid)) if set.contains(&self.parent) => return Err(paid),
                Some((set, _)) => left.retain(|txid, _| !set.contains(txid)),
            }
        }
    }

    /// How many pending transactions the parent spends from.
    pub(super) fn ancestor_count(&self) -> usize {
        self.txs.len() - 1
    }

    /// What the parent and all its pending ancestors pay and weigh.
    pub(super) fn total(&self) -> FeeAndSize {
        let all = self.txs.keys().copied().collect();
        total(&self.txs, &all)
    }
}

/// `txid` with every transaction of `txs` it spends from, directly or not.
fn ancestor_set(txs: &BTreeMap<Txid, Pending>, txid: Txid) -> BTreeSet<Txid> {
    let mut set = BTreeSet::new();
    let mut queue = vec![txid];
    while let Some(txid) = queue.pop() {
        if txs.contains_key(&txid) && set.insert(txid) {
            queue.extend(txs[&txid].parents.iter().copied());
        }
    }
    set
}

fn total(txs: &BTreeMap<Txid, Pending>, set: &BTreeSet<Txid>) -> FeeAndSize {
    set.iter()
        .fold(FeeAndSize { fee: 0, vsize: 0 }, |sum, txid| FeeAndSize {
            fee: sum.fee + txs[txid].paid.fee,
            vsize: sum.vsize + txs[txid].paid.vsize,
        })
}
