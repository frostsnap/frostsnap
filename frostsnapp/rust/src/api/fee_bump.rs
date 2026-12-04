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
    #[frb(sync)]
    pub fn plan_increase_fee(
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
            .plan_increase_fee(master_appkey, txid, feerate, max_inputs.map(|n| n as usize))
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
