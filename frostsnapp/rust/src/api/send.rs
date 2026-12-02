//! The send flow's plan-then-commit boundary as Dart drives it: confirming the amount builds a
//! [`SendPlan`] (see [`super::transaction::BuildTxState::try_finish`]), the review UI reads its
//! numbers, and signing passes it back through [`SuperWallet::commit_send`]. The plan is a pure
//! value — holding, dropping, or rebuilding one costs the wallet nothing.

use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::{labels::stored_label, send as coord_send};
use frostsnap_coordinator::frostsnap_core::tweak::BitcoinAccount;

use super::coordinator::Coordinator;
use super::signing::UnsignedTx;
use super::super_wallet::SuperWallet;
use crate::frb_generated::RustAutoOpaque;

/// A finished coin selection that has reserved nothing.
#[frb(opaque)]
pub struct SendPlan(pub(crate) coord_send::SendPlan);

impl SendPlan {
    #[frb(sync, type_64bit_int)]
    pub fn fee(&self) -> u64 {
        self.0.fee()
    }

    #[frb(sync, type_64bit_int)]
    pub fn change_value(&self) -> Option<u64> {
        self.0.change_value()
    }

    /// What the plan pays this recipient. The review screen must read the amount from here
    /// rather than re-asking the wallet: under send max the wallet's answer tracks deposits
    /// that land after planning, and the plan does not.
    #[frb(sync, type_64bit_int)]
    pub fn recipient_value(&self, index: u32) -> Option<u64> {
        self.0.recipient_value(index as usize)
    }

    #[frb(sync)]
    pub fn input_count(&self) -> u32 {
        self.0.input_count() as u32
    }

    #[frb(sync, type_64bit_int)]
    pub fn input_total(&self) -> u64 {
        self.0.input_total()
    }
}

/// Why a consolidation could not be planned.
#[derive(Debug, Clone)]
pub struct ConsolidatePlanError {
    /// For the user.
    pub message: String,
    /// Whether a different feerate could plan what this one refused.
    pub rate_dependent: bool,
}

impl From<anyhow::Error> for ConsolidatePlanError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            rate_dependent: error
                .downcast_ref::<coord_send::ConsolidateError>()
                .is_some_and(coord_send::ConsolidateError::rate_dependent),
            message: error.to_string(),
        }
    }
}

impl SuperWallet {
    /// Plan merging every coin worth moving at `feerate` into one, the largest `max_inputs` of
    /// them with a cap. Frozen coins are not the wallet's to move, so they are left out before the
    /// cap applies. Commit through [`Self::commit_send`] like any send plan.
    #[frb(sync)]
    pub fn plan_consolidate_wallet(
        &self,
        master_appkey: frostsnap_core::MasterAppkey,
        feerate: f32,
        max_inputs: Option<u32>,
    ) -> Result<SendPlan, ConsolidatePlanError> {
        self.inner
            .lock()
            .unwrap()
            .plan_consolidate_wallet(master_appkey, feerate, max_inputs.map(|n| n as usize))
            .map(SendPlan)
            .map_err(ConsolidatePlanError::from)
    }

    /// Plan moving every stranded coin worth moving at `feerate` where a restore can find it:
    /// the nudge's remedy.
    #[frb(sync)]
    pub fn plan_consolidate_stranded(
        &self,
        master_appkey: frostsnap_core::MasterAppkey,
        feerate: f32,
        max_inputs: Option<u32>,
    ) -> Result<SendPlan, ConsolidatePlanError> {
        self.inner
            .lock()
            .unwrap()
            .plan_consolidate_stranded(master_appkey, feerate, max_inputs.map(|n| n as usize))
            .map(SendPlan)
            .map_err(ConsolidatePlanError::from)
    }

    /// Turn a plan into a signable transaction — the single point that allocates the change
    /// address. The change index skips every index reserved by an in-flight signing session
    /// (active AND finished-but-unbroadcast, queried live from the coordinator — the wallet
    /// stores no reservation state). Fails if the wallet no longer holds a planned input
    /// (spent since planning); the plan is dead then and the flow builds a new one.
    ///
    /// `label` goes on the transaction and its change in the same call, so a send closed before
    /// signing is labelled already when it reopens. Every send needs one, so it is a plain
    /// `String`: no caller can leave it out. It is checked before the plan commits, so a label the
    /// wallet would refuse, past the limit or with nothing visible in it, commits nothing.
    #[frb(sync)]
    pub fn commit_send(
        &self,
        coord: RustAutoOpaque<Coordinator>,
        plan: &SendPlan,
        label: String,
    ) -> anyhow::Result<UnsignedTx> {
        if stored_label(&label)?.is_none() {
            return Err(anyhow::anyhow!(
                "A label needs at least one visible character."
            ));
        }
        // The wallet only has the default account today; naming it here keeps that assumption
        // at one visible call site.
        let reserved = coord
            .blocking_read()
            .0
            .inner()
            .reserved_change_indices(plan.0.master_appkey(), BitcoinAccount::default());
        let mut inner = self.inner.lock().unwrap();
        let template_tx = inner.commit_send(&plan.0, reserved)?;
        inner.label_send(plan.0.master_appkey(), &template_tx, &label)?;
        UnsignedTx::new(template_tx, plan.0.master_appkey())
            .ok_or_else(|| anyhow::anyhow!("the committed transaction spends none of our coins"))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::api::labels::LabelRefFfi;
    use crate::frb_generated::RustAutoOpaque;
    use crate::test_signer::TestSigner;
    use crate::test_wallet::{TestWallet, NETWORK};
    use std::str::FromStr;

    /// A plan paying 30,000 sats from `w`, with change.
    fn plan(w: &TestWallet) -> SendPlan {
        let recipient = bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .require_network(NETWORK)
            .unwrap();
        let plan = w
            .super_wallet
            .inner
            .lock()
            .unwrap()
            .plan_send(
                w.master_appkey,
                coord_send::SendRequest {
                    recipients: vec![(recipient, 30_000)],
                    drain: None,
                    coins: coord_send::CoinChoice::Automatic,
                },
                1.0,
                None,
            )
            .unwrap();
        assert!(plan.change_value().is_some(), "the fixture pays change");
        SendPlan(plan)
    }

    fn label(w: &TestWallet, r: LabelRefFfi) -> Option<String> {
        w.super_wallet.label(w.master_appkey, r)
    }

    /// The change output of `tx`, the one the wallet pays back to itself.
    fn change_vout(tx: &crate::api::bitcoin::Transaction) -> usize {
        tx.inner
            .output
            .iter()
            .position(|txout| {
                tx.is_mine.get(&txout.script_pubkey).is_some_and(|path| {
                    path.account_keychain.keychain == frostsnap_core::tweak::Keychain::Internal
                })
            })
            .expect("the send pays change")
    }

    /// A send committed with a label and handed to the devices, then left unsigned while the app
    /// closes, comes back on the next launch the way the wallet screen reopens it: from the
    /// coordinator's unbroadcast sends. The transaction and its change read the label from the
    /// moment of commit.
    #[test]
    fn a_send_reopened_before_signing_finishes_carries_its_label() {
        let crate::test_signer::TestSigner {
            coordinator,
            access_structure_ref,
            master_appkey,
            device_id,
        } = TestSigner::new(NETWORK);
        let mut w = TestWallet::with_key(master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(coordinator);
        let unsigned = w
            .super_wallet
            .commit_send(coord.clone(), &plan(&w), "Rent".into())
            .unwrap();
        coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id],
            )
            .unwrap();
        let committed = unsigned.details().txid;

        w.reload();
        let reopened = coord
            .blocking_read()
            .unbroadcasted_txs(&w.super_wallet, master_appkey)
            .into_iter()
            .map(|unbroadcast| unbroadcast.tx)
            .find(|tx| tx.txid == committed)
            .expect("the send reopens from the coordinator");
        assert_eq!(
            label(&w, LabelRefFfi::Tx(reopened.txid.clone())).as_deref(),
            Some("Rent")
        );
        let change = format!("{}:{}", reopened.txid, change_vout(&reopened));
        assert_eq!(
            label(&w, LabelRefFfi::Output(change)).as_deref(),
            Some("Rent")
        );
    }

    /// A send's label is mandatory. One of nothing visible is refused before the plan commits, so
    /// no send goes out unlabelled.
    #[test]
    fn a_label_of_nothing_visible_refuses_the_commit() {
        let signer = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(signer.master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(signer.coordinator);
        for invisible in ["\u{1}", "\u{200b}", "\t", "   "] {
            let committed = w
                .super_wallet
                .commit_send(coord.clone(), &plan(&w), invisible.into());
            let Err(err) = committed else {
                panic!("{invisible:?} committed");
            };
            assert_eq!(
                err.to_string(),
                "A label needs at least one visible character."
            );
        }
    }

    #[test]
    fn a_send_label_is_trimmed() {
        let signer = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(signer.master_appkey);
        w.fund(3, 100_000);
        let unsigned = w
            .super_wallet
            .commit_send(
                RustAutoOpaque::new(signer.coordinator),
                &plan(&w),
                "  Rent".into(),
            )
            .unwrap();
        assert_eq!(
            label(&w, LabelRefFfi::Tx(unsigned.details().txid)).as_deref(),
            Some("Rent")
        );
    }

    /// A send whose signing never starts never existed, so its labels go.
    #[test]
    fn a_send_whose_signing_fails_to_start_loses_its_labels() {
        let crate::test_signer::TestSigner {
            coordinator,
            master_appkey,
            device_id,
            ..
        } = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(coordinator);
        let unsigned = w
            .super_wallet
            .commit_send(coord.clone(), &plan(&w), "Rent".into())
            .unwrap();
        let made_up = frostsnap_core::AccessStructureRef {
            key_id: master_appkey.key_id(),
            access_structure_id: frostsnap_core::AccessStructureId([0; 32]),
        };
        assert!(coord
            .blocking_read()
            .start_signing_tx(made_up, &unsigned, &w.super_wallet, vec![device_id])
            .is_err());
        assert_eq!(label(&w, LabelRefFfi::Tx(unsigned.details().txid)), None);
    }

    /// Cancelling a send before it reached the network forgets the labels its commit gave it.
    #[test]
    fn a_cancelled_send_loses_its_labels() {
        let crate::test_signer::TestSigner {
            coordinator,
            access_structure_ref,
            master_appkey,
            device_id,
        } = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(coordinator);
        let unsigned = w
            .super_wallet
            .commit_send(coord.clone(), &plan(&w), "Rent".into())
            .unwrap();
        let tx = unsigned.details();
        let handle = coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id],
            )
            .unwrap();

        coord
            .blocking_read()
            .cancel_send(handle.session_id(), &w.super_wallet, master_appkey)
            .unwrap();
        assert_eq!(label(&w, LabelRefFfi::Tx(tx.txid.clone())), None);
        let change = format!("{}:{}", tx.txid, change_vout(&tx));
        assert_eq!(label(&w, LabelRefFfi::Output(change)), None);
    }

    /// A label the wallet would refuse is refused before the plan commits, so nothing is
    /// committed unlabelled.
    #[test]
    fn a_label_past_the_limit_refuses_the_commit() {
        let signer = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(signer.master_appkey);
        w.fund(3, 100_000);
        let committed = w.super_wallet.commit_send(
            RustAutoOpaque::new(signer.coordinator),
            &plan(&w),
            "a".repeat(256),
        );
        let Err(err) = committed else {
            panic!("a label past the limit committed");
        };
        assert_eq!(
            err.to_string(),
            "A label can be at most 255 characters long."
        );
    }

    /// Two sessions can sign one send, such as a PSBT loaded twice. Cancelling one leaves the
    /// other able to finish and go out, so the send keeps its labels.
    #[test]
    fn cancelling_one_session_keeps_another_sessions_labels() {
        let TestSigner {
            coordinator,
            access_structure_ref,
            master_appkey,
            device_id,
        } = TestSigner::with_streams(NETWORK, 2);
        let w = TestWallet::with_key(master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(coordinator);
        let unsigned = w
            .super_wallet
            .commit_send(coord.clone(), &plan(&w), "Rent".into())
            .unwrap();
        let txid = unsigned.details().txid;
        let mut first = coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id],
            )
            .unwrap();
        first.cancel();
        w.super_wallet
            .label_unsigned_tx(master_appkey, &unsigned, "Rent".into())
            .unwrap();
        let mut second = coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id],
            )
            .unwrap();
        second.cancel();
        assert_ne!(first.session_id(), second.session_id());

        coord
            .blocking_read()
            .cancel_send(second.session_id(), &w.super_wallet, master_appkey)
            .unwrap();
        assert!(coord
            .blocking_read()
            .unbroadcasted_txs(&w.super_wallet, master_appkey)
            .iter()
            .any(|tx| tx.tx.txid == txid));
        assert_eq!(
            label(&w, LabelRefFfi::Tx(txid)).as_deref(),
            Some("Rent"),
            "the surviving live send must keep its label"
        );
    }

    /// A start that fails beside a session already signing the same send leaves the send's labels
    /// alone: the live session can still sign the send and broadcast it.
    #[test]
    fn a_failed_start_keeps_a_live_sessions_labels() {
        let TestSigner {
            coordinator,
            access_structure_ref,
            master_appkey,
            device_id,
        } = TestSigner::with_streams(NETWORK, 2);
        let w = TestWallet::with_key(master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(coordinator);
        let unsigned = w
            .super_wallet
            .commit_send(coord.clone(), &plan(&w), "Rent".into())
            .unwrap();
        let txid = unsigned.details().txid;
        let mut live = coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id],
            )
            .unwrap();
        live.cancel();

        let spent = unsigned.template().inputs()[0].outpoint();
        w.super_wallet
            .inner
            .lock()
            .unwrap()
            .set_coin_frozen(master_appkey, spent, true)
            .unwrap();
        assert!(coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id]
            )
            .is_err());
        assert_eq!(label(&w, LabelRefFfi::Tx(txid)).as_deref(), Some("Rent"));
    }

    /// A send's label is replace-only, like an address label: signing required one, so a label
    /// with nothing visible is refused instead of clearing it, even before any sync has seen the
    /// send. A new label replaces it.
    #[test]
    fn a_sends_label_is_replace_only() {
        let signer = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(signer.master_appkey);
        w.fund(3, 100_000);
        let coord = RustAutoOpaque::new(signer.coordinator);
        let unsigned = w
            .super_wallet
            .commit_send(coord, &plan(&w), "Rent".into())
            .unwrap();
        let tx = unsigned.details();
        assert!(w
            .super_wallet
            .set_tx_label(w.master_appkey, &tx, " \u{200b} ".into())
            .is_err());
        assert_eq!(
            label(&w, LabelRefFfi::Tx(tx.txid.clone())).as_deref(),
            Some("Rent")
        );

        w.super_wallet
            .set_tx_label(w.master_appkey, &tx, "Rent for April".into())
            .unwrap();
        assert_eq!(
            label(&w, LabelRefFfi::Tx(tx.txid.clone())).as_deref(),
            Some("Rent for April")
        );
    }
}
