//! Labels as Dart drives them: the user's notes on transactions, addresses and coins, and their
//! export and import as a BIP-329 file. See [`frostsnap_coordinator::bitcoin::labels`] for how
//! labels are kept and inherited.

use anyhow::{anyhow, Result};
use bitcoin::{OutPoint, Txid};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::{
    bip329::{self, ImportError, ImportSummary},
    labels::{stored_label, LabelRef},
    wallet::CoordSuperWallet,
};
use frostsnap_core::{MasterAppkey, WireSignTask};
use std::str::FromStr;

use super::bitcoin::Transaction;
use super::coordinator::Coordinator;
use super::signing::UnsignedTx;
use super::super_wallet::SuperWallet;
use crate::frb_generated::RustAutoOpaque;

/// The sends of `master_appkey` the coordinator holds: being signed, or signed and not yet
/// broadcast. A send already seen on the network is in the wallet's own view too, which is
/// harmless here.
fn unbroadcast_sends(
    coord: &Coordinator,
    master_appkey: MasterAppkey,
) -> Vec<bitcoin::Transaction> {
    let key_id = master_appkey.key_id();
    let coord = coord.0.inner();
    let signing = coord
        .active_signing_sessions()
        .filter(|session| session.key_id == key_id)
        .map(|session| session.init.group_request.sign_task);
    let signed = coord
        .finished_signing_sessions()
        .values()
        .filter(|session| session.key_id == key_id)
        .map(|session| session.init.group_request.sign_task.clone());
    signing
        .chain(signed)
        .filter_map(|task| match task {
            WireSignTask::BitcoinTransaction(template) => Some(template.to_rust_bitcoin_tx()),
            _ => None,
        })
        .collect()
}

/// The record a label is on, named the way Dart already holds it: a transaction's txid, an
/// address string, or a coin's `txid:vout`.
#[derive(Debug, Clone)]
pub enum LabelRefFfi {
    Tx(String),
    Addr(String),
    Output(String),
}

impl LabelRefFfi {
    fn to_ref(&self) -> Result<LabelRef> {
        Ok(match self {
            LabelRefFfi::Tx(txid) => LabelRef::Tx(
                Txid::from_str(txid).map_err(|err| anyhow!("{txid} is not a txid: {err}"))?,
            ),
            LabelRefFfi::Addr(address) => LabelRef::Addr(address.clone()),
            LabelRefFfi::Output(outpoint) => LabelRef::Output(
                OutPoint::from_str(outpoint)
                    .map_err(|err| anyhow!("{outpoint} is not an outpoint: {err}"))?,
            ),
        })
    }
}

/// Said when a label that has to be given has nothing visible in it.
const NOTHING_VISIBLE: &str = "A label needs at least one visible character.";

/// What an import did. See [`ImportSummary`] for what each count covers.
#[derive(Debug, Clone)]
#[frb(non_opaque)]
pub struct ImportSummaryFfi {
    pub labels_set: usize,
    pub freezes_changed: usize,
    pub skipped_malformed: usize,
    pub skipped_not_stored: usize,
    pub skipped_unknown_type: usize,
    pub skipped_not_in_wallet: usize,
    pub skipped_other_wallet: usize,
    pub labels_truncated: usize,
    pub addresses_revealed: usize,
    pub skipped_ambiguous: usize,
    pub kept_send_labels: usize,
}

impl From<ImportSummary> for ImportSummaryFfi {
    fn from(summary: ImportSummary) -> Self {
        Self {
            labels_set: summary.labels_set,
            freezes_changed: summary.freezes_changed,
            skipped_malformed: summary.skipped_malformed,
            skipped_not_stored: summary.skipped_not_stored,
            skipped_unknown_type: summary.skipped_unknown_type,
            skipped_not_in_wallet: summary.skipped_not_in_wallet,
            skipped_other_wallet: summary.skipped_other_wallet,
            labels_truncated: summary.labels_truncated,
            addresses_revealed: summary.addresses_revealed,
            skipped_ambiguous: summary.skipped_ambiguous,
            kept_send_labels: summary.kept_send_labels,
        }
    }
}

/// Why an import changed nothing, for Dart to say in its own words. An import is one database
/// transaction, so each of these leaves the wallet as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportLabelsError {
    /// The file belongs to another wallet.
    OtherWallet,
    /// The database refused the file's labels.
    LabelsNotSaved,
    /// The database refused the file's freezes or unfreezes.
    FreezesNotSaved,
    /// The database refused to commit the import.
    NotCommitted,
}

impl SuperWallet {
    /// Label a transaction, address or coin, or clear a transaction's or coin's label with a
    /// blank one. Receive requires an address label, so one with nothing visible in it is refused
    /// rather than clearing the label. A fresh [`super::super_wallet::TxState`] goes to the
    /// wallet's stream afterwards, so every row that shows a label redraws.
    #[frb(sync)]
    pub fn set_label(
        &self,
        master_appkey: MasterAppkey,
        r: LabelRefFfi,
        label: String,
    ) -> Result<()> {
        let r = r.to_ref()?;
        if matches!(r, LabelRef::Addr(_)) && stored_label(&label)?.is_none() {
            return Err(anyhow!(NOTHING_VISIBLE));
        }
        let mut inner = self.inner.lock().unwrap();
        inner.set_label(master_appkey, r, &label)?;
        self.push_tx_state(&mut inner, master_appkey);
        Ok(())
    }

    /// Label a transaction from its details, or clear its own label with a blank one. A send's
    /// label is replace-only, like an address label: signing required one, so one with nothing
    /// visible in it is refused rather than clearing the label, even while the devices sign. The
    /// whole transaction is taken because no sync has seen a send being signed, so only the
    /// transaction itself can say what it spends.
    #[frb(sync)]
    pub fn set_tx_label(
        &self,
        master_appkey: MasterAppkey,
        tx: &Transaction,
        label: String,
    ) -> Result<()> {
        if tx.spends_ours() && stored_label(&label)?.is_none() {
            return Err(anyhow!(NOTHING_VISIBLE));
        }
        let mut inner = self.inner.lock().unwrap();
        inner.set_label(master_appkey, LabelRef::Tx(tx.raw_txid()), &label)?;
        self.push_tx_state(&mut inner, master_appkey);
        Ok(())
    }

    /// The label kept on `r` itself, if any. A ref that does not parse has none.
    #[frb(sync)]
    pub fn label(&self, master_appkey: MasterAppkey, r: LabelRefFfi) -> Option<String> {
        let r = r.to_ref().ok()?;
        let inner = self.inner.lock().unwrap();
        inner.label(master_appkey, &r).map(str::to_owned)
    }

    /// What a coin is called: its own label, else its address's if received, else its
    /// transaction's if change.
    ///
    /// `outpoint` is borrowed so the caller's coin keeps it, as [`Self::set_coin_frozen`] does.
    #[frb(sync)]
    pub fn output_label(&self, master_appkey: MasterAppkey, outpoint: &OutPoint) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .output_label(master_appkey, *outpoint)
    }

    /// Label a send signed from a PSBT, the way a send built here is labelled when it commits:
    /// the label goes on the transaction and the wallet's change. Done before signing starts,
    /// since a PSBT has no commit of its own. A label with nothing visible is refused.
    #[frb(sync)]
    pub fn label_unsigned_tx(
        &self,
        master_appkey: MasterAppkey,
        unsigned_tx: &UnsignedTx,
        label: String,
    ) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.label_send(master_appkey, unsigned_tx.template(), &label)?;
        self.push_tx_state(&mut inner, master_appkey);
        Ok(())
    }

    /// What a transaction is called: its own label, else, for a received transaction, its
    /// receive address's label. A txid that does not parse has none.
    #[frb(sync)]
    pub fn tx_label(&self, master_appkey: MasterAppkey, txid: String) -> Option<String> {
        let txid = Txid::from_str(&txid).ok()?;
        self.inner.lock().unwrap().tx_label(master_appkey, txid)
    }

    /// Note that the wallet is about to be deleted, with its frozen coins, before its key goes.
    /// Nothing is forgotten yet. See [`frostsnap_coordinator::bitcoin::forget`] for how a
    /// deletion runs, and resumes after the app stops partway.
    #[frb(sync)]
    pub fn begin_forget_wallet(&self, master_appkey: MasterAppkey) -> Result<()> {
        self.inner
            .lock()
            .unwrap()
            .begin_forget_wallet(master_appkey)
    }

    /// Drop the note of a deletion whose key couldn't be deleted. The wallet keeps its labels and
    /// freezes.
    #[frb(sync)]
    pub fn cancel_forget_wallet(&self, master_appkey: MasterAppkey) -> Result<()> {
        self.inner
            .lock()
            .unwrap()
            .cancel_forget_wallet(master_appkey)
    }

    /// Forget what only this app knew of the wallet, now its key is gone: its labels and frozen
    /// coins, in one database transaction. Restoring the key later brings neither back. When the
    /// database refuses, the note stays and the next launch finishes the deletion.
    #[frb(sync)]
    pub fn finish_forget_wallet(&self, master_appkey: MasterAppkey) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.finish_forget_wallet(master_appkey)?;
        self.push_tx_state(&mut inner, master_appkey);
        Ok(())
    }

    /// Finish each wallet deletion the app stopped partway through, once its key is gone from
    /// `coord`, and drop the note of one whose key is still there. Run at launch.
    #[frb(ignore)]
    pub(crate) fn finish_pending_deletions(&self, coord: &Coordinator) -> Result<()> {
        self.inner
            .lock()
            .unwrap()
            .finish_pending_deletions(|key| coord.0.get_frost_key(key.key_id()).is_some())
    }

    /// The wallet's labels and frozen coins as a BIP-329 file. Takes the coordinator for the
    /// sends it holds that no sync has seen, whose labels belong in the file too.
    pub fn export_labels(
        &self,
        coord: RustAutoOpaque<Coordinator>,
        master_appkey: MasterAppkey,
    ) -> String {
        let unbroadcast = unbroadcast_sends(&coord.blocking_read(), master_appkey);
        bip329::export_labels(&mut self.inner.lock().unwrap(), master_appkey, &unbroadcast)
    }

    /// Apply a BIP-329 file to the wallet. Labels and freezes both feed the wallet's views, so a
    /// fresh [`super::super_wallet::TxState`] follows an import that changed anything.
    ///
    /// Takes the coordinator for the sends it holds that no sync has seen: committed, or signed
    /// and not yet broadcast. Their records are the wallet's, and the wallet alone cannot tell.
    pub fn import_labels(
        &self,
        coord: RustAutoOpaque<Coordinator>,
        master_appkey: MasterAppkey,
        text: String,
    ) -> Result<ImportSummaryFfi, ImportLabelsError> {
        // Read from the coordinator and let go of it before taking the wallet, so the two locks
        // are never held together.
        let unbroadcast = unbroadcast_sends(&coord.blocking_read(), master_appkey);
        let mut inner = self.inner.lock().unwrap();
        let summary = bip329::import_labels(&mut inner, master_appkey, &text, &unbroadcast)
            .map_err(|err| {
                let reason = match err {
                    ImportError::OtherWallet => ImportLabelsError::OtherWallet,
                    ImportError::Labels(_) => ImportLabelsError::LabelsNotSaved,
                    ImportError::Freezes(_) => ImportLabelsError::FreezesNotSaved,
                    ImportError::Commit(_) => ImportLabelsError::NotCommitted,
                };
                // The reason alone. The app's log is shared for support, so nothing from the file
                // goes in it.
                tracing::warn!(reason = ?reason, "import refused");
                reason
            })?;
        self.push_tx_state(&mut inner, master_appkey);
        Ok(summary.into())
    }

    #[frb(ignore)]
    fn push_tx_state(&self, inner: &mut CoordSuperWallet, master_appkey: MasterAppkey) {
        let wallet_streams = self.wallet_streams.lock().unwrap();
        if let Some(stream) = wallet_streams.get(&master_appkey) {
            if let Err(err) = stream.add(inner.list_transactions(master_appkey).into()) {
                tracing::error!(err = err.to_string(), "failed to push label change");
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::api::send::SendPlan;
    use crate::frb_generated::RustAutoOpaque;
    use crate::test_signer::TestSigner;
    use crate::test_wallet::{TestWallet, NETWORK};
    use bitcoin::OutPoint;
    use frostsnap_coordinator::bitcoin::send::{CoinChoice, SendRequest};
    use frostsnap_core::{tweak::Keychain, AccessStructureRef, DeviceId};

    fn address_of(w: &TestWallet, coin: OutPoint) -> String {
        let txout = w
            .super_wallet
            .inner
            .lock()
            .unwrap()
            .get_txout(coin)
            .unwrap();
        bitcoin::Address::from_script(&txout.script_pubkey, NETWORK)
            .unwrap()
            .to_string()
    }

    fn label(w: &TestWallet, r: LabelRefFfi) -> Option<String> {
        w.super_wallet.label(w.master_appkey, r)
    }

    /// The labels Dart sets come back after a relaunch, each kind named the way Dart names it.
    #[test]
    fn labels_set_from_dart_survive_a_reload() {
        let mut w = TestWallet::new();
        let coin = w.fund(0, 100_000);
        let address = address_of(&w, coin);
        let set = |w: &TestWallet, r: LabelRefFfi, label: &str| {
            w.super_wallet
                .set_label(w.master_appkey, r, label.into())
                .unwrap()
        };
        set(&w, LabelRefFfi::Tx(coin.txid.to_string()), "Salary");
        set(&w, LabelRefFfi::Addr(address.clone()), "Acme payroll");
        set(&w, LabelRefFfi::Output(coin.to_string()), "Kept apart");

        w.reload();
        assert_eq!(
            label(&w, LabelRefFfi::Tx(coin.txid.to_string())).as_deref(),
            Some("Salary")
        );
        assert_eq!(
            label(&w, LabelRefFfi::Addr(address)).as_deref(),
            Some("Acme payroll")
        );
        assert_eq!(
            label(&w, LabelRefFfi::Output(coin.to_string())).as_deref(),
            Some("Kept apart")
        );
    }

    #[test]
    fn a_coin_shows_its_address_label_until_it_has_its_own() {
        let w = TestWallet::new();
        let coin = w.fund(0, 100_000);
        let address = address_of(&w, coin);
        w.super_wallet
            .set_label(w.master_appkey, LabelRefFfi::Addr(address), "Acme".into())
            .unwrap();
        assert_eq!(
            w.super_wallet
                .output_label(w.master_appkey, &coin)
                .as_deref(),
            Some("Acme")
        );
        w.super_wallet
            .set_label(
                w.master_appkey,
                LabelRefFfi::Output(coin.to_string()),
                "Kept apart".into(),
            )
            .unwrap();
        assert_eq!(
            w.super_wallet
                .output_label(w.master_appkey, &coin)
                .as_deref(),
            Some("Kept apart")
        );
    }

    #[test]
    fn a_ref_that_does_not_parse_is_refused() {
        let w = TestWallet::new();
        assert!(w
            .super_wallet
            .set_label(w.master_appkey, LabelRefFfi::Tx("nope".into()), "x".into())
            .is_err());
        assert!(w
            .super_wallet
            .set_label(
                w.master_appkey,
                LabelRefFfi::Output("nope:1".into()),
                "x".into()
            )
            .is_err());
        assert_eq!(label(&w, LabelRefFfi::Tx("nope".into())), None);
    }

    /// A wallet with its coordinator, as the app has them: the coordinator holds the key, the
    /// device that signs for it, and its signing sessions.
    struct Signed {
        w: TestWallet,
        coord: RustAutoOpaque<Coordinator>,
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
    }

    fn signed_wallet() -> Signed {
        let TestSigner {
            coordinator,
            access_structure_ref,
            master_appkey,
            device_id,
        } = TestSigner::new(NETWORK);
        Signed {
            w: TestWallet::with_key(master_appkey),
            coord: RustAutoOpaque::new(coordinator),
            access_structure_ref,
            device_id,
        }
    }

    /// Export from Dart, lose the labels and the freeze, import from Dart: everything is back and
    /// the summary counts what the import did.
    #[test]
    fn an_export_imports_back_through_the_bridge() {
        let Signed { w, coord, .. } = signed_wallet();
        let coin = w.fund(0, 100_000);
        let r = || LabelRefFfi::Output(coin.to_string());
        w.super_wallet
            .set_label(w.master_appkey, r(), "Kept apart".into())
            .unwrap();
        w.set_frozen(coin, true);
        let exported = w.super_wallet.export_labels(coord.clone(), w.master_appkey);

        w.super_wallet
            .set_label(w.master_appkey, r(), String::new())
            .unwrap();
        w.set_frozen(coin, false);
        let summary = w
            .super_wallet
            .import_labels(coord, w.master_appkey, exported)
            .unwrap();
        assert_eq!(summary.labels_set, 1);
        assert_eq!(summary.freezes_changed, 1);
        assert_eq!(label(&w, r()).as_deref(), Some("Kept apart"));
        assert!(w.super_wallet.list_coins(w.master_appkey)[0].frozen);
    }

    /// Another wallet's file is refused by name, so Dart can say whose file it is.
    #[test]
    fn another_wallets_file_is_refused_as_other_wallet() {
        let Signed { w, coord, .. } = signed_wallet();
        let other = TestWallet::new();
        let coin = other.fund(0, 100_000);
        // The address is what names the file's wallet: the export carries no origin.
        other
            .super_wallet
            .set_label(
                other.master_appkey,
                LabelRefFfi::Addr(address_of(&other, coin)),
                "Theirs".into(),
            )
            .unwrap();
        let theirs = other
            .super_wallet
            .export_labels(coord.clone(), other.master_appkey);
        assert!(matches!(
            w.super_wallet.import_labels(coord, w.master_appkey, theirs),
            Err(ImportLabelsError::OtherWallet)
        ));
    }

    /// A send committed and handed to the devices, but not yet broadcast, is the wallet's, though
    /// no sync has seen it. Its labels come back from an export the same as any others.
    #[test]
    fn an_unbroadcast_sends_labels_import_again() {
        let Signed {
            w,
            coord,
            access_structure_ref,
            device_id,
        } = signed_wallet();
        w.fund(3, 100_000);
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
                SendRequest {
                    recipients: vec![(recipient, 30_000)],
                    drain: None,
                    coins: CoinChoice::Automatic,
                },
                1.0,
                None,
            )
            .unwrap();
        let unsigned = w
            .super_wallet
            .commit_send(coord.clone(), &SendPlan(plan), "Rent".into())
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
        let tx = unsigned.details();
        let change = tx
            .inner
            .output
            .iter()
            .position(|txout| {
                tx.is_mine
                    .get(&txout.script_pubkey)
                    .is_some_and(|path| path.account_keychain.keychain == Keychain::Internal)
            })
            .expect("the send pays change");
        let refs = [
            LabelRefFfi::Tx(tx.txid.clone()),
            LabelRefFfi::Output(format!("{}:{change}", tx.txid)),
        ];
        for r in refs.clone() {
            w.super_wallet
                .set_label(w.master_appkey, r, "Rent".into())
                .unwrap();
        }
        let exported = w.super_wallet.export_labels(coord.clone(), w.master_appkey);
        for r in refs.clone() {
            w.super_wallet
                .set_label(w.master_appkey, r, String::new())
                .unwrap();
        }

        let summary = w
            .super_wallet
            .import_labels(coord, w.master_appkey, exported)
            .unwrap();
        assert_eq!(summary.skipped_not_in_wallet, 0);
        assert_eq!(summary.labels_set, 2);
        for r in refs {
            assert_eq!(label(&w, r).as_deref(), Some("Rent"));
        }
    }

    /// What Receive saves is a label a person can read. An address label is mandatory, so one
    /// of nothing visible is refused rather than taken as clearing the label.
    #[test]
    fn an_address_label_of_nothing_visible_is_refused() {
        let w = TestWallet::new();
        let coin = w.fund(0, 100_000);
        let r = || LabelRefFfi::Addr(address_of(&w, coin));
        for invisible in ["\u{1}", "\u{200b}", "\t", "   "] {
            assert!(
                w.super_wallet
                    .set_label(w.master_appkey, r(), invisible.into())
                    .is_err(),
                "{invisible:?} is refused"
            );
        }
        assert_eq!(label(&w, r()), None);
        w.super_wallet
            .set_label(w.master_appkey, r(), "  Acme payroll".into())
            .unwrap();
        assert_eq!(label(&w, r()).as_deref(), Some("Acme payroll"));
    }

    /// A received transaction reads its address's label through the bridge, the way every
    /// transaction row asks for one.
    #[test]
    fn a_received_transaction_is_named_by_its_address() {
        let w = TestWallet::new();
        let coin = w.fund(0, 100_000);
        w.super_wallet
            .set_label(
                w.master_appkey,
                LabelRefFfi::Addr(address_of(&w, coin)),
                "Acme payroll".into(),
            )
            .unwrap();
        assert_eq!(
            w.super_wallet
                .tx_label(w.master_appkey, coin.txid.to_string())
                .as_deref(),
            Some("Acme payroll")
        );
        assert_eq!(
            w.super_wallet.tx_label(w.master_appkey, "nope".into()),
            None
        );
    }

    /// A deleted wallet's labels and freezes go once its key is gone. Restoring the key later
    /// finds every coin spendable and no labels.
    #[test]
    fn a_deleted_wallet_restored_has_no_labels_or_freezes() {
        let mut w = TestWallet::new();
        let coin = w.fund(0, 100_000);
        let r = || LabelRefFfi::Tx(coin.txid.to_string());
        w.super_wallet
            .set_label(w.master_appkey, r(), "Salary".into())
            .unwrap();
        w.set_frozen(coin, true);

        w.super_wallet.begin_forget_wallet(w.master_appkey).unwrap();
        w.super_wallet
            .finish_forget_wallet(w.master_appkey)
            .unwrap();
        w.reload();
        w.super_wallet.next_address(w.master_appkey);
        assert_eq!(label(&w, r()), None);
        let coins = w.super_wallet.list_coins(w.master_appkey);
        assert_eq!(coins.len(), 1, "the coin is still the wallet's");
        assert!(!coins[0].frozen, "and it comes back spendable");
    }

    /// A deletion the app stopped partway through is dropped at the next launch while the key is
    /// still there, so the wallet keeps its labels and freezes. Once the key is gone, the next
    /// launch finishes the deletion.
    #[test]
    fn a_launch_finishes_a_deletion_only_once_the_key_is_gone() {
        let Signed { mut w, coord, .. } = signed_wallet();
        let coin = w.fund(0, 100_000);
        let r = || LabelRefFfi::Tx(coin.txid.to_string());
        w.super_wallet
            .set_label(w.master_appkey, r(), "Salary".into())
            .unwrap();
        w.set_frozen(coin, true);

        w.super_wallet.begin_forget_wallet(w.master_appkey).unwrap();
        w.reload();
        w.super_wallet
            .finish_pending_deletions(&coord.blocking_read())
            .unwrap();
        w.super_wallet.next_address(w.master_appkey);
        assert_eq!(label(&w, r()).as_deref(), Some("Salary"));
        assert!(w.super_wallet.list_coins(w.master_appkey)[0].frozen);

        w.super_wallet.begin_forget_wallet(w.master_appkey).unwrap();
        coord
            .blocking_read()
            .delete_key(w.master_appkey.key_id())
            .unwrap();
        w.reload();
        w.super_wallet
            .finish_pending_deletions(&coord.blocking_read())
            .unwrap();
        w.super_wallet.next_address(w.master_appkey);
        assert_eq!(label(&w, r()), None);
        assert!(!w.super_wallet.list_coins(w.master_appkey)[0].frozen);
    }

    /// Everything `run` logs, the way the app's log holds it.
    fn logged(run: impl FnOnce()) -> String {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = log.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The app's log is shared for support, so a refused file's origin, another wallet's key
    /// origin, never reaches the log. The log says only why the import was refused.
    #[test]
    fn a_refused_files_origin_never_reaches_the_log() {
        let Signed { w, coord, .. } = signed_wallet();
        let file = format!(
            "{{\"type\":\"tx\",\"ref\":\"{}\",\"label\":\"Theirs\",\"origin\":\"tr([0badc0de/7/7])\"}}\n",
            "ab".repeat(32)
        );
        let log = logged(|| {
            assert!(matches!(
                w.super_wallet.import_labels(coord, w.master_appkey, file),
                Err(ImportLabelsError::OtherWallet)
            ))
        });
        assert!(log.contains("import refused"), "{log}");
        assert!(log.contains("OtherWallet"), "the log says why: {log}");
        assert!(!log.contains("0badc0de"), "{log}");
    }

    /// A send being signed keeps its label through an import, even one whose record of the
    /// send has an empty label. The signing session is what tells the import the transaction is
    /// a send of this wallet.
    #[test]
    fn an_import_keeps_the_label_of_a_send_being_signed() {
        let Signed {
            w,
            coord,
            access_structure_ref,
            device_id,
        } = signed_wallet();
        let coin = w.fund(3, 500_000);
        let unsigned = w
            .super_wallet
            .psbt_to_unsigned_tx(
                &w.psbt_spending(coin, 3, 500_000),
                w.master_appkey,
                &mut TestWallet::no_signers(),
            )
            .unwrap();
        w.super_wallet
            .label_unsigned_tx(w.master_appkey, &unsigned, "Rent".into())
            .unwrap();
        let _signing = coord
            .blocking_read()
            .start_signing_tx(
                access_structure_ref,
                &unsigned,
                &w.super_wallet,
                vec![device_id],
            )
            .unwrap();
        let txid = unsigned.details().txid;
        let file = format!("{{\"type\":\"tx\",\"ref\":\"{txid}\",\"label\":\"\"}}\n");
        let summary = w
            .super_wallet
            .import_labels(coord, w.master_appkey, file)
            .unwrap();
        assert_eq!(summary.kept_send_labels, 1);
        assert_eq!(label(&w, LabelRefFfi::Tx(txid)).as_deref(), Some("Rent"));
    }

    /// A transaction that spends one of the wallet's coins is a send, and keeps its label,
    /// even when the wallet's balance grows, as in a payjoin, or when a co-signer's input leaves
    /// the balance unknown.
    #[test]
    fn a_psbt_that_spends_our_coin_keeps_its_label_whatever_the_balance() {
        use bitcoin::hashes::Hash;
        use bitcoin::{Amount, TxIn, TxOut};
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let mut psbt = w.psbt_spending(coin, 3, 500_000);
        psbt.unsigned_tx.input.push(TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([23; 32]), 0),
            ..Default::default()
        });
        let foreign = bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .require_network(NETWORK)
            .unwrap();
        psbt.inputs.push(bitcoin::psbt::Input {
            witness_utxo: Some(TxOut {
                value: Amount::from_sat(500_000),
                script_pubkey: foreign.script_pubkey(),
            }),
            ..Default::default()
        });
        psbt.unsigned_tx.output[0].value = Amount::from_sat(999_000);
        let ours = w.psbt_spending(coin, 4, 500_000).inputs.remove(0);
        psbt.outputs[0].tap_internal_key = ours.tap_internal_key;
        psbt.outputs[0].tap_key_origins = ours.tap_key_origins;
        let unsigned = w
            .super_wallet
            .psbt_to_unsigned_tx(&psbt, w.master_appkey, &mut TestWallet::no_signers())
            .unwrap();
        let tx = unsigned.details();
        assert!(
            tx.balance_delta().unwrap() > 0,
            "the wallet's balance grows"
        );
        w.super_wallet
            .label_unsigned_tx(w.master_appkey, &unsigned, "Payjoin".into())
            .unwrap();
        assert!(w
            .super_wallet
            .set_tx_label(w.master_appkey, &tx, String::new())
            .is_err());
        assert_eq!(
            label(&w, LabelRefFfi::Tx(tx.txid.clone())).as_deref(),
            Some("Payjoin")
        );
    }

    /// A PSBT signed here is a send too, and needs a label before signing starts. Its label goes
    /// on the transaction, and one of nothing visible is refused.
    #[test]
    fn a_psbt_send_takes_its_label_before_signing() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let unsigned = w
            .super_wallet
            .psbt_to_unsigned_tx(
                &w.psbt_spending(coin, 3, 500_000),
                w.master_appkey,
                &mut TestWallet::no_signers(),
            )
            .unwrap();
        assert!(w
            .super_wallet
            .label_unsigned_tx(w.master_appkey, &unsigned, "\u{200b}".into())
            .is_err());
        w.super_wallet
            .label_unsigned_tx(w.master_appkey, &unsigned, "Rent".into())
            .unwrap();
        assert_eq!(
            label(&w, LabelRefFfi::Tx(unsigned.details().txid)).as_deref(),
            Some("Rent")
        );
    }

    /// The coin list carries what each coin is called, so the Coins page and the coin picker
    /// show it without asking again per row.
    #[test]
    fn the_coin_list_names_each_coin() {
        let w = TestWallet::new();
        let labelled = w.fund(0, 100_000);
        let plain = w.fund(1, 50_000);
        w.super_wallet
            .set_label(
                w.master_appkey,
                LabelRefFfi::Addr(address_of(&w, labelled)),
                "Acme payroll".into(),
            )
            .unwrap();
        let coins = w.super_wallet.list_coins(w.master_appkey);
        let label_of = |coin: OutPoint| {
            coins
                .iter()
                .find(|c| c.outpoint == coin)
                .unwrap()
                .label
                .clone()
        };
        assert_eq!(label_of(labelled).as_deref(), Some("Acme payroll"));
        assert_eq!(label_of(plain), None);
    }
}
