//! The change addresses the user handed out, by hand from Check address or as an import shows.
//!
//! A send pays its change to the lowest revealed change address nothing has paid yet, so a
//! change address handed out and not yet paid would be taken as a send's change. Marking it used
//! in the index stops that, but the index keeps such marks in memory only. This store keeps them
//! on disk, and a launch marks each one used again when the wallet first reads the key.

use crate::persist::{Persist, ToStringWrapper};
use anyhow::Result;
use bdk_chain::rusqlite_impl::migrate_schema;
use frostsnap_core::MasterAppkey;
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};

/// Each wallet's handed-out change addresses, by index.
#[derive(Debug, Default)]
pub struct HandedOutChange {
    by_key: BTreeMap<MasterAppkey, BTreeSet<u32>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandedOutChangeMutation {
    Add {
        key: MasterAppkey,
        index: u32,
    },
    /// Every handed-out change address of the wallet `key`, for a wallet the app deletes.
    ForgetWallet {
        key: MasterAppkey,
    },
}

impl HandedOutChange {
    /// The handed-out change indices of the wallet `key`.
    pub fn of_wallet(&self, key: MasterAppkey) -> impl Iterator<Item = u32> + '_ {
        self.by_key.get(&key).into_iter().flatten().copied()
    }

    pub(super) fn apply(&mut self, mutation: HandedOutChangeMutation) {
        match mutation {
            HandedOutChangeMutation::Add { key, index } => {
                self.by_key.entry(key).or_default().insert(index);
            }
            HandedOutChangeMutation::ForgetWallet { key } => {
                self.by_key.remove(&key);
            }
        }
    }
}

impl Persist<rusqlite::Connection> for HandedOutChange {
    type Update = Vec<HandedOutChangeMutation>;
    type LoadParams = ();

    fn migrate(conn: &mut rusqlite::Connection) -> Result<()> {
        const SCHEMA_NAME: &str = "frostsnap_handed_out_change";
        const MIGRATIONS: &[&str] = &[
            // Version 0
            "CREATE TABLE IF NOT EXISTS fs_handed_out_change ( \
                master_appkey TEXT NOT NULL, \
                idx INTEGER NOT NULL, \
                PRIMARY KEY (master_appkey, idx) \
            )",
        ];
        let db_tx = conn.transaction()?;
        migrate_schema(&db_tx, SCHEMA_NAME, MIGRATIONS)?;
        db_tx.commit()?;
        Ok(())
    }

    fn load(conn: &mut rusqlite::Connection, _: Self::LoadParams) -> Result<Self> {
        let mut stmt = conn.prepare("SELECT master_appkey, idx FROM fs_handed_out_change")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, ToStringWrapper<MasterAppkey>>(0)?.0,
                row.get::<_, u32>(1)?,
            ))
        })?;
        let mut handed_out = HandedOutChange::default();
        for row in rows {
            let (key, index) = row?;
            handed_out.apply(HandedOutChangeMutation::Add { key, index });
        }
        Ok(handed_out)
    }

    /// All of `update` or none of it, in a savepoint, so a wallet's deletion can forget its
    /// handed-out change addresses inside the transaction that forgets its labels.
    fn persist_update(&self, conn: &mut rusqlite::Connection, update: Self::Update) -> Result<()> {
        let db_tx = conn.savepoint()?;
        for mutation in update {
            match mutation {
                HandedOutChangeMutation::Add { key, index } => db_tx.execute(
                    "INSERT OR IGNORE INTO fs_handed_out_change (master_appkey, idx) \
                     VALUES (?1, ?2)",
                    params![ToStringWrapper(key), index],
                )?,
                HandedOutChangeMutation::ForgetWallet { key } => db_tx.execute(
                    "DELETE FROM fs_handed_out_change WHERE master_appkey = ?1",
                    params![ToStringWrapper(key)],
                )?,
            };
        }
        db_tx.commit()?;
        Ok(())
    }
}
