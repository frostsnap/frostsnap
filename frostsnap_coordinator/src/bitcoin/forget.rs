//! Forgetting a deleted wallet: its labels and its frozen coins, which only this app knows of.
//!
//! Deleting a wallet takes three steps the app can stop between: noting what to forget, deleting
//! the key, then forgetting. The note is kept in the database with the frozen coins that are the
//! wallet's, found while the wallet still tracks the key, since a freeze is kept by outpoint alone.
//! Labels and freezes go only once the key is gone, all in one database transaction with the note.
//!
//! When that transaction fails, the note records that the key is gone, in memory first and then
//! on disk. Anything that touches the wallet again finishes the deletion first, so a wallet the
//! user restores never shows the deleted wallet's labels, and a late finish never takes the
//! labels the restored wallet gained. A new deletion of the wallet waits for the old one. A
//! launch finishes a deletion when the key is gone or the note says it went, and drops the note
//! when the key was never deleted. So a wallet that remains never loses its labels or freezes,
//! and a deleted one never keeps them.

use super::{
    coins::FrozenCoinsMutation, handed_out::HandedOutChangeMutation, labels::LabelsMutation,
    wallet::CoordSuperWallet,
};
use crate::persist::{Persist, ToStringWrapper};
use anyhow::{anyhow, Result};
use bdk_chain::{bitcoin::OutPoint, rusqlite_impl::migrate_schema};
use frostsnap_core::MasterAppkey;
use rusqlite::params;
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

/// The deletions begun and not yet finished, by the wallet's key.
#[derive(Debug, Default)]
pub struct PendingDeletions {
    by_key: BTreeMap<MasterAppkey, PendingDeletion>,
}

/// A deletion begun and not yet finished.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PendingDeletion {
    /// The frozen coins that are the wallet's.
    frozen: BTreeSet<OutPoint>,
    /// Whether the key is known to be gone, so the deletion stands even if the key comes back.
    key_gone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingDeletionsMutation {
    Note {
        key: MasterAppkey,
        frozen: BTreeSet<OutPoint>,
    },
    KeyGone {
        key: MasterAppkey,
    },
    Clear {
        key: MasterAppkey,
    },
}

impl PendingDeletions {
    fn apply(&mut self, mutation: PendingDeletionsMutation) {
        match mutation {
            PendingDeletionsMutation::Note { key, frozen } => {
                self.by_key.insert(
                    key,
                    PendingDeletion {
                        frozen,
                        key_gone: false,
                    },
                );
            }
            PendingDeletionsMutation::KeyGone { key } => {
                if let Some(pending) = self.by_key.get_mut(&key) {
                    pending.key_gone = true;
                }
            }
            PendingDeletionsMutation::Clear { key } => {
                self.by_key.remove(&key);
            }
        }
    }
}

impl Persist<rusqlite::Connection> for PendingDeletions {
    type Update = Vec<PendingDeletionsMutation>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> Result<()> {
        const SCHEMA_NAME: &str = "frostsnap_pending_deletions";
        const MIGRATIONS: &[&str] = &[
            // Version 0. `frozen` holds the outpoints, separated by spaces.
            "CREATE TABLE IF NOT EXISTS fs_pending_deletions ( \
                master_appkey TEXT NOT NULL PRIMARY KEY, \
                frozen TEXT NOT NULL, \
                key_gone INTEGER NOT NULL DEFAULT 0 \
            )",
        ];
        let db_tx = conn.transaction()?;
        migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _: Self::LoadParams) -> Result<Self> {
        let mut stmt =
            conn.prepare("SELECT master_appkey, frozen, key_gone FROM fs_pending_deletions")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, ToStringWrapper<MasterAppkey>>(0)?.0,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?;
        let mut pending = PendingDeletions::default();
        for row in rows {
            let (key, frozen, key_gone) = row?;
            let frozen = frozen
                .split_whitespace()
                .map(OutPoint::from_str)
                .collect::<Result<_, _>>()
                .map_err(|err| anyhow!("a pending deletion names a bad outpoint: {err}"))?;
            pending
                .by_key
                .insert(key, PendingDeletion { frozen, key_gone });
        }
        Ok(pending)
    }

    fn persist_update(&self, conn: &mut rusqlite::Connection, update: Self::Update) -> Result<()> {
        let db_tx = conn.savepoint()?;
        for mutation in update {
            match mutation {
                PendingDeletionsMutation::Note { key, frozen } => {
                    let frozen = frozen
                        .iter()
                        .map(OutPoint::to_string)
                        .collect::<Vec<_>>()
                        .join(" ");
                    db_tx.execute(
                        "INSERT OR REPLACE INTO fs_pending_deletions (master_appkey, frozen) \
                         VALUES (?1, ?2)",
                        params![ToStringWrapper(key), frozen],
                    )?
                }
                PendingDeletionsMutation::KeyGone { key } => db_tx.execute(
                    "UPDATE fs_pending_deletions SET key_gone = 1 WHERE master_appkey = ?1",
                    params![ToStringWrapper(key)],
                )?,
                PendingDeletionsMutation::Clear { key } => db_tx.execute(
                    "DELETE FROM fs_pending_deletions WHERE master_appkey = ?1",
                    params![ToStringWrapper(key)],
                )?,
            };
        }
        db_tx.commit()?;
        Ok(())
    }
}

impl CoordSuperWallet {
    /// Note that the wallet `master_appkey` is about to be deleted, with the frozen coins that
    /// are its own. Nothing is forgotten yet: the labels and freezes stay until the key is gone
    /// and [`Self::finish_forget_wallet`] runs.
    pub fn begin_forget_wallet(&mut self, master_appkey: MasterAppkey) -> Result<()> {
        // A new note would hide that an earlier deletion of this wallet saw its key go, so that
        // deletion finishes first.
        self.finish_gone_deletion(master_appkey)?;
        // A coin is known as the wallet's by its script, which tracking the key derives.
        self.lazily_initialize_key(master_appkey);
        let frozen = self
            .frozen
            .outpoints()
            .filter(|outpoint| {
                self.get_txout(**outpoint).is_some_and(|txout| {
                    self.spk_path(master_appkey, txout.script_pubkey).is_some()
                })
            })
            .copied()
            .collect();
        let note = PendingDeletionsMutation::Note {
            key: master_appkey,
            frozen,
        };
        let mut db = self.db.lock().unwrap();
        self.pending_deletions
            .persist_update(&mut db, vec![note.clone()])?;
        drop(db);
        self.pending_deletions.MUTATE_NO_PERSIST().apply(note);
        Ok(())
    }

    /// Drop the note of a deletion that didn't happen. The key is still there, so its labels and
    /// freezes stay.
    pub fn cancel_forget_wallet(&mut self, master_appkey: MasterAppkey) -> Result<()> {
        let clear = PendingDeletionsMutation::Clear { key: master_appkey };
        let mut db = self.db.lock().unwrap();
        self.pending_deletions
            .persist_update(&mut db, vec![clear.clone()])?;
        drop(db);
        self.pending_deletions.MUTATE_NO_PERSIST().apply(clear);
        Ok(())
    }

    /// Forget the wallet `master_appkey`, whose key is gone: every label, the frozen coins its
    /// note names, and the note, in one database transaction. Memory changes only after the
    /// transaction commits. A write the database refuses leaves the labels, freezes and note,
    /// and the note records that the key is gone. The deletion then finishes the next time
    /// anything touches the wallet or the app launches, even if the user restores the key first.
    pub fn finish_forget_wallet(&mut self, master_appkey: MasterAppkey) -> Result<()> {
        let forgotten = self.forget_wallet(master_appkey);
        if forgotten.is_err() {
            self.note_key_gone(master_appkey);
        }
        forgotten
    }

    /// Finish the deletion of `master_appkey` when its note says the key is gone, before
    /// anything reads or writes the wallet again.
    pub(super) fn finish_gone_deletion(&mut self, master_appkey: MasterAppkey) -> Result<()> {
        let key_gone = self
            .pending_deletions
            .by_key
            .get(&master_appkey)
            .is_some_and(|pending| pending.key_gone);
        if key_gone {
            self.finish_forget_wallet(master_appkey)?;
        }
        Ok(())
    }

    /// Record on the note that the key of `master_appkey` is gone. Memory comes first, so this
    /// session still finishes the deletion when the database refuses the record as well.
    fn note_key_gone(&mut self, master_appkey: MasterAppkey) {
        let gone = PendingDeletionsMutation::KeyGone { key: master_appkey };
        self.pending_deletions
            .MUTATE_NO_PERSIST()
            .apply(gone.clone());
        let mut db = self.db.lock().unwrap();
        if let Err(err) = self.pending_deletions.persist_update(&mut db, vec![gone]) {
            tracing::error!(
                err = err.to_string(),
                "Recording that a deleted wallet's key is gone failed"
            );
        }
    }

    fn forget_wallet(&mut self, master_appkey: MasterAppkey) -> Result<()> {
        let frozen = self
            .pending_deletions
            .by_key
            .get(&master_appkey)
            .map(|pending| pending.frozen.clone())
            .unwrap_or_default();
        let labels = vec![LabelsMutation::ForgetWallet { key: master_appkey }];
        let unfreezes = frozen
            .into_iter()
            .map(FrozenCoinsMutation::Unfreeze)
            .collect::<Vec<_>>();
        let handed_out = vec![HandedOutChangeMutation::ForgetWallet { key: master_appkey }];
        let clear = vec![PendingDeletionsMutation::Clear { key: master_appkey }];

        let mut db = self.db.lock().unwrap();
        db.execute_batch("SAVEPOINT forget_wallet")?;
        let written = self
            .labels
            .persist_update(&mut db, labels.clone())
            .and_then(|()| self.frozen.persist_update(&mut db, unfreezes.clone()))
            .and_then(|()| {
                self.handed_out_change
                    .persist_update(&mut db, handed_out.clone())
            })
            .and_then(|()| {
                self.pending_deletions
                    .persist_update(&mut db, clear.clone())
            })
            .and_then(|()| Ok(db.execute_batch("RELEASE forget_wallet")?));
        if let Err(err) = written {
            db.execute_batch("ROLLBACK TO forget_wallet; RELEASE forget_wallet")?;
            return Err(err);
        }
        drop(db);

        for mutation in labels {
            self.labels.MUTATE_NO_PERSIST().apply(mutation);
        }
        for mutation in unfreezes {
            self.frozen.MUTATE_NO_PERSIST().apply(mutation);
        }
        self.unmark_handed_out_change(master_appkey);
        for mutation in handed_out {
            self.handed_out_change.MUTATE_NO_PERSIST().apply(mutation);
        }
        for mutation in clear {
            self.pending_deletions.MUTATE_NO_PERSIST().apply(mutation);
        }
        Ok(())
    }

    /// Finish or drop each deletion a launch finds noted, after the app stopped partway through
    /// one. A deletion is finished when its key is gone, by `key_exists`, or when the note says
    /// the key went, since a key there now is a restore of a deleted wallet. Otherwise the key
    /// was never deleted, and the note is dropped, since the wallet remains.
    pub fn finish_pending_deletions(
        &mut self,
        key_exists: impl Fn(MasterAppkey) -> bool,
    ) -> Result<()> {
        let pending = self
            .pending_deletions
            .by_key
            .iter()
            .map(|(key, pending)| (*key, pending.key_gone))
            .collect::<Vec<_>>();
        for (key, key_gone) in pending {
            if key_gone || !key_exists(key) {
                self.finish_forget_wallet(key)?;
            } else {
                self.cancel_forget_wallet(key)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::bitcoin::{labels::LabelRef, send::test::Fixture};
    use frostsnap_core::schnorr_fun::fun::Point;

    fn tx_label(f: &Fixture, key: MasterAppkey, coin: OutPoint) -> Option<String> {
        f.wallet
            .label(key, &LabelRef::Tx(coin.txid))
            .map(str::to_owned)
    }

    const REFUSE_FORGET: &str = "CREATE TRIGGER refuse_forget BEFORE DELETE ON fs_labels \
                                 BEGIN SELECT RAISE(ABORT, 'refused'); END;";
    const REFUSE_KEY_GONE: &str = "CREATE TRIGGER refuse_key_gone BEFORE UPDATE ON \
                                   fs_pending_deletions BEGIN SELECT RAISE(ABORT, 'refused'); END;";

    fn sql(f: &Fixture, batch: &str) {
        f.wallet.db.lock().unwrap().execute_batch(batch).unwrap();
    }

    /// A labelled wallet whose deletion saw the key go and then failed to forget, with the
    /// database refusing what `refusals` names during the finish.
    fn failed_deletion(refusals: &[&str]) -> (Fixture, MasterAppkey, OutPoint) {
        let mut f = Fixture::on_disk();
        let coin = f.fund(0, 100_000, 100);
        let key = f.master_appkey;
        f.wallet.set_coin_frozen(key, coin, true).unwrap();
        f.wallet
            .set_label(key, LabelRef::Tx(coin.txid), "KYC")
            .unwrap();
        f.wallet.begin_forget_wallet(key).unwrap();
        for refusal in refusals {
            sql(&f, refusal);
        }
        assert!(f.wallet.finish_forget_wallet(key).is_err());
        (f, key, coin)
    }

    /// A deleted wallet's labels and freezes go once its key is gone, and stay gone after a
    /// restart, while another wallet's stay.
    #[test]
    fn a_finished_deletion_forgets_only_that_wallets_labels_and_freezes() {
        let mut f = Fixture::on_disk();
        let ours = [f.fund(0, 100_000, 100), f.fund(1, 50_000, 101)];
        let other = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        f.wallet.list_addresses(other);
        let mine = f.master_appkey;
        f.master_appkey = other;
        let theirs = f.fund(0, 20_000, 102);
        f.master_appkey = mine;
        for coin in ours {
            f.wallet.set_coin_frozen(mine, coin, true).unwrap();
            f.wallet
                .set_label(mine, LabelRef::Tx(coin.txid), "Rent")
                .unwrap();
        }
        f.wallet.set_coin_frozen(other, theirs, true).unwrap();
        f.wallet
            .set_label(other, LabelRef::Tx(theirs.txid), "Theirs")
            .unwrap();

        f.wallet.begin_forget_wallet(mine).unwrap();
        f.wallet.finish_forget_wallet(mine).unwrap();
        f.restart();
        f.wallet.list_addresses(mine);
        f.wallet.list_addresses(other);
        assert!(ours.iter().all(|coin| !f.wallet.is_frozen(coin)));
        assert!(ours.iter().all(|coin| tx_label(&f, mine, *coin).is_none()));
        assert!(f.wallet.is_frozen(&theirs), "another wallet's freeze stays");
        assert_eq!(tx_label(&f, other, theirs).as_deref(), Some("Theirs"));
    }

    /// Forgetting is one transaction. A database that refuses the labels' deletion keeps the
    /// freezes too, and the note, so a launch can finish the deletion.
    #[test]
    fn a_refused_forget_keeps_both_labels_and_freezes() {
        let mut f = Fixture::on_disk();
        let coin = f.fund(0, 100_000, 100);
        let key = f.master_appkey;
        f.wallet.set_coin_frozen(key, coin, true).unwrap();
        f.wallet
            .set_label(key, LabelRef::Tx(coin.txid), "KYC")
            .unwrap();
        f.wallet.begin_forget_wallet(key).unwrap();
        f.wallet
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_label_delete BEFORE DELETE ON fs_labels \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();

        assert!(f.wallet.finish_forget_wallet(key).is_err());
        assert!(f.wallet.is_frozen(&coin), "the freeze stays with its label");
        assert_eq!(tx_label(&f, key, coin).as_deref(), Some("KYC"));
        f.restart();
        f.wallet.list_addresses(key);
        assert!(f.wallet.is_frozen(&coin));
        assert_eq!(f.wallet.pending_deletions.by_key.len(), 1, "the note stays");
    }

    /// A launch finishes a deletion whose key is gone, and drops the note of one whose key is
    /// still there, keeping that wallet's labels and freezes.
    #[test]
    fn a_launch_finishes_or_drops_each_pending_deletion() {
        let mut f = Fixture::on_disk();
        let coin = f.fund(0, 100_000, 100);
        let gone = f.master_appkey;
        let kept = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        f.wallet.list_addresses(kept);
        f.wallet.set_coin_frozen(gone, coin, true).unwrap();
        for key in [gone, kept] {
            f.wallet
                .set_label(key, LabelRef::Tx(coin.txid), "Rent")
                .unwrap();
            f.wallet.begin_forget_wallet(key).unwrap();
        }

        f.restart();
        f.wallet
            .finish_pending_deletions(|key| key == kept)
            .unwrap();
        f.wallet.list_addresses(gone);
        assert!(!f.wallet.is_frozen(&coin));
        assert_eq!(tx_label(&f, gone, coin), None);
        assert_eq!(tx_label(&f, kept, coin).as_deref(), Some("Rent"));
        assert!(f.wallet.pending_deletions.by_key.is_empty());
    }

    /// The note names the frozen coins while the key is still tracked. A deletion finished after
    /// the wallet stops tracking the key, as after a restart, still unfreezes them.
    #[test]
    fn the_note_keeps_the_frozen_coins_for_after_the_key_is_gone() {
        let mut f = Fixture::on_disk();
        let coin = f.fund(0, 100_000, 100);
        let key = f.master_appkey;
        f.wallet.set_coin_frozen(key, coin, true).unwrap();
        f.wallet.begin_forget_wallet(key).unwrap();

        f.restart();
        f.wallet.finish_pending_deletions(|_| false).unwrap();
        assert!(!f.wallet.is_frozen(&coin));
    }

    /// A finish the database refuses, even its record that the key is gone, still finishes in
    /// this session before the wallet shows again, as after the user restores the key.
    #[test]
    fn a_wallet_shown_again_forgets_the_deleted_wallets_labels_first() {
        let (mut f, key, coin) = failed_deletion(&[REFUSE_FORGET, REFUSE_KEY_GONE]);
        sql(
            &f,
            "DROP TRIGGER refuse_forget; DROP TRIGGER refuse_key_gone;",
        );

        f.wallet.list_transactions(key);
        assert_eq!(tx_label(&f, key, coin), None);
        assert!(!f.wallet.is_frozen(&coin));
        f.restart();
        f.wallet.finish_pending_deletions(|_| true).unwrap();
        assert_eq!(tx_label(&f, key, coin), None);
    }

    /// A wallet the user restores after a refused finish keeps the labels it gains, since the
    /// deletion finishes when the wallet shows, not at a later launch that would take them too.
    #[test]
    fn a_restored_wallet_keeps_the_labels_it_gains() {
        let (mut f, key, coin) = failed_deletion(&[REFUSE_FORGET]);
        sql(&f, "DROP TRIGGER refuse_forget");

        f.wallet.list_transactions(key);
        f.wallet
            .set_label(key, LabelRef::Tx(coin.txid), "Rent")
            .unwrap();
        f.restart();
        f.wallet.finish_pending_deletions(|_| true).unwrap();
        assert_eq!(tx_label(&f, key, coin).as_deref(), Some("Rent"));
    }

    /// Deleting a restored wallet again finishes its earlier deletion first, and refuses while
    /// that can't finish. A new note would hide that the old key went.
    #[test]
    fn a_new_deletion_waits_for_an_earlier_one() {
        let (mut f, key, coin) = failed_deletion(&[REFUSE_FORGET]);
        assert!(f.wallet.begin_forget_wallet(key).is_err());
        sql(&f, "DROP TRIGGER refuse_forget");

        f.restart();
        f.wallet.finish_pending_deletions(|_| true).unwrap();
        assert_eq!(tx_label(&f, key, coin), None);
    }

    /// A deletion forgets the change addresses the user handed out in memory as on disk, so a
    /// restored wallet picks its change the same before and after a restart.
    #[test]
    fn a_deletion_lifts_the_marks_on_handed_out_change() {
        use frostsnap_core::tweak::{BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex};
        let mut f = Fixture::on_disk();
        let key = f.master_appkey;
        let change = BitcoinBip32Path::internal(NormalIndex::new(0).unwrap());
        f.wallet.hand_out_address(key, change).unwrap();
        let is_used = |f: &Fixture| {
            f.wallet
                .tx_graph
                .index
                .is_used((key, BitcoinAccountKeychain::internal()), 0)
        };
        assert!(is_used(&f));

        f.wallet.begin_forget_wallet(key).unwrap();
        f.wallet.finish_forget_wallet(key).unwrap();
        assert!(!is_used(&f), "the mark goes with the stored one");
        f.restart();
        f.wallet.list_addresses(key);
        assert!(!is_used(&f));
    }

    /// Once the key is gone, the deletion stands, even when the user restores the same key
    /// before the next launch. The launch then finishes the deletion instead of taking the
    /// restored key as proof the deletion never happened, as the delete dialog promised.
    #[test]
    fn a_restored_key_doesnt_keep_a_deleted_wallets_labels() {
        let mut f = Fixture::on_disk();
        let coin = f.fund(0, 100_000, 100);
        let key = f.master_appkey;
        f.wallet
            .set_label(key, LabelRef::Tx(coin.txid), "KYC")
            .unwrap();
        f.wallet.begin_forget_wallet(key).unwrap();
        let db = f.wallet.db.clone();
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_label_delete BEFORE DELETE ON fs_labels \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        assert!(f.wallet.finish_forget_wallet(key).is_err());
        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER refuse_label_delete")
            .unwrap();

        f.restart();
        f.wallet.finish_pending_deletions(|_| true).unwrap();
        assert_eq!(tx_label(&f, key, coin), None);
    }
}
