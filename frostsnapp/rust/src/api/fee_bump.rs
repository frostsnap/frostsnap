//! Fee bumping as Dart drives it. Transaction details asks [`SuperWallet::fee_bump_options`]
//! which bumps a pending transaction allows and offers exactly those. The bump page plans one at
//! the picked feerate, and signing passes the plan back through
//! [`SuperWallet::commit_fee_bump`], the same plan-then-commit boundary a send has (see
//! [`super::send`]). Every decision is the wallet's. Dart only shows the answers.

use std::str::FromStr;

use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::fee_bump as coord_fee_bump;
use frostsnap_coordinator::frostsnap_core::{tweak::BitcoinAccount, MasterAppkey};

use super::coordinator::Coordinator;
use super::psbt_manager::PsbtManager;
use super::signing::UnsignedTx;
use super::super_wallet::SuperWallet;
use crate::frb_generated::RustAutoOpaque;
use bitcoin::Txid;

/// A finished fee bump that has reserved nothing.
#[frb(opaque)]
pub struct FeeBumpPlan(pub(crate) coord_fee_bump::FeeBumpPlan);

impl FeeBumpPlan {
    /// What the bump pays in fees.
    #[frb(sync, type_64bit_int)]
    pub fn fee(&self) -> u64 {
        self.0.fee()
    }

    /// The rate the bump gets the transaction confirmed at, in sat/vB. For a child, the rate of
    /// the transaction and the child together.
    #[frb(sync)]
    pub fn feerate(&self) -> f64 {
        self.0.feerate()
    }

    /// What the transaction pays before the bump, with every pending transaction it spends from
    /// when the bump is a child.
    #[frb(sync, type_64bit_int)]
    pub fn previous_fee(&self) -> u64 {
        self.0.before().fee
    }

    #[frb(sync)]
    pub fn previous_feerate(&self) -> f64 {
        self.0.before().feerate()
    }

    #[frb(sync, type_64bit_int)]
    pub fn change_value(&self) -> Option<u64> {
        self.0.change_value()
    }

    #[frb(sync)]
    pub fn input_count(&self) -> u32 {
        self.0.input_count() as u32
    }

    /// Coins the bump spends that the transaction didn't.
    #[frb(sync)]
    pub fn added_input_count(&self) -> u32 {
        self.0.added_input_count() as u32
    }
}

/// Which bumps a transaction allows right now.
#[derive(Debug, Clone, Copy)]
pub struct FeeBumpOptions {
    pub increase_fee: bool,
    pub cancel: bool,
    pub cpfp: bool,
}

impl FeeBumpOptions {
    const NONE: Self = Self {
        increase_fee: false,
        cancel: false,
        cpfp: false,
    };
}

/// Why a bump could not be planned.
#[derive(Debug, Clone)]
pub struct FeeBumpPlanError {
    /// For the user.
    pub message: String,
    /// Whether a different feerate could plan what this one refused.
    pub rate_dependent: bool,
}

impl From<anyhow::Error> for FeeBumpPlanError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            rate_dependent: error
                .downcast_ref::<coord_fee_bump::FeeBumpError>()
                .is_some_and(coord_fee_bump::FeeBumpError::rate_dependent),
            message: error.to_string(),
        }
    }
}

/// [`coord_fee_bump::TxSource::ImportedPsbt`] when any of `txids` was signed from an imported
/// PSBT.
fn tx_source(
    psbt_manager: &PsbtManager,
    txids: impl IntoIterator<Item = Txid>,
) -> anyhow::Result<coord_fee_bump::TxSource> {
    for txid in txids {
        if psbt_manager.with_txid(&txid)?.is_some() {
            return Ok(coord_fee_bump::TxSource::ImportedPsbt);
        }
    }
    Ok(coord_fee_bump::TxSource::Send)
}

fn parse_txid(txid: &str) -> Result<Txid, FeeBumpPlanError> {
    Txid::from_str(txid).map_err(|_| FeeBumpPlanError {
        message: format!("{txid} is not a transaction id."),
        rate_dependent: false,
    })
}

impl SuperWallet {
    /// Which bumps the pending transaction `txid` allows. None for anything else.
    ///
    /// Not `sync`: answering canonicalizes the wallet's whole history, which on a large wallet,
    /// or behind a sync holding the wallet lock, takes long enough to drop frames.
    pub fn fee_bump_options(&self, master_appkey: MasterAppkey, txid: String) -> FeeBumpOptions {
        let Ok(txid) = parse_txid(&txid) else {
            return FeeBumpOptions::NONE;
        };
        let options = self
            .inner
            .lock()
            .unwrap()
            .fee_bump_options(master_appkey, txid);
        FeeBumpOptions {
            increase_fee: options.increase_fee.is_ok(),
            cancel: options.cancel.is_ok(),
            cpfp: options.cpfp.is_ok(),
        }
    }

    /// Plan replacing `txid` with a transaction that pays the same recipients and the miner
    /// `feerate` sat/vB, spending at most `max_inputs` coins.
    ///
    /// A transaction signed from an imported PSBT is in `psbt_manager` under its txid. Another
    /// program chose its outputs and can pay a change address of ours on purpose, so the wallet
    /// keeps every one of them. A bump of it keeps every input and output of the import but has a
    /// txid of its own, so the import is also looked for among what `txid` replaced keeping
    /// every output. The PSBTs live in the app's database, which the wallet can't read, so they
    /// are looked up here, without holding the wallet lock.
    #[frb(sync)]
    pub fn plan_increase_fee(
        &self,
        master_appkey: MasterAppkey,
        txid: String,
        feerate: f64,
        max_inputs: Option<u32>,
        psbt_manager: &PsbtManager,
    ) -> Result<FeeBumpPlan, FeeBumpPlanError> {
        let txid = parse_txid(&txid)?;
        let replaced = self
            .inner
            .lock()
            .unwrap()
            .txids_replaced_keeping_outputs(txid);
        let source = tx_source(psbt_manager, [txid].into_iter().chain(replaced))?;
        Ok(self
            .inner
            .lock()
            .unwrap()
            .plan_increase_fee(
                master_appkey,
                txid,
                feerate,
                max_inputs.map(|n| n as usize),
                source,
            )
            .map(FeeBumpPlan)?)
    }

    /// Plan replacing `txid` with a transaction that pays everything it spends back to this
    /// wallet, less a fee of `feerate` sat/vB.
    #[frb(sync)]
    pub fn plan_cancel(
        &self,
        master_appkey: MasterAppkey,
        txid: String,
        feerate: f64,
        max_inputs: Option<u32>,
    ) -> Result<FeeBumpPlan, FeeBumpPlanError> {
        let txid = parse_txid(&txid)?;
        Ok(self
            .inner
            .lock()
            .unwrap()
            .plan_cancel(master_appkey, txid, feerate, max_inputs.map(|n| n as usize))
            .map(FeeBumpPlan)?)
    }

    /// Plan a child of `txid` that spends one of its outputs of ours back to this wallet, with a
    /// fee that gets the two confirmed at `feerate` sat/vB.
    #[frb(sync)]
    pub fn plan_cpfp(
        &self,
        master_appkey: MasterAppkey,
        txid: String,
        feerate: f64,
        max_inputs: Option<u32>,
    ) -> Result<FeeBumpPlan, FeeBumpPlanError> {
        let txid = parse_txid(&txid)?;
        Ok(self
            .inner
            .lock()
            .unwrap()
            .plan_cpfp(master_appkey, txid, feerate, max_inputs.map(|n| n as usize))
            .map(FeeBumpPlan)?)
    }

    /// Turn a bump plan into a signable transaction. A new change output takes its address the
    /// way a send's does, skipping every index an in-flight signing session holds (see
    /// [`Self::commit_send`]). Fails when the plan is dead: the transaction confirmed or was
    /// replaced, or a coin the plan adds was spent.
    #[frb(sync)]
    pub fn commit_fee_bump(
        &self,
        coord: RustAutoOpaque<Coordinator>,
        plan: &FeeBumpPlan,
    ) -> anyhow::Result<UnsignedTx> {
        let master_appkey = plan.0.master_appkey();
        let reserved = coord
            .blocking_read()
            .0
            .inner()
            .reserved_change_indices(master_appkey, BitcoinAccount::default());
        let template = self
            .inner
            .lock()
            .unwrap()
            .commit_fee_bump(&plan.0, reserved)?;
        UnsignedTx::new(template, master_appkey)
            .ok_or_else(|| anyhow::anyhow!("the fee bump spends none of our coins"))
    }
}

#[cfg(test)]
mod test {
    use super::{FeeBumpPlan, PsbtManager};
    use crate::test_wallet::TestWallet;
    use bitcoin::{Psbt, Transaction, Txid, Witness};
    use frostsnap_core::SignSessionId;
    use std::sync::{Arc, Mutex};

    fn psbt_manager() -> PsbtManager {
        PsbtManager::new(Arc::new(Mutex::new(
            rusqlite::Connection::open_in_memory().unwrap(),
        )))
    }

    /// Save `txid` as the import flow saves a PSBT it signs, returning its outputs.
    fn import(w: &TestWallet, psbt_manager: &PsbtManager, txid: Txid) -> Vec<bitcoin::TxOut> {
        let signed = w.super_wallet.inner.lock().unwrap().get_tx(txid);
        let mut unsigned = Transaction::clone(&signed.unwrap());
        for txin in &mut unsigned.input {
            txin.witness = Witness::new();
        }
        let outputs = unsigned.output.clone();
        psbt_manager
            .insert(
                &SignSessionId([1; SignSessionId::LEN]),
                &Psbt::from_unsigned_tx(unsigned).unwrap(),
            )
            .unwrap();
        outputs
    }

    fn increase_fee(
        w: &TestWallet,
        psbt_manager: &PsbtManager,
        txid: Txid,
        feerate: f64,
    ) -> FeeBumpPlan {
        w.super_wallet
            .plan_increase_fee(
                w.master_appkey,
                txid.to_string(),
                feerate,
                None,
                psbt_manager,
            )
            .unwrap()
    }

    /// `plan` committed and signed with a 64-byte signature per input, as it is broadcast.
    fn signed(w: &TestWallet, plan: &FeeBumpPlan) -> Transaction {
        let template = w
            .super_wallet
            .inner
            .lock()
            .unwrap()
            .commit_fee_bump(&plan.0, [])
            .unwrap();
        let mut tx = template.to_rust_bitcoin_tx();
        for txin in &mut tx.input {
            txin.witness = Witness::from_slice(&[[7u8; 64]]);
        }
        tx
    }

    /// Increase fee asks the app's saved PSBTs whether a transaction was imported. Another
    /// program's PSBT can pay a change address of ours on purpose, beside an outside payment and
    /// with no change, and a bump keeps that payment to the sat. Without a saved PSBT the same
    /// transaction is a send, and the fee comes out of its change.
    #[test]
    fn increase_fee_keeps_every_output_of_a_transaction_signed_from_an_imported_psbt() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let original = w.broadcast_spend(coin, 0, 399_500, 100_000);
        let extra = w.fund(4, 50_000);
        w.confirm(extra.txid);
        let psbt_manager = psbt_manager();

        // 10 sat/vB over 142 vB is 1,420 sat, 920 more than the original paid.
        let as_send = increase_fee(&w, &psbt_manager, original, 10.0);
        assert_eq!(as_send.added_input_count(), 0);
        assert_eq!(as_send.change_value(), Some(399_500 - 920));

        let kept = import(&w, &psbt_manager, original);
        let as_import = increase_fee(&w, &psbt_manager, original, 10.0);
        assert_eq!(as_import.added_input_count(), 1);
        let replacement = signed(&w, &as_import);
        assert_eq!(replacement.output[..2], kept[..], "both kept as they were");
        assert_eq!(replacement.output.len(), 3, "and new change after them");
    }

    /// A bump of an import has a txid of its own and no saved PSBT. When it left no change of
    /// its own, it looks exactly like a send with change, so a second bump finds the import
    /// through the inputs the two share, and still keeps the payment to our change address.
    #[test]
    fn a_second_increase_fee_keeps_every_output_of_an_imported_psbt() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let original = w.broadcast_spend(coin, 0, 399_500, 100_000);
        let psbt_manager = psbt_manager();
        let kept = import(&w, &psbt_manager, original);

        // At 10 sat/vB a 2,000 sat coin pays the 2,000 sat fee of 200 vB, and new change would
        // be 70 sat, below dust, so it goes to the fee too.
        let small = w.fund(4, 2_000);
        w.confirm(small.txid);
        let first = increase_fee(&w, &psbt_manager, original, 10.0);
        assert_eq!(first.added_input_count(), 1);
        assert_eq!(first.change_value(), None);
        let first = signed(&w, &first);
        assert_eq!(first.output, kept, "only the original's outputs");
        let first = w.broadcast_replacement(first);

        let extra = w.fund(5, 50_000);
        w.confirm(extra.txid);
        let second = increase_fee(&w, &psbt_manager, first, 20.0);
        assert_eq!(second.added_input_count(), 1);
        let second = signed(&w, &second);
        assert_eq!(second.output[..2], kept[..], "both kept as they were");
        assert_eq!(second.output.len(), 3, "and new change after them");
    }

    /// An import evicted from the mempool leaves its coin to spend again. A send that spends it
    /// pays somebody else, so it is no bump of the import and its change pays its fee.
    #[test]
    fn a_send_spending_the_coin_of_an_evicted_import_takes_the_fee_from_change() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let evicted = w.broadcast_spend(coin, 0, 399_500, 100_000);
        let psbt_manager = psbt_manager();
        import(&w, &psbt_manager, evicted);
        let send = w.broadcast_replacement(w.spend(coin, 1, 299_500, 200_000));
        let extra = w.fund(4, 50_000);
        w.confirm(extra.txid);

        // 10 sat/vB over 142 vB is 1,420 sat, 920 more than the send paid.
        let plan = increase_fee(&w, &psbt_manager, send, 10.0);
        assert_eq!(plan.added_input_count(), 0);
        assert_eq!(plan.change_value(), Some(299_500 - 920));
    }
}
