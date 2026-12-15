//! BIP-329 export and import of a wallet's labels and frozen coins: the JSON Lines file Sparrow
//! reads and writes, so a wallet's history and its freezes move between the two apps.
//!
//! Export writes one record per line for every label the user sees: each address's own label,
//! and each transaction's and coin's label, inherited or its own, since Sparrow doesn't pass
//! labels down on import. Every frozen unspent coin gets an `output` record with
//! `"spendable": false`, labelled or not. No record carries an `origin`. Sparrow skips a record
//! whose origin isn't its wallet's, and a Sparrow wallet built from a backup's recovery
//! descriptor has its own origin for the same scripts, one this app can't compute. With no
//! origin, a Sparrow wallet built from either descriptor takes every record.
//!
//! Import is forgiving of the file and strict about the wallet. A line that is not a record, a
//! record of a type this app does not keep and a record of something this wallet does not have
//! are each skipped and counted, and the rest land. A file that names only other wallets is
//! refused before anything changes: a file is one wallet's history, and applying the half of it
//! that happens to match would label this wallet with another wallet's notes. An `origin` names
//! this wallet when it is this wallet's own, or when one of this wallet's addresses appears under
//! it, which is how a recovery wallet's file is known. A file without origins names its wallet by
//! its addresses.
//!
//! A label equal to the one its record inherits once the file lands is not stored, so the record
//! keeps inheriting, and an export imported again changes no label.

use super::{
    coins::FrozenCoinsMutation,
    labels::{one_line, stored_label, LabelRef, LabelsMutation, MAX_LABEL_CHARS},
    wallet::CoordSuperWallet,
};
use crate::persist::Persist;
use bdk_chain::{
    bitcoin::{
        self,
        bip32::DerivationPath,
        hashes::{hash160, ripemd160, sha256},
        OutPoint, Txid,
    },
    miniscript::{hash256, Descriptor, DescriptorPublicKey, TranslatePk, Translator},
};
use frostsnap_core::{
    tweak::{BitcoinAccount, BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    convert::Infallible,
    fmt,
    str::FromStr,
    sync::Arc,
};
use tracing::{event, Level};

/// One line of a BIP-329 file. The fields BIP-329 adds for other purposes, such as `height` or
/// `value`, are ignored on import and not written on export.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spendable: Option<bool>,
    /// Where an `addr` record's address sits, such as `/0/5`, as Sparrow and this app write it.
    /// It finds an address past the wallet's lookahead, and is trusted only when it derives the
    /// address. Kept as whatever JSON the file has, so an odd value never costs the record its
    /// label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keypath: Option<serde_json::Value>,
    /// The heights of the payments Sparrow saw to an `addr` record's address. Any at all means
    /// the address was handed out.
    #[serde(default, skip_serializing)]
    heights: Option<serde_json::Value>,
}

/// What an import did, for the sentence the app shows afterwards. The counts are of net changes
/// and of records that asked for something. A record with no `label` and no `spendable` asks for
/// nothing, so it is not counted anywhere, which keeps a normal Sparrow export, with a record for
/// every transaction and address, from reading as a file that half failed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportSummary {
    /// Labels the file set, replaced or cleared. A label already as the file has it is not
    /// counted, and two records for one label count once.
    pub labels_set: usize,
    /// Coins the file froze or unfroze. A coin already as the file asks is not counted.
    pub freezes_changed: usize,
    /// Lines that are not a BIP-329 record: not JSON, no `type` or `ref`, a `ref` that does not
    /// parse, or a `spendable` that is not `true` or `false`.
    pub skipped_malformed: usize,
    /// Labelled records of a type BIP-329 defines but Frostsnap doesn't store: `input`, `pubkey`,
    /// `xpub` and `spscan`.
    pub skipped_not_stored: usize,
    /// Labelled records of a type BIP-329 doesn't define.
    pub skipped_unknown_type: usize,
    /// Records of a transaction, address or coin this wallet does not have.
    pub skipped_not_in_wallet: usize,
    /// Records whose `origin` names another wallet, in a file that also holds this wallet's.
    pub skipped_other_wallet: usize,
    /// Labels longer than [`MAX_LABEL_CHARS`], cut to that length as BIP-329 allows. Counted
    /// whether or not the cut label is the wallet's already, so importing the file again still
    /// says what was cut.
    pub labels_truncated: usize,
    /// Addresses the file showed were handed out or paid that the wallet hadn't marked used yet:
    /// revealed, so Receive moves past them, and for change, kept out of every send's change.
    pub addresses_revealed: usize,
    /// `tx` records skipped because nothing shows which wallet they come from: a file without
    /// origins and without an address or coin of this wallet, naming a transaction another
    /// wallet of the app holds too.
    pub skipped_ambiguous: usize,
    /// Empty labels skipped because they would have cleared a send's label, which a send keeps.
    pub kept_send_labels: usize,
}

/// Why an import changed nothing. An import is written in one database transaction, so a
/// refused write takes every change from the file back out with the change that failed.
#[derive(Debug)]
pub enum ImportError {
    /// The file names other wallets and never this one. It carries no origin from the file, so
    /// no log of the error can hold another wallet's key origin.
    OtherWallet,
    /// The database refused the file's labels.
    Labels(anyhow::Error),
    /// The database refused the file's freezes or unfreezes.
    Freezes(anyhow::Error),
    /// The database took every change but refused to commit them.
    Commit(anyhow::Error),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let failed = match self {
            ImportError::OtherWallet => {
                return write!(
                    f,
                    "This file belongs to another wallet, so nothing was imported."
                )
            }
            ImportError::Labels(_) => "the labels",
            ImportError::Freezes(_) => "the frozen coins",
            ImportError::Commit(_) => "the import",
        };
        write!(f, "Saving {failed} failed, so the file changed nothing.")
    }
}

impl std::error::Error for ImportError {}

/// The abbreviated descriptor BIP-329's `origin` holds: `descriptor` with each key reduced to its
/// key origin, and no child path or checksum, such as `tr([73c5da0a/86'/1'/0'])`.
pub fn origin_for(descriptor: &Descriptor<DescriptorPublicKey>) -> String {
    let origins = descriptor
        .translate_pk(&mut KeyOrigins)
        .unwrap_or_else(|_| unreachable!("naming each key by its origin keeps a descriptor valid"));
    // The alternate form leaves the checksum off.
    format!("{origins:#}")
}

/// Renames each key of a descriptor to its key origin, `[fingerprint/path]`.
struct KeyOrigins;

impl Translator<DescriptorPublicKey, String, Infallible> for KeyOrigins {
    fn pk(&mut self, key: &DescriptorPublicKey) -> Result<String, Infallible> {
        let origin = match key {
            DescriptorPublicKey::Single(single) => single.origin.clone(),
            DescriptorPublicKey::XPub(xpub) => xpub.origin.clone(),
            DescriptorPublicKey::MultiXPub(multi) => multi.origin.clone(),
        };
        let (fingerprint, path) =
            origin.unwrap_or_else(|| (key.master_fingerprint(), DerivationPath::master()));
        let path = path
            .into_iter()
            .map(|child| format!("/{child}"))
            .collect::<String>();
        Ok(format!("[{fingerprint}{path}]"))
    }

    fn sha256(&mut self, hash: &sha256::Hash) -> Result<String, Infallible> {
        Ok(hash.to_string())
    }

    fn hash256(&mut self, hash: &hash256::Hash) -> Result<String, Infallible> {
        Ok(hash.to_string())
    }

    fn ripemd160(&mut self, hash: &ripemd160::Hash) -> Result<String, Infallible> {
        Ok(hash.to_string())
    }

    fn hash160(&mut self, hash: &hash160::Hash) -> Result<String, Infallible> {
        Ok(hash.to_string())
    }
}

/// An `origin` as Sparrow compares one: the script type, and the set of key origins as
/// (fingerprint, path) pairs. The keys written after an origin, the order of the keys, the case of
/// a fingerprint and how a hardened step is written don't change which wallet an origin names.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Origin {
    script: Vec<String>,
    keys: BTreeSet<(String, Vec<String>)>,
}

impl Origin {
    fn parse(origin: &str) -> Self {
        let origin = origin.trim().to_ascii_lowercase();
        let mut parts = origin.split('[');
        let script = parts
            .next()
            .unwrap_or_default()
            .split('(')
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphabetic()))
            // A threshold of keys is a multisig whichever way its keys are sorted.
            .filter(|name| !matches!(*name, "multi" | "sortedmulti"))
            .map(str::to_owned)
            .collect();
        let keys = parts
            .filter_map(|key| {
                let mut steps = key.split(']').next()?.split('/');
                let fingerprint = steps.next()?.to_owned();
                let path = steps
                    .filter(|step| !step.is_empty())
                    .map(|step| step.replace(['h', '\''], "'"))
                    .collect();
                Some((fingerprint, path))
            })
            .collect();
        Self { script, keys }
    }
}

/// Whether two origins name the same wallet. See [`Origin`].
#[cfg(test)]
fn origins_match(a: &str, b: &str) -> bool {
    Origin::parse(a) == Origin::parse(b)
}

fn wallet_origin(wallet: &CoordSuperWallet, key: MasterAppkey) -> String {
    origin_for(&super::multi_x_descriptor_for_account(
        key,
        BitcoinAccount::default(),
        wallet.network.into(),
    ))
}

/// Each non-blank line of `text` as a record, or `None` for a line that is not one. A leading
/// byte-order mark and Windows line endings are read as if absent.
fn records(text: &str) -> impl Iterator<Item = Option<Record>> + '_ {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).ok())
}

/// The wallet `key`'s labels and frozen coins as a BIP-329 file, as [the module](self)
/// describes. Each address carries its `keypath`, as Sparrow writes one, so an import finds it
/// however far past the lookahead it sits.
///
/// Only records the wallet has now are written: its transactions, including the `unbroadcast`
/// sends no sync has seen, its addresses and its coins. A label left behind by a send that never
/// went out stays out of the file.
///
/// Takes the wallet mutably because reading a key's coins starts tracking the key, as every read
/// of a key does.
pub fn export_labels(
    wallet: &mut CoordSuperWallet,
    key: MasterAppkey,
    unbroadcast: &[bitcoin::Transaction],
) -> String {
    let unbroadcast_by_txid = by_txid(unbroadcast);
    let mut frozen = wallet
        .unspent(key)
        .into_iter()
        .map(|(_, utxo)| utxo.outpoint)
        .filter(|outpoint| wallet.is_frozen(outpoint))
        .collect::<BTreeSet<_>>();
    let txs = wallet
        .list_transactions(key)
        .into_iter()
        .map(|tx| (tx.txid, tx.inner))
        .chain(
            unbroadcast_by_txid
                .iter()
                .map(|(txid, tx)| (*txid, Arc::new((*tx).clone()))),
        )
        .collect::<Vec<_>>();
    let mut labels = wallet
        .labels
        .of_wallet(key)
        .filter(|(r, _)| is_ours(wallet, key, &unbroadcast_by_txid, r))
        .map(|(r, label)| (r.clone(), label.to_owned()))
        .collect::<BTreeMap<_, _>>();
    for (txid, tx) in &txs {
        labels.extend(
            wallet
                .tx_label(key, *txid)
                .map(|label| (LabelRef::Tx(*txid), label)),
        );
        for (vout, txout) in tx.output.iter().enumerate() {
            if wallet.spk_path(key, txout.script_pubkey.clone()).is_none() {
                continue;
            }
            let outpoint = OutPoint::new(*txid, vout as u32);
            labels.extend(
                wallet
                    .output_label(key, outpoint)
                    .map(|label| (LabelRef::Output(outpoint), label)),
            );
        }
    }

    let keypath = |r: &LabelRef| {
        let LabelRef::Addr(address) = r else {
            return None;
        };
        let address = parse_address(wallet.network, address)?;
        let path = wallet.spk_path(key, address.script_pubkey())?;
        let keychain = path.account_keychain.keychain as u32;
        Some(format!("/{keychain}/{}", path.index.to_u32()).into())
    };
    let record = |r: &LabelRef, label: Option<String>, spendable: Option<bool>| Record {
        kind: r.kind().to_owned(),
        reference: r.reference(),
        label,
        origin: None,
        spendable,
        keypath: keypath(r),
        heights: None,
    };
    let mut records = labels
        .iter()
        .map(|(r, label)| {
            let frozen = matches!(r, LabelRef::Output(outpoint) if frozen.remove(outpoint));
            record(r, Some(label.clone()), frozen.then_some(false))
        })
        .collect::<Vec<_>>();
    records.extend(
        frozen
            .into_iter()
            .map(|outpoint| record(&LabelRef::Output(outpoint), None, Some(false))),
    );
    // Every address the wallet revealed, labelled or not, so a restore marks each one used and
    // never offers one again, hand-outs from before labels were required included.
    records.extend(
        revealed_addresses(wallet, key)
            .filter(|r| !labels.contains_key(r))
            .map(|r| record(&r, None, None)),
    );
    records
        .iter()
        .map(|record| {
            let line = serde_json::to_string(record).expect("a record of strings serializes");
            format!("{line}\n")
        })
        .collect()
}

/// Every address of the wallet `key` revealed so far, receive then change, in index order.
fn revealed_addresses(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
) -> impl Iterator<Item = LabelRef> + '_ {
    [
        BitcoinAccountKeychain::external(),
        BitcoinAccountKeychain::internal(),
    ]
    .into_iter()
    .flat_map(move |keychain| {
        wallet
            .tx_graph
            .index
            .revealed_keychain_spks((key, keychain))
    })
    .filter_map(|(_, spk)| bitcoin::Address::from_script(&spk, wallet.network).ok())
    .map(|address| LabelRef::Addr(address.to_string()))
}

fn by_txid(txs: &[bitcoin::Transaction]) -> HashMap<Txid, &bitcoin::Transaction> {
    txs.iter().map(|tx| (tx.compute_txid(), tx)).collect()
}

/// Apply a BIP-329 file to the wallet `key`, as [the module](self) describes.
///
/// A record's `label`, when present, sets the label or clears it when empty, and when absent
/// leaves the label alone, as BIP-329 requires. The same holds for `spendable` on an `output`
/// record: `false` freezes the coin and `true` unfreezes it. When two records name one label or
/// one coin, the later record wins.
///
/// A file that names only other wallets is refused whole. In a file that also names this wallet,
/// the records of other wallets are skipped and counted, as Sparrow skips them.
///
/// Every address the file shows was handed out is revealed: one with a label, or with payments
/// in its `heights`. So after a restore, Receive moves past the addresses the user already
/// handed out instead of offering one again, and a send never takes used change.
///
/// `unbroadcast` are the sends of `key` committed but not yet broadcast. No sync has seen them,
/// so the wallet's own view of the chain does not hold them, and their transactions and change
/// would otherwise count as records this wallet does not have.
pub fn import_labels(
    wallet: &mut CoordSuperWallet,
    key: MasterAppkey,
    text: &str,
    unbroadcast: &[bitcoin::Transaction],
) -> Result<ImportSummary, ImportError> {
    let records = records(text).collect::<Vec<_>>();
    // Whether a record is this wallet's is read from the key's scripts, which tracking derives.
    wallet.lazily_initialize_key(key);
    let unbroadcast = by_txid(unbroadcast);
    let addresses = Addresses::find(wallet, key, records.iter().flatten());
    let origins = OurOrigins::new(wallet, key, records.iter().flatten(), &addresses);
    if !origins.is_our_file(wallet, &unbroadcast, records.iter().flatten(), &addresses) {
        return Err(ImportError::OtherWallet);
    }
    let names_another = |record: &Record| {
        record
            .origin
            .as_deref()
            .is_some_and(|origin| !origins.names(origin))
    };
    // A file names its wallet by origin, or else by one of this wallet's addresses or coins.
    let file_names_us = records
        .iter()
        .flatten()
        .any(|record| record.origin.is_some())
        || evidence(wallet, &unbroadcast, records.iter().flatten(), &addresses).contains(&true);

    let mut summary = ImportSummary::default();
    // The addresses go first, so the file's coins and what they inherit are read with every
    // address the file shows as the wallet's.
    let shown = handed_out(
        &addresses,
        records
            .iter()
            .flatten()
            .filter(|record| !names_another(record)),
    );
    summary.addresses_revealed = reveal_handed_out(wallet, key, shown)?;

    let mut labels = BTreeMap::new();
    let mut freezes = BTreeMap::new();
    for record in records {
        let Some(record) = record else {
            summary.skipped_malformed += 1;
            continue;
        };
        if !record.asks_for_something() {
            continue;
        }
        if names_another(&record) {
            summary.skipped_other_wallet += 1;
            continue;
        }
        let r = match resolve(wallet, key, &unbroadcast, &addresses, &record) {
            Resolved::Ref(r) => r,
            Resolved::Malformed => {
                summary.skipped_malformed += 1;
                continue;
            }
            Resolved::NotStored => {
                summary.skipped_not_stored += 1;
                continue;
            }
            Resolved::UnknownType => {
                summary.skipped_unknown_type += 1;
                continue;
            }
            Resolved::NotInWallet => {
                summary.skipped_not_in_wallet += 1;
                continue;
            }
        };
        if let LabelRef::Tx(txid) = r {
            if ambiguous(wallet, key, txid, file_names_us) {
                summary.skipped_ambiguous += 1;
                continue;
            }
        }
        if let (LabelRef::Output(outpoint), Some(spendable)) = (&r, record.spendable) {
            freezes.insert(*outpoint, !spendable);
        }
        if let Some(label) = &record.label {
            labels.insert(r, imported_label(label));
        }
    }

    summary.labels_truncated = labels.values().filter(|(_, truncated)| *truncated).count();
    let targets = label_targets(
        wallet,
        key,
        labels.into_iter().map(|(r, (label, _))| (r, label)),
    );
    let mut changes = vec![];
    for (r, target) in targets {
        if clears_a_send(wallet, key, &unbroadcast, &r, &target) {
            summary.kept_send_labels += 1;
            continue;
        }
        if wallet.label(key, &r) == target.as_deref() {
            continue;
        }
        summary.labels_set += 1;
        changes.push(match target {
            Some(label) => LabelsMutation::Set { key, r, label },
            None => LabelsMutation::Clear { key, r },
        });
    }
    let freezes = freeze_changes(wallet, key, freezes);
    summary.freezes_changed = freezes.len();
    apply_import(wallet, changes, freezes)?;
    Ok(summary)
}

impl Record {
    /// Whether the record asks the wallet for anything: a label, or a freeze on a coin.
    fn asks_for_something(&self) -> bool {
        self.label.is_some() || (self.kind == "output" && self.spendable.is_some())
    }

    /// Whether an `addr` record shows its address was handed out: it gives the address a label,
    /// names payments to it in `heights`, or comes from this app's own export, which writes every
    /// address the wallet revealed with a `keypath` and no `heights`. Sparrow writes `heights` on
    /// every address, so an unused address of its export reveals nothing.
    fn shows_handed_out(&self) -> bool {
        let labelled = self
            .label
            .as_deref()
            .is_some_and(|label| imported_label(label).0.is_some());
        let heights = self.heights.as_ref().and_then(serde_json::Value::as_array);
        let paid = heights.is_some_and(|heights| !heights.is_empty());
        let revealed_here = self.keypath.is_some() && self.heights.is_none();
        self.kind == "addr" && (labelled || paid || revealed_here)
    }

    /// The path the record's `keypath` names, such as `/0/5` for receive address 5, if it names
    /// one.
    fn keypath(&self) -> Option<BitcoinBip32Path> {
        let keypath = self.keypath.as_ref()?.as_str()?;
        let mut steps = keypath.strip_prefix('/')?.split('/');
        let account_keychain = match steps.next()? {
            "0" => BitcoinAccountKeychain::external(),
            "1" => BitcoinAccountKeychain::internal(),
            _ => return None,
        };
        let index = NormalIndex::new(steps.next()?.parse().ok()?)?;
        steps.next().is_none().then_some(BitcoinBip32Path {
            account_keychain,
            index,
        })
    }
}

/// The wallet's addresses a file names, each with where it sits, keyed by the address in its
/// usual form.
struct Addresses {
    key: MasterAppkey,
    network: bitcoin::Network,
    found: HashMap<String, BitcoinBip32Path>,
}

/// How far past the last address the wallet revealed an import searches for the wallet's
/// addresses blind, in lookaheads. A `keypath` that derives its address needs no search, at any
/// depth.
const SEARCH_LOOKAHEADS: u32 = 10;

/// How far past the last address the wallet revealed an import reveals, in lookaheads.
/// Revealing an address derives every address before it, so an address at the far end of the
/// keychain would keep the wallet deriving for hours. An address further out keeps its label
/// and stays unrevealed, which costs nothing, since Receive never gets that far.
const REVEAL_LOOKAHEADS: u32 = 100;

impl Addresses {
    /// Find the wallet's addresses among the `addr` records. An address is found by its
    /// `keypath` when that derives it, else within the wallet's lookahead, else further out:
    /// each address found widens the search by another lookahead, so a run of addresses handed
    /// out past the lookahead is found to its end. The search stops [`SEARCH_LOOKAHEADS`] past the
    /// last revealed address.
    fn find<'a>(
        wallet: &CoordSuperWallet,
        key: MasterAppkey,
        records: impl Iterator<Item = &'a Record>,
    ) -> Self {
        let mut found = HashMap::new();
        let mut unknown = HashMap::new();
        for record in records.filter(|record| record.kind == "addr") {
            let Some(address) = parse_address(wallet.network, &record.reference) else {
                continue;
            };
            let spk = address.script_pubkey();
            let path = record
                .keypath()
                .filter(|path| super::peek_spk(key, *path) == spk)
                .or_else(|| wallet.spk_path(key, spk.clone()));
            match path {
                Some(path) => {
                    found.insert(address.to_string(), path);
                }
                None => {
                    unknown.insert(spk, address.to_string());
                }
            }
        }
        for account_keychain in [
            BitcoinAccountKeychain::external(),
            BitcoinAccountKeychain::internal(),
        ] {
            let last = wallet
                .tx_graph
                .index
                .last_revealed_index((key, account_keychain));
            let mut limit = found
                .values()
                .filter(|path| path.account_keychain == account_keychain)
                .map(|path| path.index.to_u32())
                .chain(last)
                .max()
                .unwrap_or(0)
                .saturating_add(wallet.lookahead());
            let end = search_end(wallet, key, account_keychain);
            let mut index = last.map_or(0, |last| last + 1);
            while index <= limit.min(end) && !unknown.is_empty() {
                let Some(normal) = NormalIndex::new(index) else {
                    break;
                };
                let path = BitcoinBip32Path {
                    account_keychain,
                    index: normal,
                };
                if let Some(address) = unknown.remove(&super::peek_spk(key, path)) {
                    found.insert(address, path);
                    limit = limit.max(index.saturating_add(wallet.lookahead()));
                }
                index += 1;
            }
        }
        Self {
            key,
            network: wallet.network,
            found,
        }
    }

    /// Whether `spk` is one of the wallet's scripts: in its index, or one of the addresses the
    /// file names.
    fn owns(&self, wallet: &CoordSuperWallet, spk: &bitcoin::ScriptBuf) -> bool {
        wallet.spk_path(self.key, spk.clone()).is_some()
            || bitcoin::Address::from_script(spk, self.network)
                .is_ok_and(|address| self.found.contains_key(&address.to_string()))
    }

    /// Whether one of the wallet's addresses the file names sits at `path`.
    fn has_path(&self, path: &BitcoinBip32Path) -> bool {
        self.found.values().any(|found| found == path)
    }

    /// Where `address` sits, if it is one of the wallet's addresses the file names.
    fn get(&self, address: &str) -> Option<BitcoinBip32Path> {
        let address = parse_address(self.network, address)?;
        self.found.get(&address.to_string()).copied()
    }
}

/// The last index of `keychain` an import looks at: [`SEARCH_LOOKAHEADS`] lookaheads past the
/// last address revealed.
fn search_end(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    keychain: BitcoinAccountKeychain,
) -> u32 {
    let last = wallet
        .tx_graph
        .index
        .last_revealed_index((key, keychain))
        .unwrap_or(0);
    last.saturating_add(SEARCH_LOOKAHEADS * wallet.lookahead())
}

/// The last index of `keychain` an import reveals: [`REVEAL_LOOKAHEADS`] lookaheads past the last
/// address revealed.
fn reveal_end(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    keychain: BitcoinAccountKeychain,
) -> u32 {
    let last = wallet
        .tx_graph
        .index
        .last_revealed_index((key, keychain))
        .unwrap_or(0);
    last.saturating_add(REVEAL_LOOKAHEADS * wallet.lookahead())
}

/// Whether `outpoint` is a coin the wallet received at a receive address, not change.
fn received(wallet: &CoordSuperWallet, key: MasterAppkey, outpoint: OutPoint) -> bool {
    wallet
        .get_txout(outpoint)
        .and_then(|txout| wallet.spk_path(key, txout.script_pubkey))
        .is_some_and(|path| path.account_keychain == BitcoinAccountKeychain::external())
}

/// `address` on `network`, if it is one.
fn parse_address(network: bitcoin::Network, address: &str) -> Option<bitcoin::Address> {
    bitcoin::Address::from_str(address)
        .ok()?
        .require_network(network)
        .ok()
}

/// The origins in a file that name this wallet: its own, and any other under which one of its
/// addresses appears, such as the origin Sparrow writes for a wallet built from a backup's
/// recovery descriptor.
struct OurOrigins {
    own: Origin,
    vouched: BTreeSet<Origin>,
}

impl OurOrigins {
    fn new<'a>(
        wallet: &CoordSuperWallet,
        key: MasterAppkey,
        records: impl Iterator<Item = &'a Record>,
        addresses: &Addresses,
    ) -> Self {
        let vouched = records
            .filter(|record| record.kind == "addr" && addresses.get(&record.reference).is_some())
            .filter_map(|record| record.origin.as_deref())
            .map(Origin::parse)
            .collect();
        Self {
            own: Origin::parse(&wallet_origin(wallet, key)),
            vouched,
        }
    }

    fn names(&self, origin: &str) -> bool {
        let origin = Origin::parse(origin);
        origin == self.own || self.vouched.contains(&origin)
    }

    /// Whether the file is this wallet's. One of its origins names this wallet, or, in a file
    /// with no origins, its addresses and coins do: one is this wallet's, or none of them shows
    /// whose the file is. A coin the wallet doesn't know shows nothing, since the wallet may not
    /// have synced the coin yet. A known coin that isn't this wallet's, such as the other side of
    /// a transaction two wallets share, shows the file is another wallet's.
    fn is_our_file<'a>(
        &self,
        wallet: &CoordSuperWallet,
        unbroadcast: &HashMap<Txid, &bitcoin::Transaction>,
        records: impl Iterator<Item = &'a Record> + Clone,
        addresses: &Addresses,
    ) -> bool {
        let mut origins = records
            .clone()
            .filter_map(|record| record.origin.as_deref())
            .peekable();
        if origins.peek().is_some() {
            return origins.any(|origin| self.names(origin));
        }
        let evidence = evidence(wallet, unbroadcast, records, addresses);
        evidence.is_empty() || evidence.contains(&true)
    }
}

/// What the file's addresses and coins show about whose file it is: for each `addr` record, and
/// each `output` record of a coin the wallet knows, whether it is this wallet's. A coin the
/// wallet doesn't know shows nothing, since the wallet may not have synced the coin yet.
fn evidence<'a>(
    wallet: &CoordSuperWallet,
    unbroadcast: &HashMap<Txid, &bitcoin::Transaction>,
    records: impl Iterator<Item = &'a Record>,
    addresses: &Addresses,
) -> Vec<bool> {
    records
        .filter_map(|record| match record.kind.as_str() {
            "addr" => Some(addresses.get(&record.reference).is_some()),
            "output" => {
                let outpoint = OutPoint::from_str(&record.reference).ok()?;
                let txout = wallet.get_txout(outpoint).or_else(|| {
                    let tx = unbroadcast.get(&outpoint.txid)?;
                    tx.output.get(outpoint.vout as usize).cloned()
                })?;
                Some(addresses.owns(wallet, &txout.script_pubkey))
            }
            _ => None,
        })
        .collect()
}

/// Whether a transaction the file names can't be told apart: the file has no origins and no
/// address or coin of this wallet, and another wallet of the app holds the transaction too, so
/// the record's label could be from either side.
fn ambiguous(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    txid: Txid,
    file_names_us: bool,
) -> bool {
    if file_names_us {
        return false;
    }
    let Some(tx) = wallet.get_tx(txid) else {
        return false;
    };
    let others = wallet
        .tx_graph
        .index
        .keychains()
        .map(|((other, _), _)| other)
        .filter(|other| *other != key)
        .collect::<BTreeSet<_>>();
    others
        .into_iter()
        .any(|other| tx_is_ours(wallet, other, &tx))
}

/// Whether the record of `r` would clear the label of a send of `key`, which the import never
/// does: signing the send required the label.
fn clears_a_send(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    unbroadcast: &HashMap<Txid, &bitcoin::Transaction>,
    r: &LabelRef,
    target: &Option<String>,
) -> bool {
    let LabelRef::Tx(txid) = r else {
        return false;
    };
    // A send being signed is a send of this wallet whatever the wallet's view holds, since a
    // PSBT brings the prevouts of the coins it spends with it.
    let send = unbroadcast.contains_key(txid)
        || wallet
            .get_tx(*txid)
            .is_some_and(|tx| wallet.is_send(key, &tx));
    target.is_none() && send && wallet.label(key, r).is_some()
}

impl OurOrigins {}

/// The label each of `file`'s records keeps once the file lands. A received payment's or
/// received coin's label equal to the one it inherits from its address is not kept, so the record
/// keeps inheriting, unless the record has that label of its own already. A send's change always
/// keeps a label of its own, so relabelling the send later still leaves the change alone. What a record
/// inherits is read with the file's own labels in place, so addresses go first, then
/// transactions, then coins, each inheriting from the ones before.
fn label_targets(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    file: impl Iterator<Item = (LabelRef, Option<String>)>,
) -> BTreeMap<LabelRef, Option<String>> {
    let mut file = file.collect::<Vec<_>>();
    file.sort_by_key(|(r, _)| match r {
        LabelRef::Addr(_) => 0,
        LabelRef::Tx(_) => 1,
        LabelRef::Output(_) => 2,
    });
    let mut targets = BTreeMap::new();
    for (r, label) in file {
        let label_of = |r: &LabelRef| match targets.get(r) {
            Some(target) => Option::clone(target),
            None => wallet.label(key, r).map(str::to_owned),
        };
        let inherited = match &r {
            LabelRef::Tx(txid) => wallet.inherited_tx_label(key, *txid, label_of),
            LabelRef::Output(outpoint) if received(wallet, key, *outpoint) => {
                wallet.inherited_output_label(key, *outpoint, label_of)
            }
            LabelRef::Output(_) | LabelRef::Addr(_) => None,
        };
        let own = wallet.label(key, &r);
        let target = label
            .filter(|label| own == Some(label.as_str()) || inherited.as_deref() != Some(label));
        targets.insert(r, target);
    }
    targets
}

/// The freezes and unfreezes that `requests` ask for and that change something. Freezing needs
/// an unspent coin, since a freeze is something the coin list shows. Unfreezing doesn't, so a
/// freeze left on a coin since spent can be lifted.
fn freeze_changes(
    wallet: &mut CoordSuperWallet,
    key: MasterAppkey,
    requests: BTreeMap<OutPoint, bool>,
) -> Vec<FrozenCoinsMutation> {
    let unspent = wallet
        .unspent(key)
        .into_iter()
        .map(|(_, utxo)| utxo.outpoint)
        .collect::<BTreeSet<_>>();
    requests
        .into_iter()
        .filter(|&(outpoint, frozen)| wallet.is_frozen(&outpoint) != frozen)
        .filter_map(|(outpoint, frozen)| {
            if !frozen {
                Some(FrozenCoinsMutation::Unfreeze(outpoint))
            } else if unspent.contains(&outpoint) {
                Some(FrozenCoinsMutation::Freeze(outpoint))
            } else {
                None
            }
        })
        .collect()
}

/// The wallet's addresses `records` show were handed out or paid: each `addr` record that shows
/// it, and each address an `output` or `input` record names by `keypath`, since Sparrow's
/// `heights` leave out a payment still confirming. A coin record's `keypath` counts only when the
/// file's own record of that address shows the address is the wallet's.
fn handed_out<'a>(
    addresses: &Addresses,
    records: impl Iterator<Item = &'a Record>,
) -> BTreeSet<BitcoinBip32Path> {
    records
        .filter_map(|record| match record.kind.as_str() {
            "addr" if record.shows_handed_out() => addresses.get(&record.reference),
            "output" | "input" => record.keypath().filter(|path| addresses.has_path(path)),
            _ => None,
        })
        .collect()
}

/// Reveal `handed_out`, up to the highest address on each keychain, and mark its change
/// addresses used, so no send pays its change there (see [`CoordSuperWallet::hand_out_address`]).
/// Each reveal is written before the wallet's index moves. A label on an address Receive could
/// still hand out invites reuse of the address, so a label is never kept without its reveal. A
/// reveal kept without its label is harmless: Receive only skips the address. Returns how many
/// of the addresses weren't marked used before.
fn reveal_handed_out(
    wallet: &mut CoordSuperWallet,
    key: MasterAppkey,
    handed_out: BTreeSet<BitcoinBip32Path>,
) -> Result<usize, ImportError> {
    let index = |path: &BitcoinBip32Path| path.index.to_u32();
    let within = handed_out
        .into_iter()
        .filter(|path| index(path) <= reveal_end(wallet, key, path.account_keychain))
        .collect::<Vec<_>>();
    let unmarked = within
        .iter()
        .filter(|path| {
            let keychain = (key, path.account_keychain);
            let last = wallet.tx_graph.index.last_revealed_index(keychain);
            let change = path.account_keychain == BitcoinAccountKeychain::internal();
            last.is_none_or(|last| index(path) > last)
                || (change && !wallet.tx_graph.index.is_used(keychain, index(path)))
        })
        .count();
    let mut reveal = BTreeMap::<BitcoinAccountKeychain, u32>::new();
    for path in &within {
        let to = reveal.entry(path.account_keychain).or_default();
        *to = (*to).max(index(path));
    }
    for (keychain, index) in reveal {
        wallet
            .reveal_to(key, keychain, index)
            .map_err(ImportError::Labels)?;
    }
    for path in within
        .iter()
        .filter(|path| path.account_keychain == BitcoinAccountKeychain::internal())
    {
        wallet
            .mark_change_used(key, index(path))
            .map_err(ImportError::Labels)?;
    }
    Ok(unmarked)
}

/// Write the file's freezes and labels in one database transaction, then change them in memory.
/// A write the database refuses takes them back out, so neither the database nor the screen ever
/// holds half of them.
fn apply_import(
    wallet: &mut CoordSuperWallet,
    labels: Vec<LabelsMutation>,
    freezes: Vec<FrozenCoinsMutation>,
) -> Result<(), ImportError> {
    const BEGIN: &str = "SAVEPOINT bip329_import";
    const COMMIT: &str = "RELEASE bip329_import";
    const UNDO: &str = "ROLLBACK TO bip329_import; RELEASE bip329_import";

    let mut db = wallet.db.lock().unwrap();
    db.execute_batch(BEGIN)
        .map_err(|err| ImportError::Commit(err.into()))?;
    let written = wallet
        .frozen
        .persist_update(&mut db, freezes.clone())
        .map_err(ImportError::Freezes)
        .and_then(|()| {
            wallet
                .labels
                .persist_update(&mut db, labels.clone())
                .map_err(ImportError::Labels)
        })
        .and_then(|()| {
            db.execute_batch(COMMIT)
                .map_err(|err| ImportError::Commit(err.into()))
        });
    if let Err(err) = written {
        if let Err(undo) = db.execute_batch(UNDO) {
            event!(
                Level::ERROR,
                error = undo.to_string(),
                "failed to roll back a refused import"
            );
        }
        return Err(err);
    }
    drop(db);

    let frozen = wallet.frozen.MUTATE_NO_PERSIST();
    for mutation in freezes {
        frozen.apply(mutation);
    }
    let kept = wallet.labels.MUTATE_NO_PERSIST();
    for mutation in labels {
        kept.apply(mutation);
    }
    Ok(())
}

/// An imported label as it is kept, and whether it had to be cut to fit. BIP-329 lets an
/// importer cut a label and asks that the user hear about the cut, so the cut is counted.
fn imported_label(label: &str) -> (Option<String>, bool) {
    let line = one_line(label);
    let (line, truncated) = match line.char_indices().nth(MAX_LABEL_CHARS) {
        Some((end, _)) => (line[..end].trim_end().to_owned(), true),
        None => (line, false),
    };
    let kept = stored_label(&line).expect("cut to the limit, so within the limit");
    (kept, truncated)
}

enum Resolved {
    Ref(LabelRef),
    Malformed,
    NotStored,
    UnknownType,
    NotInWallet,
}

/// The record of the wallet `key` that `record` names. An address is kept in its usual form,
/// whatever case the file wrote it in, so it meets the label the receive screen gave it, and is
/// the wallet's when `addresses` found it.
fn resolve(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    unbroadcast: &HashMap<Txid, &bitcoin::Transaction>,
    addresses: &Addresses,
    record: &Record,
) -> Resolved {
    let r = match record.kind.as_str() {
        "tx" => Txid::from_str(&record.reference).map(LabelRef::Tx).ok(),
        "addr" => match bitcoin::Address::from_str(&record.reference) {
            Ok(address) => match address.require_network(wallet.network) {
                // Found, and revealed or watched by now: an address too far out to reveal
                // holds no label, since no export could write the label back out.
                Ok(address)
                    if addresses.get(&record.reference).is_some()
                        && wallet.spk_path(key, address.script_pubkey()).is_some() =>
                {
                    return Resolved::Ref(LabelRef::Addr(address.to_string()))
                }
                _ => return Resolved::NotInWallet,
            },
            Err(_) => None,
        },
        "output" => OutPoint::from_str(&record.reference)
            .map(LabelRef::Output)
            .ok(),
        "input" | "pubkey" | "xpub" | "spscan" => return Resolved::NotStored,
        _ => return Resolved::UnknownType,
    };
    match r {
        None => Resolved::Malformed,
        Some(r) if is_ours(wallet, key, unbroadcast, &r) => Resolved::Ref(r),
        Some(_) => Resolved::NotInWallet,
    }
}

/// Whether `r` names something of the wallet `key`: a transaction that pays it or spends from
/// it, one of its addresses, or one of its coins. A send committed and not yet broadcast counts,
/// from `unbroadcast`.
fn is_ours(
    wallet: &CoordSuperWallet,
    key: MasterAppkey,
    unbroadcast: &HashMap<Txid, &bitcoin::Transaction>,
    r: &LabelRef,
) -> bool {
    let ours = |spk: &bitcoin::ScriptBuf| wallet.spk_path(key, spk.clone()).is_some();
    match r {
        LabelRef::Tx(txid) => match wallet.get_tx(*txid) {
            Some(tx) => tx_is_ours(wallet, key, &tx),
            None => unbroadcast
                .get(txid)
                .is_some_and(|tx| tx_is_ours(wallet, key, tx)),
        },
        LabelRef::Addr(address) => bitcoin::Address::from_str(address)
            .ok()
            .and_then(|address| address.require_network(wallet.network).ok())
            .is_some_and(|address| ours(&address.script_pubkey())),
        LabelRef::Output(outpoint) => wallet
            .get_txout(*outpoint)
            .or_else(|| {
                let tx = unbroadcast.get(&outpoint.txid)?;
                tx.output.get(outpoint.vout as usize).cloned()
            })
            .is_some_and(|txout| ours(&txout.script_pubkey)),
    }
}

/// Whether `tx` is a transaction of the wallet `key`: one that pays it or spends from it.
fn tx_is_ours(wallet: &CoordSuperWallet, key: MasterAppkey, tx: &bitcoin::Transaction) -> bool {
    let ours = |spk: &bitcoin::ScriptBuf| wallet.spk_path(key, spk.clone()).is_some();
    tx.output.iter().any(|txout| ours(&txout.script_pubkey))
        || tx.input.iter().any(|txin| {
            wallet
                .get_txout(txin.previous_output)
                .is_some_and(|prevout| ours(&prevout.script_pubkey))
        })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::bitcoin::send::test::Fixture;
    use bdk_chain::bitcoin::{absolute::LockTime, transaction::Version, Amount, TxIn, TxOut};
    use bdk_chain::bitcoin::{hashes::Hash, Txid};
    use frostsnap_core::tweak::{BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex};
    use serde_json::{json, Value};

    /// BIP-329's own test vector, copied from the BIP unchanged.
    const BIP_EXAMPLE: &str = include_str!("../../tests/fixtures/bip329/bip-example.jsonl");

    fn origin(f: &Fixture) -> String {
        origin_for(&crate::bitcoin::multi_x_descriptor_for_account(
            f.master_appkey,
            BitcoinAccount::default(),
            f.wallet.network.into(),
        ))
    }

    fn address_of(f: &Fixture, coin: OutPoint) -> String {
        let txout = f.wallet.get_txout(coin).unwrap();
        bitcoin::Address::from_script(&txout.script_pubkey, f.wallet.network)
            .unwrap()
            .to_string()
    }

    fn label(f: &Fixture, r: LabelRef) -> Option<String> {
        f.wallet.label(f.master_appkey, &r).map(str::to_owned)
    }

    fn set(f: &mut Fixture, r: LabelRef, label: &str) {
        f.wallet.set_label(f.master_appkey, r, label).unwrap();
    }

    fn frozen(f: &Fixture, coin: OutPoint) -> bool {
        f.wallet.is_frozen(&coin)
    }

    fn import(f: &mut Fixture, text: &str) -> Result<ImportSummary, ImportError> {
        import_labels(&mut f.wallet, f.master_appkey, text, &[])
    }

    /// Makes the database refuse new rows in `table`, the way a full disk refuses them, while
    /// every other table still takes writes.
    fn refuse_rows(f: &Fixture, table: &str) {
        f.wallet
            .db
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER refuse_{table} BEFORE INSERT ON {table} \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .unwrap();
    }

    fn export(f: &mut Fixture) -> String {
        export_labels(&mut f.wallet, f.master_appkey, &[])
    }

    fn lines(records: &[Value]) -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    }

    /// A wallet with a labelled receive, a labelled change coin and a third coin, nothing frozen.
    struct Wallet {
        f: Fixture,
        received: OutPoint,
        change: OutPoint,
        plain: OutPoint,
    }

    fn wallet() -> Wallet {
        let mut f = Fixture::new();
        let received = f.fund(0, 100_000, 100);
        let change = f.fund_keychain(BitcoinAccountKeychain::internal(), 0, 50_000, 101);
        let plain = f.fund(1, 20_000, 102);
        Wallet {
            f,
            received,
            change,
            plain,
        }
    }

    #[test]
    fn the_bip_example_records_parse() {
        let records = records(BIP_EXAMPLE)
            .map(|record| record.expect("every example line is a record"))
            .collect::<Vec<_>>();
        let kinds = records.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>();
        assert_eq!(
            kinds,
            ["tx", "addr", "pubkey", "input", "output", "xpub", "spscan", "tx"]
        );
        assert_eq!(
            records[0].origin.as_deref(),
            Some("wpkh([d34db33f/84'/0'/0'])")
        );
        assert_eq!(records[1].origin, None);
        assert_eq!(records[1].label.as_deref(), Some("Address"));
        assert_eq!(records[4].spendable, Some(false));
        assert_eq!(records[4].label.as_deref(), Some("Output"));
    }

    /// The example names a wpkh wallet, so it is another wallet's file, and nothing in it lands.
    #[test]
    fn the_bip_example_is_refused_as_another_wallets_file() {
        let mut w = wallet();
        match import(&mut w.f, BIP_EXAMPLE) {
            Err(ImportError::OtherWallet) => {}
            other => panic!("expected OtherWallet, got {other:?}"),
        }
    }

    /// Without its origins, the example still names its wallet by its address, which is not this
    /// wallet's, so the file is refused whole.
    #[test]
    fn the_bip_example_without_origins_is_known_by_its_address() {
        let mut w = wallet();
        let text = records(BIP_EXAMPLE)
            .map(|record| {
                let mut record = record.unwrap();
                record.origin = None;
                format!("{}\n", serde_json::to_string(&record).unwrap())
            })
            .collect::<String>();
        match import(&mut w.f, &text) {
            Err(ImportError::OtherWallet) => {}
            other => panic!("expected OtherWallet, got {other:?}"),
        }
    }

    /// The origin BIP-329 asks for: the descriptor with its key reduced to the key origin.
    #[test]
    fn the_origin_is_the_descriptor_without_keys_or_children() {
        let f = Fixture::new();
        let fingerprint = f
            .master_appkey
            .derive_appkey(frostsnap_core::tweak::AppTweakKind::Bitcoin)
            .fingerprint();
        assert_eq!(origin(&f), format!("tr([{fingerprint}/0/0])"));

        // The xpub is BIP-32's first test vector, the one BIP-329's example uses too.
        let wpkh: Descriptor<DescriptorPublicKey> = "wpkh([d34db33f/84'/0'/0']xpub661MyMwAqRbcFtXgS5sYJABqqG9YLmC4Q1Rdap9gSE8NqtwybGhePY2gZ29ESFjqJoCu1Rupje8YtGqsefD265TMg7usUDFdp6W1EGMcet8/0/*)"
            .parse()
            .unwrap();
        assert_eq!(origin_for(&wpkh), "wpkh([d34db33f/84'/0'/0'])");
    }

    /// Export writes the labels the user sees: a transaction or coin that inherits its label gets
    /// a record of its own, since Sparrow doesn't pass labels down on import. Every address the
    /// wallet revealed gets a record with its `keypath`, labelled or not, so a restore never offers
    /// one again. No record carries an `origin`, so a Sparrow wallet built from either of this
    /// key's descriptors takes them all.
    #[test]
    fn export_writes_the_labels_the_user_sees_and_frozen_coins() {
        let mut w = wallet();
        set(&mut w.f, LabelRef::Tx(w.change.txid), "Rent");
        let address = address_of(&w.f, w.received);
        set(&mut w.f, LabelRef::Addr(address.clone()), "Acme payroll");
        set(&mut w.f, LabelRef::Output(w.change), "Emergency fund");
        w.f.freeze(w.change);
        w.f.freeze(w.plain);

        let text = export(&mut w.f);
        assert!(text.ends_with('\n'));
        let mut exported = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let mut expected = vec![
            json!({"type": "tx", "ref": w.received.txid.to_string(), "label": "Acme payroll"}),
            json!({"type": "tx", "ref": w.change.txid.to_string(), "label": "Rent"}),
            json!({"type": "addr", "ref": address, "label": "Acme payroll", "keypath": "/0/0"}),
            json!({"type": "addr", "ref": receive_address(&w.f, 1), "keypath": "/0/1"}),
            json!({"type": "addr", "ref": address_of(&w.f, w.change), "keypath": "/1/0"}),
            json!({"type": "output", "ref": w.received.to_string(), "label": "Acme payroll"}),
            json!({"type": "output", "ref": w.change.to_string(), "label": "Emergency fund", "spendable": false}),
            json!({"type": "output", "ref": w.plain.to_string(), "spendable": false}),
        ];
        exported.sort_by_key(Value::to_string);
        expected.sort_by_key(Value::to_string);
        assert_eq!(exported, expected);
    }

    /// Emoji, right-to-left text, quotes and backslashes are JSON's to escape, and every record
    /// stays on its line.
    #[test]
    fn awkward_label_text_round_trips_on_one_line() {
        let mut w = wallet();
        let awkward = "Café 🧡 \"the KYC one\" \\ مرحبا\u{200f}";
        set(&mut w.f, LabelRef::Output(w.plain), awkward);
        set(&mut w.f, LabelRef::Tx(w.plain.txid), "Rent\nJanuary");

        let text = export(&mut w.f);
        let labelled = records(&text)
            .flatten()
            .filter(|record| record.label.is_some());
        assert_eq!(labelled.count(), 2);
        assert_eq!(text.lines().count(), records(&text).count());
        set(&mut w.f, LabelRef::Output(w.plain), "");
        set(&mut w.f, LabelRef::Tx(w.plain.txid), "");

        import(&mut w.f, &text).unwrap();
        assert_eq!(
            label(&w.f, LabelRef::Output(w.plain)).as_deref(),
            Some(awkward)
        );
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.plain.txid)).as_deref(),
            Some("Rent January")
        );
    }

    /// Export, lose everything, import: the labels and freezes are back as they were, and a
    /// second export is the same file.
    #[test]
    fn export_then_import_is_identity() {
        let mut w = wallet();
        let address = address_of(&w.f, w.received);
        set(&mut w.f, LabelRef::Tx(w.change.txid), "Rent");
        set(&mut w.f, LabelRef::Addr(address.clone()), "Acme payroll");
        set(&mut w.f, LabelRef::Output(w.change), "Emergency fund");
        w.f.freeze(w.change);
        w.f.freeze(w.plain);
        let exported = export(&mut w.f);

        set(&mut w.f, LabelRef::Tx(w.change.txid), "");
        set(&mut w.f, LabelRef::Addr(address.clone()), "");
        set(&mut w.f, LabelRef::Output(w.change), "");
        for coin in [w.change, w.plain] {
            w.f.wallet
                .set_coin_frozen(w.f.master_appkey, coin, false)
                .unwrap();
        }

        let summary = import(&mut w.f, &exported).unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                labels_set: 3,
                freezes_changed: 2,
                ..ImportSummary::default()
            }
        );
        assert_eq!(export(&mut w.f), exported);
        assert!(frozen(&w.f, w.change) && frozen(&w.f, w.plain));
        assert!(!frozen(&w.f, w.received));
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.received.txid)),
            None,
            "the received payment still takes its label from its address"
        );
        assert_eq!(label(&w.f, LabelRef::Output(w.received)), None);
    }

    /// A file whose origins all name another wallet is that wallet's file, so not one of its
    /// records lands, not even the ones without an origin that would match.
    #[test]
    fn a_file_whose_origins_are_all_another_wallets_is_refused() {
        let mut w = wallet();
        set(&mut w.f, LabelRef::Tx(w.plain.txid), "Rent");
        let text = lines(&[
            json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": "Groceries"}),
            json!({"type": "output", "ref": w.plain.to_string(), "spendable": false}),
            json!({"type": "tx", "ref": w.change.txid.to_string(), "label": "Theirs", "origin": "tr([deadbeef/0/0])"}),
        ]);

        match import(&mut w.f, &text) {
            Err(ImportError::OtherWallet) => {}
            other => panic!("expected OtherWallet, got {other:?}"),
        }
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.plain.txid)).as_deref(),
            Some("Rent")
        );
        assert_eq!(label(&w.f, LabelRef::Tx(w.change.txid)), None);
        assert!(!frozen(&w.f, w.plain));
    }

    /// A file holding several wallets, as Sparrow writes one for several accounts, gives this
    /// wallet its own records. The other wallets' records are skipped and counted, the way
    /// Sparrow skips them.
    #[test]
    fn another_wallets_records_beside_ours_are_skipped_and_counted() {
        let mut w = wallet();
        let ours = origin(&w.f);
        let theirs = "tr([deadbeef/0/0])";
        let text = lines(&[
            json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": "Groceries", "origin": ours}),
            json!({"type": "tx", "ref": w.change.txid.to_string(), "label": "Theirs", "origin": theirs}),
            json!({"type": "output", "ref": w.plain.to_string(), "spendable": false, "origin": theirs}),
            json!({"type": "tx", "ref": w.received.txid.to_string(), "origin": theirs}),
        ]);

        let summary = import(&mut w.f, &text).unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                labels_set: 1,
                skipped_other_wallet: 2,
                ..ImportSummary::default()
            },
            "the unlabelled record of the other wallet changes nothing, so it is not counted"
        );
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.plain.txid)).as_deref(),
            Some("Groceries")
        );
        assert_eq!(label(&w.f, LabelRef::Tx(w.change.txid)), None);
        assert!(!frozen(&w.f, w.plain));
    }

    /// Sparrow and others may write the origin's fingerprint in capitals or harden with `h`, and
    /// the file is still this wallet's.
    #[test]
    fn an_origin_matches_whatever_its_case_or_hardened_marker() {
        let mut w = wallet();
        let ours = origin(&w.f).to_uppercase().replace("TR(", "tr(");
        let text = lines(&[
            json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": "Rent", "origin": ours}),
        ]);
        assert_eq!(import(&mut w.f, &text).unwrap().labels_set, 1);
        assert!(origins_match(
            "wpkh([D34DB33F/84h/0H/0'])",
            "wpkh([d34db33f/84'/0'/0'])"
        ));
        assert!(!origins_match(
            "wpkh([d34db33f/84'/0'/0'])",
            "tr([d34db33f/84'/0'/0'])"
        ));
    }

    /// Origins are compared the way Sparrow compares them: the script type and the set of key
    /// origins, whatever the order of the keys, the hardened marker or a key written after its
    /// origin.
    #[test]
    fn origins_compare_by_script_type_and_key_origins() {
        assert!(origins_match(
            "tr([4a340158/0/0])",
            "tr([4A340158/0/0]xpub6Bwfz)"
        ));
        assert!(origins_match(
            "wsh(sortedmulti(2,[aaaaaaaa/48h/0h/0h/2h],[bbbbbbbb/48h/0h/0h/2h]))",
            "wsh(sortedmulti(2,[bbbbbbbb/48'/0'/0'/2'],[aaaaaaaa/48'/0'/0'/2']))"
        ));
        assert!(!origins_match("tr([4a340158/0/0])", "tr([4a340158/0/1])"));
        assert!(!origins_match("tr([4a340158/0/0])", "tr([4a340158/0h/0])"));
        assert!(!origins_match(
            "tr([4a340158/0/0])",
            "sh(wpkh([4a340158/0/0]))"
        ));
        assert!(!origins_match(
            "wsh(sortedmulti(2,[aaaaaaaa/48h/0h/0h/2h],[bbbbbbbb/48h/0h/0h/2h]))",
            "wsh(sortedmulti(2,[aaaaaaaa/48h/0h/0h/2h]))"
        ));
    }

    /// BIP-329: "If the label or spendable properties are omitted, the importing wallet should
    /// not alter these values."
    #[test]
    fn a_missing_label_or_spendable_leaves_the_value_alone() {
        let mut w = wallet();
        set(&mut w.f, LabelRef::Output(w.plain), "Kept apart");
        w.f.freeze(w.plain);

        let summary = import(
            &mut w.f,
            &lines(&[json!({"type": "output", "ref": w.plain.to_string()})]),
        )
        .unwrap();
        assert_eq!(summary, ImportSummary::default());
        assert_eq!(
            label(&w.f, LabelRef::Output(w.plain)).as_deref(),
            Some("Kept apart")
        );
        assert!(frozen(&w.f, w.plain));

        import(
            &mut w.f,
            &lines(&[json!({"type": "output", "ref": w.plain.to_string(), "label": "Savings"})]),
        )
        .unwrap();
        assert!(frozen(&w.f, w.plain), "no spendable, so still frozen");
        import(
            &mut w.f,
            &lines(&[json!({"type": "output", "ref": w.plain.to_string(), "spendable": true})]),
        )
        .unwrap();
        assert_eq!(
            label(&w.f, LabelRef::Output(w.plain)).as_deref(),
            Some("Savings"),
            "no label, so still Savings"
        );
    }

    /// A label that is present but empty is a label of nothing: the stored one is cleared.
    #[test]
    fn an_empty_label_clears_the_stored_label() {
        let mut w = wallet();
        set(&mut w.f, LabelRef::Tx(w.plain.txid), "Rent");
        let summary = import(
            &mut w.f,
            &lines(&[json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": ""})]),
        )
        .unwrap();
        assert_eq!(summary.labels_set, 1);
        assert_eq!(label(&w.f, LabelRef::Tx(w.plain.txid)), None);
    }

    #[test]
    fn spendable_freezes_and_unfreezes_coins() {
        let mut w = wallet();
        let freeze =
            lines(&[json!({"type": "output", "ref": w.plain.to_string(), "spendable": false})]);
        let unfreeze =
            lines(&[json!({"type": "output", "ref": w.plain.to_string(), "spendable": true})]);

        assert_eq!(import(&mut w.f, &freeze).unwrap().freezes_changed, 1);
        assert!(frozen(&w.f, w.plain));
        assert_eq!(
            import(&mut w.f, &freeze).unwrap().freezes_changed,
            0,
            "already frozen, so nothing changed"
        );

        assert_eq!(import(&mut w.f, &unfreeze).unwrap().freezes_changed, 1);
        assert!(!frozen(&w.f, w.plain));
        assert_eq!(import(&mut w.f, &unfreeze).unwrap().freezes_changed, 0);
    }

    /// A coin already spent has nothing left to freeze, so `"spendable": false` on its record
    /// changes nothing and fails nothing, and its label still lands.
    #[test]
    fn spendable_on_a_spent_coin_changes_no_freeze() {
        let mut w = wallet();
        let spent = w.received;
        w.f.spend_paying_unannounced_change(spent, 3, 80_000, 103);
        let summary = import(
            &mut w.f,
            &lines(&[json!({"type": "output", "ref": spent.to_string(), "label": "Old coin", "spendable": false})]),
        )
        .unwrap();
        assert_eq!(summary.freezes_changed, 0);
        assert_eq!(summary.labels_set, 1);
        assert!(!frozen(&w.f, spent));
    }

    /// The file a person actually has: a byte-order mark, Windows line endings, blank lines, a
    /// line that is not JSON, types from the future, and records of coins and addresses that are
    /// not this wallet's. The good records land and the rest are counted.
    #[test]
    fn a_messy_file_imports_what_it_can_and_counts_the_rest() {
        let mut w = wallet();
        let ours = origin(&w.f);
        let address = address_of(&w.f, w.received);
        let foreign_tx = Txid::from_byte_array([0xab; 32]);
        let good = [
            json!({"type": "tx", "ref": w.change.txid.to_string(), "label": "Rent", "origin": ours}),
            json!({"type": "addr", "ref": address.to_uppercase(), "label": "Acme payroll"}),
            json!({"type": "output", "ref": w.plain.to_string(), "label": "Kept apart", "spendable": false}),
        ]
        .map(|record| record.to_string());
        let text = [
            format!("\u{feff}{}", good[0]),
            String::new(),
            "{\"type\": \"tx\", \"ref\": ".into(),
            "   ".into(),
            good[1].clone(),
            json!({"type": "widget", "ref": "x", "label": "From the future"}).to_string(),
            json!({"type": "input", "ref": format!("{}:0", w.change.txid), "label": "Spent"}).to_string(),
            json!({"label": "No type or ref"}).to_string(),
            json!({"type": "output", "ref": w.plain.to_string(), "spendable": "false"}).to_string(),
            json!({"type": "tx", "ref": "not a txid", "label": "Bad ref"}).to_string(),
            json!({"type": "tx", "ref": foreign_tx.to_string(), "label": "Not ours"}).to_string(),
            json!({"type": "output", "ref": format!("{foreign_tx}:0"), "spendable": false}).to_string(),
            json!({"type": "output", "ref": format!("{}:7", w.plain.txid), "label": "No such output"}).to_string(),
            json!({"type": "addr", "ref": "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", "label": "Not ours"}).to_string(),
            json!({"type": "addr", "ref": "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx", "label": "Testnet"}).to_string(),
            good[2].clone(),
            String::new(),
        ]
        .join("\r\n");

        let summary = import(&mut w.f, &text).unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                labels_set: 3,
                freezes_changed: 1,
                skipped_malformed: 4,
                skipped_not_stored: 1,
                skipped_unknown_type: 1,
                skipped_not_in_wallet: 5,
                skipped_other_wallet: 0,
                ..ImportSummary::default()
            }
        );
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.change.txid)).as_deref(),
            Some("Rent")
        );
        assert_eq!(
            label(&w.f, LabelRef::Addr(address)).as_deref(),
            Some("Acme payroll"),
            "an address is kept in its usual form, whatever case the file wrote it in"
        );
        assert_eq!(
            label(&w.f, LabelRef::Output(w.plain)).as_deref(),
            Some("Kept apart")
        );
        assert!(frozen(&w.f, w.plain));
        assert_eq!(label(&w.f, LabelRef::Tx(foreign_tx)), None);
    }

    /// BIP-329 lets an importer cut a label down to size and asks that it say so: a label past
    /// 255 characters is cut, counted, and still lands.
    #[test]
    fn an_imported_label_past_the_limit_is_cut_and_counted() {
        let mut w = wallet();
        let long = format!("{} tail", "🧡".repeat(MAX_LABEL_CHARS));
        let summary = import(
            &mut w.f,
            &lines(&[json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": long})]),
        )
        .unwrap();
        assert_eq!(summary.labels_set, 1);
        assert_eq!(summary.labels_truncated, 1);
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.plain.txid)),
            Some("🧡".repeat(MAX_LABEL_CHARS))
        );
    }

    /// An import lands whole or not at all. Here the freezes are refused after the labels were
    /// written, and the labels go back out with them, in memory and on disk.
    #[test]
    fn a_refused_freeze_keeps_the_files_labels_out_too() {
        let mut f = Fixture::on_disk();
        let coin = f.fund(0, 100_000, 100);
        f.wallet
            .set_label(f.master_appkey, LabelRef::Tx(coin.txid), "Rent")
            .unwrap();
        refuse_rows(&f, "fs_frozen_coins");
        let text = lines(&[
            json!({"type": "tx", "ref": coin.txid.to_string(), "label": "Groceries"}),
            json!({"type": "output", "ref": coin.to_string(), "label": "Kept apart", "spendable": false}),
        ]);

        let err = import(&mut f, &text).expect_err("the freeze is refused");
        assert!(matches!(err, ImportError::Freezes(_)), "got {err:?}");
        assert_eq!(
            err.to_string(),
            "Saving the frozen coins failed, so the file changed nothing."
        );
        let unchanged = |f: &Fixture| {
            assert_eq!(label(f, LabelRef::Tx(coin.txid)).as_deref(), Some("Rent"));
            assert_eq!(label(f, LabelRef::Output(coin)), None);
            assert!(!frozen(f, coin));
        };
        unchanged(&f);
        f.restart();
        unchanged(&f);
    }

    /// And a label the database refuses keeps the file's freezes and unfreezes out.
    #[test]
    fn a_refused_label_keeps_the_files_freezes_out_too() {
        let mut f = Fixture::on_disk();
        let to_freeze = f.fund(0, 100_000, 100);
        let to_unfreeze = f.fund(1, 50_000, 101);
        f.freeze(to_unfreeze);
        refuse_rows(&f, "fs_labels");
        let text = lines(&[
            json!({"type": "output", "ref": to_freeze.to_string(), "spendable": false}),
            json!({"type": "output", "ref": to_unfreeze.to_string(), "spendable": true}),
            json!({"type": "tx", "ref": to_freeze.txid.to_string(), "label": "Rent"}),
        ]);

        let err = import(&mut f, &text).expect_err("the label is refused");
        assert!(matches!(err, ImportError::Labels(_)), "got {err:?}");
        assert_eq!(
            err.to_string(),
            "Saving the labels failed, so the file changed nothing."
        );
        let unchanged = |f: &Fixture| {
            assert!(!frozen(f, to_freeze));
            assert!(frozen(f, to_unfreeze));
            assert_eq!(label(f, LabelRef::Tx(to_freeze.txid)), None);
        };
        unchanged(&f);
        f.restart();
        unchanged(&f);
    }

    /// A send this wallet committed and has not broadcast is the wallet's, though no sync has
    /// seen it, so its transaction and its change take labels from a file. Its payment to someone
    /// else is still not the wallet's.
    #[test]
    fn an_unbroadcast_send_takes_its_labels_from_a_file() {
        let mut w = wallet();
        let change = BitcoinBip32Path::internal(NormalIndex::new(5).unwrap());
        let send = bitcoin::Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: w.plain,
                ..Default::default()
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: bitcoin::Address::from_str(
                        "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
                    )
                    .unwrap()
                    .assume_checked()
                    .script_pubkey(),
                },
                TxOut {
                    value: Amount::from_sat(9_000),
                    script_pubkey: crate::bitcoin::peek_spk(w.f.master_appkey, change),
                },
            ],
        };
        let txid = send.compute_txid();
        let text = lines(&[
            json!({"type": "tx", "ref": txid.to_string(), "label": "Rent"}),
            json!({"type": "output", "ref": format!("{txid}:1"), "label": "Rent"}),
            json!({"type": "output", "ref": format!("{txid}:0"), "label": "Landlord"}),
        ]);

        let unseen = import(&mut w.f, &text).unwrap();
        assert_eq!(unseen.skipped_not_in_wallet, 3, "no sync has seen the send");

        let summary = import_labels(&mut w.f.wallet, w.f.master_appkey, &text, &[send]).unwrap();
        assert_eq!(summary.labels_set, 2);
        assert_eq!(summary.skipped_not_in_wallet, 1, "the payment is not ours");
        assert_eq!(label(&w.f, LabelRef::Tx(txid)).as_deref(), Some("Rent"));
        assert_eq!(
            label(&w.f, LabelRef::Output(OutPoint::new(txid, 1))).as_deref(),
            Some("Rent")
        );
        assert_eq!(label(&w.f, LabelRef::Output(OutPoint::new(txid, 0))), None);
    }

    /// The address of receive index `index` of the fixture's key.
    fn receive_address(f: &Fixture, index: u32) -> String {
        let path = BitcoinBip32Path::external(NormalIndex::new(index).unwrap());
        bitcoin::Address::from_script(
            &crate::bitcoin::peek_spk(f.master_appkey, path),
            f.wallet.network,
        )
        .unwrap()
        .to_string()
    }

    /// A restored wallet imports the labels of addresses already handed out. Those addresses are
    /// revealed and kept, so Receive moves past them instead of handing one of them out again.
    #[test]
    fn importing_address_labels_reveals_those_addresses() {
        let mut f = Fixture::on_disk();
        let text = lines(
            &(0..4)
                .map(|i| json!({"type": "addr", "ref": receive_address(&f, i), "label": format!("Payer {i}")}))
                .collect::<Vec<_>>(),
        );
        assert_eq!(import(&mut f, &text).unwrap().labels_set, 4);
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 4);

        f.restart();
        assert_eq!(
            f.wallet.next_address(f.master_appkey).index,
            4,
            "the reveal is on disk"
        );
    }

    /// A labelled address far past the last one used is watched once imported. The chain source
    /// only watches a window past the addresses it knows, and a payment to an address it doesn't
    /// watch would never arrive in the wallet.
    #[test]
    fn an_imported_address_far_out_is_watched() {
        use bdk_electrum_streaming::ClientAction;
        let mut f = Fixture::new();
        f.handler.drain_tracked();
        let text =
            lines(&[json!({"type": "addr", "ref": receive_address(&f, 120), "label": "Payer"})]);
        import(&mut f, &text).unwrap();

        let watched_from = f
            .handler
            .drain_tracked()
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::AddDescriptor {
                    keychain,
                    next_index,
                    ..
                } if keychain == (f.master_appkey, BitcoinAccountKeychain::external()) => {
                    Some(next_index)
                }
                _ => None,
            })
            .max();
        assert_eq!(watched_from, Some(121));
    }

    /// An export holds what the wallet has now. A label left from a send that never went out is
    /// not written, while a send still waiting to be broadcast keeps its labels.
    #[test]
    fn export_writes_only_records_the_wallet_has() {
        let mut w = wallet();
        let gone = Txid::from_byte_array([0xcd; 32]);
        set(&mut w.f, LabelRef::Tx(gone), "Cancelled send");
        set(&mut w.f, LabelRef::Tx(w.plain.txid), "Rent");
        let pending = bitcoin::Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: w.plain,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(9_000),
                script_pubkey: crate::bitcoin::peek_spk(
                    w.f.master_appkey,
                    BitcoinBip32Path::internal(NormalIndex::new(5).unwrap()),
                ),
            }],
        };
        set(&mut w.f, LabelRef::Tx(pending.compute_txid()), "Waiting");

        let text = export_labels(
            &mut w.f.wallet,
            w.f.master_appkey,
            std::slice::from_ref(&pending),
        );
        let refs = records(&text)
            .map(|record| record.unwrap().reference)
            .collect::<Vec<_>>();
        assert!(refs.contains(&w.plain.txid.to_string()));
        assert!(refs.contains(&pending.compute_txid().to_string()));
        assert!(!refs.contains(&gone.to_string()));
    }

    /// Only freezing needs an unspent coin. A coin already spent can still be unfrozen, which
    /// clears a freeze the wallet would otherwise keep for nothing.
    #[test]
    fn spendable_true_unfreezes_a_spent_coin() {
        let mut w = wallet();
        w.f.freeze(w.received);
        w.f.spend_paying_unannounced_change(w.received, 3, 80_000, 103);
        let summary = import(
            &mut w.f,
            &lines(&[json!({"type": "output", "ref": w.received.to_string(), "spendable": true})]),
        )
        .unwrap();
        assert_eq!(summary.freezes_changed, 1);
        assert!(!frozen(&w.f, w.received));
    }

    /// Two records for one label or one coin are one change, the last record's. The counts say
    /// what changed, so a file that matches the wallet changes nothing.
    #[test]
    fn duplicate_records_count_once_and_the_last_wins() {
        let mut w = wallet();
        let text = lines(&[
            json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": "Rent"}),
            json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": "Groceries"}),
            json!({"type": "output", "ref": w.plain.to_string(), "spendable": false}),
            json!({"type": "output", "ref": w.plain.to_string(), "spendable": true}),
            json!({"type": "output", "ref": w.change.to_string(), "spendable": true}),
            json!({"type": "output", "ref": w.change.to_string(), "spendable": false}),
        ]);
        let summary = import(&mut w.f, &text).unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                labels_set: 1,
                freezes_changed: 1,
                ..ImportSummary::default()
            }
        );
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.plain.txid)).as_deref(),
            Some("Groceries")
        );
        assert!(!frozen(&w.f, w.plain));
        assert!(frozen(&w.f, w.change));

        assert_eq!(
            import(&mut w.f, &text).unwrap(),
            ImportSummary::default(),
            "the same file again changes nothing"
        );
    }

    /// A record without a label or a `spendable` asks for nothing, so it is neither applied nor
    /// counted as skipped, whatever its type. Types Frostsnap doesn't store are counted only when
    /// they carry a label, and so are types BIP-329 doesn't define.
    #[test]
    fn records_that_ask_for_nothing_are_not_counted() {
        let mut w = wallet();
        let foreign = Txid::from_byte_array([0xee; 32]);
        let quiet = lines(&[
            json!({"type": "tx", "ref": w.plain.txid.to_string()}),
            json!({"type": "tx", "ref": foreign.to_string()}),
            json!({"type": "addr", "ref": receive_address(&w.f, 9)}),
            json!({"type": "input", "ref": format!("{foreign}:0")}),
            json!({"type": "xpub", "ref": "xpub661MyMwAqRbcF"}),
            json!({"type": "widget", "ref": "x"}),
        ]);
        assert_eq!(import(&mut w.f, &quiet).unwrap(), ImportSummary::default());

        let labelled = lines(&[
            json!({"type": "input", "ref": format!("{foreign}:0"), "label": "Rent"}),
            json!({"type": "xpub", "ref": "xpub661MyMwAqRbcF", "label": "Frostsnap"}),
            json!({"type": "widget", "ref": "x", "label": "From the future"}),
        ]);
        assert_eq!(
            import(&mut w.f, &labelled).unwrap(),
            ImportSummary {
                skipped_not_stored: 2,
                skipped_unknown_type: 1,
                ..ImportSummary::default()
            }
        );
    }

    /// Sparrow 2.5.3's export of the same wallet, written record by record the way its
    /// `WalletLabels` writer builds records: Gson's field order, the extra fields, an `origin` on
    /// every record but the xpub, `h` for hardened steps, and records for every transaction, address and
    /// coin, labelled or not. The records come in Sparrow's order: the xpub, transactions by
    /// height, receive addresses then change addresses, then each coin followed by the input that
    /// spends it. As in [`SPARROW_SIGNET_EXPORT`], a receive has no `fee`, an address paid and
    /// spent in one block repeats that height in `heights`, and a coin can be labelled and
    /// frozen at once. The wallet is the test key `2·G`, fingerprint 4a340158, funded the way
    /// [`sparrow_wallet`] funds it.
    const SPARROW_EXPORT: &str = include_str!("../../tests/fixtures/bip329/sparrow-2.5.3.jsonl");

    /// The wallet [`SPARROW_EXPORT`] describes: a receive of 100,000 sats to #0 and a send in the
    /// same block that spends it, paying 69,000 back to change #0, then a receive of 50,000 to #1.
    fn sparrow_wallet() -> (Fixture, [OutPoint; 3]) {
        use frostsnap_core::schnorr_fun::fun::{g, G};
        let mut f = Fixture::new();
        f.master_appkey = MasterAppkey::derive_from_rootkey(g!(2 * G).normalize());
        f.wallet.list_addresses(f.master_appkey);
        let salary = f.fund(0, 100_000, 100);
        f.spend_paying_unannounced_change(salary, 0, 69_000, 100);
        let savings = f.fund(1, 50_000, 101);
        let send = f
            .wallet
            .list_transactions(f.master_appkey)
            .into_iter()
            .find(|tx| {
                tx.inner
                    .input
                    .iter()
                    .any(|txin| txin.previous_output == salary)
            })
            .unwrap();
        (f, [salary, savings, OutPoint::new(send.txid, 1)])
    }

    #[test]
    fn a_sparrow_export_imports_with_the_counts_it_should() {
        let (mut f, [salary, savings, change]) = sparrow_wallet();
        let summary = import(&mut f, SPARROW_EXPORT).unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                labels_set: 5,
                freezes_changed: 1,
                skipped_not_stored: 2,
                ..ImportSummary::default()
            },
            "a normal Sparrow export reads as a whole import, and the received coin whose label \
             it inherits anyway keeps inheriting"
        );
        assert_eq!(
            label(&f, LabelRef::Tx(salary.txid)).as_deref(),
            Some("Salary")
        );
        assert_eq!(
            label(&f, LabelRef::Tx(change.txid)).as_deref(),
            Some("Rent")
        );
        assert_eq!(
            label(&f, LabelRef::Addr(receive_address(&f, 0))).as_deref(),
            Some("Acme payroll")
        );
        assert_eq!(label(&f, LabelRef::Output(salary)), None);
        assert_eq!(
            f.wallet.output_label(f.master_appkey, salary).as_deref(),
            Some("Acme payroll")
        );
        assert_eq!(
            label(&f, LabelRef::Output(change)).as_deref(),
            Some("Rent"),
            "change keeps a label of its own"
        );
        assert_eq!(
            label(&f, LabelRef::Output(savings)).as_deref(),
            Some("Savings")
        );
        assert!(frozen(&f, savings));
        assert!(!frozen(&f, change));
        assert_eq!(label(&f, LabelRef::Tx(savings.txid)), None);
    }

    #[test]
    fn our_origin_is_the_origin_sparrow_writes() {
        let (f, _) = sparrow_wallet();
        let theirs = records(SPARROW_EXPORT)
            .flatten()
            .find_map(|record| record.origin)
            .unwrap();
        assert_eq!(theirs, "tr([4a340158/0/0])");
        assert!(origins_match(&theirs, &origin(&f)));
    }

    /// A real Sparrow 2.5.3 export of a signet test wallet: exported from Frostsnap, relabelled
    /// in Sparrow and exported again. The wallet behind it can't be rebuilt here, since the
    /// file holds only its account key, never the master appkey, so its records are read but
    /// not resolved.
    const SPARROW_SIGNET_EXPORT: &str =
        include_str!("../../tests/fixtures/bip329/sparrow-2.5.3-signet.jsonl");

    /// The origin on every record of [`SPARROW_SIGNET_EXPORT`] but the xpub.
    const SPARROW_SIGNET_ORIGIN: &str = "tr([bbca1d1c/0/0])";

    fn signet_records() -> Vec<Record> {
        records(SPARROW_SIGNET_EXPORT)
            .map(|record| record.expect("every line of the real export is a record"))
            .collect()
    }

    #[test]
    fn a_real_sparrow_export_holds_the_records_it_should() {
        let records = signet_records();
        let count = |keep: &dyn Fn(&Record) -> bool, kind: &str| {
            records
                .iter()
                .filter(|record| record.kind == kind && keep(record))
                .count()
        };
        let kinds = ["xpub", "tx", "addr", "output", "input"];
        let every = kinds.map(|kind| count(&|_| true, kind));
        assert_eq!(every, [1, 7, 51, 9, 7]);
        assert_eq!(every.iter().sum::<usize>(), records.len(), "no other kind");

        let labelled = kinds.map(|kind| count(&|record| record.label.is_some(), kind));
        assert_eq!(labelled, [1, 2, 3, 3, 0]);
        let received = |record: &Record| {
            record
                .label
                .as_deref()
                .is_some_and(|label| label.ends_with(" (received)"))
        };
        assert_eq!(count(&received, "output"), 2);

        let frozen = |record: &Record| record.spendable == Some(false);
        assert_eq!(count(&frozen, "output"), 2);
        assert_eq!(
            count(&|record| frozen(record) && record.label.is_some(), "output"),
            1,
            "one frozen coin is labelled too"
        );
        assert_eq!(
            records.iter().filter(|record| frozen(record)).count(),
            2,
            "only coins are frozen"
        );
    }

    /// The real export names its wallet the way Frostsnap names one: a Taproot key at 0/0 under
    /// the fingerprint of the wallet's Bitcoin app key, with nothing that names the network.
    #[test]
    fn a_real_sparrow_exports_origin_is_ours() {
        let records = signet_records();
        assert!(records
            .iter()
            .filter(|record| record.kind != "xpub")
            .all(|record| record.origin.as_deref() == Some(SPARROW_SIGNET_ORIGIN)));

        let (f, _) = sparrow_wallet();
        let ours = Origin::parse(&origin(&f));
        let theirs = Origin::parse(SPARROW_SIGNET_ORIGIN);
        assert_eq!(theirs.script, ours.script);
        let paths = |origin: &Origin| {
            origin
                .keys
                .iter()
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(&theirs), paths(&ours));
        assert_eq!(
            theirs.keys,
            [("bbca1d1c".to_owned(), vec!["0".to_owned(), "0".to_owned()])].into()
        );
    }

    /// Labelling a transaction in Sparrow also labels the address it paid with the same text, and
    /// the coin with the text and " (received)". The address and the coin keep those as labels in
    /// their own right. The transaction's copy is what it inherits from its address anyway, so it
    /// is not stored, and the wallet's other labels and freezes stay put.
    #[test]
    fn sparrows_copies_of_a_tx_label_land_as_labels_of_their_own() {
        let mut w = wallet();
        set(&mut w.f, LabelRef::Output(w.change), "Rent");
        w.f.freeze(w.plain);
        let before = records(&export(&mut w.f)).flatten().collect::<Vec<_>>();

        let address = address_of(&w.f, w.received);
        let file = lines(&[
            json!({"type": "tx", "ref": w.received.txid.to_string(), "label": "Faucet"}),
            json!({"type": "addr", "ref": address, "label": "Faucet"}),
            json!({"type": "output", "ref": w.received.to_string(), "label": "Faucet (received)"}),
        ]);
        assert_eq!(
            import(&mut w.f, &file).unwrap(),
            ImportSummary {
                labels_set: 2,
                ..ImportSummary::default()
            }
        );
        assert_eq!(label(&w.f, LabelRef::Tx(w.received.txid)), None);
        assert_eq!(
            w.f.wallet
                .tx_label(w.f.master_appkey, w.received.txid)
                .as_deref(),
            Some("Faucet")
        );
        assert_eq!(
            label(&w.f, LabelRef::Addr(address.clone())).as_deref(),
            Some("Faucet")
        );
        assert_eq!(
            label(&w.f, LabelRef::Output(w.received)).as_deref(),
            Some("Faucet (received)")
        );

        let after = records(&export(&mut w.f)).flatten().collect::<Vec<_>>();
        let changed = |record: &&Record| record.reference == address;
        assert!(
            before
                .iter()
                .filter(|record| !changed(record))
                .all(|record| after.contains(record)),
            "every other label and freeze the wallet had is still there"
        );
        assert_eq!(
            after.len(),
            before.len() + 2,
            "the payment and the coin are new, the address now labelled"
        );
    }

    /// The wallet [`SPARROW_EXPORT`] describes, freshly restored: the same key, and nothing synced
    /// yet.
    fn unsynced_sparrow_wallet() -> Fixture {
        use frostsnap_core::schnorr_fun::fun::{g, G};
        let mut f = Fixture::on_disk();
        f.master_appkey = MasterAppkey::derive_from_rootkey(g!(2 * G).normalize());
        f.wallet.list_addresses(f.master_appkey);
        f
    }

    /// A reveal the database refused moves nothing in memory either, so importing the file again
    /// reveals the address for real, and a restart still finds it handed out.
    #[test]
    fn a_retried_import_keeps_its_reveal_after_a_restart() {
        let mut f = Fixture::on_disk();
        let address = receive_address(&f, 0);
        let text = lines(&[json!({"type": "addr", "ref": address, "label": "Already handed out"})]);
        f.refuse_writes(true);
        assert!(import(&mut f, &text).is_err());
        f.refuse_writes(false);
        assert_eq!(import(&mut f, &text).unwrap().labels_set, 1);
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 1);
        f.restart();
        assert_eq!(
            label(&f, LabelRef::Addr(address)).as_deref(),
            Some("Already handed out")
        );
        assert_eq!(
            f.wallet.next_address(f.master_appkey).index,
            1,
            "a successful retry must persist the reveal, not hand address #0 out again"
        );
    }

    /// An export can name addresses past the wallet's lookahead. Each address found widens the
    /// search, so a run of labelled addresses is found to its end.
    #[test]
    fn an_import_finds_addresses_past_the_lookahead() {
        let mut f = Fixture::on_disk();
        let text = lines(
            &(0..=1000)
                .map(|i| json!({"type": "addr", "ref": receive_address(&f, i), "label": format!("Payer {i}")}))
                .collect::<Vec<_>>(),
        );
        let summary = import(&mut f, &text).unwrap();
        assert_eq!(
            summary.labels_set, 1001,
            "all exported receive addresses belong to this wallet"
        );
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 1001);
    }

    /// Sparrow writes each address's `keypath`. One that derives the address finds it however far
    /// out it is. One that doesn't is ignored, and the address is looked for as if it had none.
    #[test]
    fn a_keypath_is_trusted_only_when_it_derives_the_address() {
        let mut f = Fixture::on_disk();
        let far = receive_address(&f, 1500);
        let farther = receive_address(&f, 2700);
        let text = lines(&[
            json!({"type": "addr", "ref": far, "keypath": "/0/1500", "label": "Far"}),
            json!({"type": "addr", "ref": farther, "keypath": "/0/7", "label": "Lied about"}),
        ]);
        let summary = import(&mut f, &text).unwrap();
        assert_eq!(summary.labels_set, 1);
        assert_eq!(summary.skipped_not_in_wallet, 1);
        assert_eq!(label(&f, LabelRef::Addr(far)).as_deref(), Some("Far"));
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 1501);
    }

    /// Sparrow writes a record for every address, labelled or not, with the heights of the
    /// payments it saw. A used address is revealed whether or not it has a label, on both
    /// keychains, so a restore that hasn't synced yet never offers a used address again or
    /// spends to used change.
    #[test]
    fn a_sparrow_export_moves_past_every_used_address() {
        let mut f = unsynced_sparrow_wallet();
        import(&mut f, SPARROW_EXPORT).unwrap();
        assert_eq!(
            f.wallet.next_address(f.master_appkey).index,
            2,
            "#1 has no label but was paid"
        );
        assert!(
            f.wallet
                .tx_graph
                .index
                .is_used((f.master_appkey, BitcoinAccountKeychain::internal()), 0),
            "change #0 was paid, so no send takes it as change"
        );

        f.restart();
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 2);
    }

    /// An address with no label and no payments is just a record of an address Sparrow derived,
    /// so it reveals nothing.
    #[test]
    fn an_unused_unlabelled_address_reveals_nothing() {
        let mut f = Fixture::new();
        let text = lines(&[
            json!({"type": "addr", "ref": receive_address(&f, 3), "keypath": "/0/3", "heights": []}),
        ]);
        assert_eq!(import(&mut f, &text).unwrap(), ImportSummary::default());
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 0);
    }

    /// A label equal to what the record inherits is not stored, so the record keeps inheriting:
    /// relabelling the address later still renames its payment and coin. A label of its own that
    /// differs is cleared, so the record shows what the file says.
    #[test]
    fn a_label_inheritance_already_gives_is_not_stored() {
        let mut w = wallet();
        let address = address_of(&w.f, w.received);
        set(&mut w.f, LabelRef::Addr(address.clone()), "Acme payroll");
        set(&mut w.f, LabelRef::Output(w.received), "Kept apart");
        let text = lines(&[
            json!({"type": "tx", "ref": w.received.txid.to_string(), "label": "Acme payroll"}),
            json!({"type": "output", "ref": w.received.to_string(), "label": "Acme payroll"}),
        ]);
        assert_eq!(import(&mut w.f, &text).unwrap().labels_set, 1);
        assert_eq!(label(&w.f, LabelRef::Tx(w.received.txid)), None);
        assert_eq!(label(&w.f, LabelRef::Output(w.received)), None);

        set(&mut w.f, LabelRef::Addr(address), "Acme Corp");
        assert_eq!(
            w.f.wallet
                .tx_label(w.f.master_appkey, w.received.txid)
                .as_deref(),
            Some("Acme Corp")
        );
        assert_eq!(
            w.f.wallet
                .output_label(w.f.master_appkey, w.received)
                .as_deref(),
            Some("Acme Corp")
        );
    }

    /// BIP-329 asks that the user hear when a label was cut. A label cut on the first import and
    /// already in the wallet is still cut from the file on the second, so the second says so too.
    #[test]
    fn reimporting_a_cut_label_still_says_it_was_cut() {
        let mut w = wallet();
        let long = "x".repeat(MAX_LABEL_CHARS + 45);
        let text = lines(&[json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": long})]);
        assert_eq!(import(&mut w.f, &text).unwrap().labels_truncated, 1);
        let again = import(&mut w.f, &text).unwrap();
        assert_eq!(again.labels_set, 0);
        assert_eq!(again.labels_truncated, 1);
    }

    /// The origin Sparrow writes for a wallet built from the recovery descriptor of a backup:
    /// `frost_backup` roots it at the root key, whose fingerprint the app never learns, at
    /// /0/0/0/0.
    fn recovery_origin() -> String {
        use bdk_chain::bitcoin::bip32::{ChainCode, ChildNumber, Xpub};
        use frostsnap_core::schnorr_fun::fun::{g, G};
        let root = g!(2 * G).normalize();
        let xpub = Xpub {
            network: bitcoin::NetworkKind::Main,
            depth: 0,
            parent_fingerprint: Default::default(),
            child_number: ChildNumber::from_normal_idx(0).unwrap(),
            public_key: bitcoin::secp256k1::PublicKey::from_slice(&root.to_bytes()).unwrap(),
            chain_code: ChainCode::from([0; 32]),
        };
        format!("tr([{}/0/0/0/0])", xpub.fingerprint())
    }

    /// A Sparrow wallet built from the backup's recovery descriptor writes a different origin for
    /// the same scripts. Its file is this wallet's when one of its addresses is, and it imports.
    #[test]
    fn a_recovery_wallets_file_imports() {
        let mut f = unsynced_sparrow_wallet();
        let theirs = recovery_origin();
        assert!(!origins_match(&theirs, &origin(&f)));
        let text = lines(&[
            json!({"type": "addr", "ref": receive_address(&f, 0), "label": "Acme payroll", "origin": theirs, "keypath": "/0/0"}),
            json!({"type": "addr", "ref": receive_address(&f, 1), "origin": theirs, "keypath": "/0/1", "heights": [101]}),
        ]);
        let summary = import(&mut f, &text).unwrap();
        assert_eq!(summary.labels_set, 1);
        assert_eq!(summary.skipped_other_wallet, 0);
        assert_eq!(f.wallet.next_address(f.master_appkey).index, 2);
    }

    /// An origin is taken as this wallet's only when one of its addresses is this wallet's, so
    /// another wallet's file is still refused whole, with an origin or without one.
    #[test]
    fn another_wallets_file_with_none_of_our_addresses_is_refused() {
        let mut w = wallet();
        use frostsnap_core::schnorr_fun::fun::Point;
        let other = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let theirs = bitcoin::Address::from_script(
            &crate::bitcoin::peek_spk(
                other,
                BitcoinBip32Path::external(NormalIndex::new(0).unwrap()),
            ),
            w.f.wallet.network,
        )
        .unwrap()
        .to_string();
        set(&mut w.f, LabelRef::Tx(w.plain.txid), "Rent");
        for origin in [Some("tr([deadbeef/0/0/0/0])"), None] {
            let mut addr = json!({"type": "addr", "ref": theirs, "label": "Theirs"});
            let mut tx = json!({"type": "tx", "ref": w.plain.txid.to_string(), "label": "Theirs"});
            if let Some(origin) = origin {
                addr["origin"] = json!(origin);
                tx["origin"] = json!(origin);
            }
            match import(&mut w.f, &lines(&[addr, tx])) {
                Err(ImportError::OtherWallet) => {}
                other => panic!("expected OtherWallet for {origin:?}, got {other:?}"),
            }
        }
        assert_eq!(
            label(&w.f, LabelRef::Tx(w.plain.txid)).as_deref(),
            Some("Rent")
        );
    }

    /// Sparrow skips a record whose `origin` isn't its wallet's and applies one without
    /// (WalletLabels.java:222). With no origin on any record, a Sparrow wallet built from the
    /// app's descriptor and one built from the recovery descriptor both take every record.
    #[test]
    fn every_sparrow_wallet_of_this_key_takes_the_export() {
        let (mut f, [salary, savings, _]) = sparrow_wallet();
        set(&mut f, LabelRef::Tx(salary.txid), "Salary");
        f.freeze(savings);
        let exported = records(&export(&mut f)).flatten().collect::<Vec<_>>();
        assert!(!exported.is_empty());
        let sparrow_takes = |record: &Record, wallet: &str| {
            record
                .origin
                .as_deref()
                .is_none_or(|origin| Origin::parse(origin) == Origin::parse(wallet))
        };
        for wallet in [origin(&f), recovery_origin()] {
            assert!(exported.iter().all(|record| sparrow_takes(record, &wallet)));
        }
    }

    /// A send labels its transaction and its change alike, each with a label of its own. Its
    /// export imported again keeps both: the change's own label is kept though it equals what the
    /// change would inherit, so relabelling the send later still leaves the change alone.
    #[test]
    fn reimporting_an_export_keeps_every_label() {
        let (mut f, [_, _, change]) = sparrow_wallet();
        set(&mut f, LabelRef::Tx(change.txid), "Rent");
        set(&mut f, LabelRef::Output(change), "Rent");
        let exported = export(&mut f);
        assert_eq!(import(&mut f, &exported).unwrap(), ImportSummary::default());
        assert_eq!(label(&f, LabelRef::Output(change)).as_deref(), Some("Rent"));
    }

    /// A file with no origin and no address can still show it is another wallet's: a coin the
    /// wallet knows, in a transaction both wallets share, that isn't this wallet's. Such a file
    /// is refused whole, so it never relabels the shared transaction.
    #[test]
    fn another_wallets_send_is_known_by_its_coins() {
        let (mut f, [_, _, change]) = sparrow_wallet();
        set(&mut f, LabelRef::Tx(change.txid), "Rent");
        let theirs = OutPoint::new(change.txid, 0);
        let text = lines(&[
            json!({"type": "tx", "ref": change.txid.to_string(), "label": "Theirs"}),
            json!({"type": "output", "ref": theirs.to_string(), "label": "Theirs"}),
        ]);
        match import(&mut f, &text) {
            Err(ImportError::OtherWallet) => {}
            other => panic!("expected OtherWallet, got {other:?}"),
        }
        assert_eq!(
            label(&f, LabelRef::Tx(change.txid)).as_deref(),
            Some("Rent")
        );
    }

    /// A coin paid to an address past the lookahead is the wallet's once the file shows the
    /// address was handed out. The address is revealed before the file's coins are read, so the
    /// coin's record lands, its freeze lands, and the coin and its transaction inherit the
    /// address's label instead of keeping copies of it.
    #[test]
    fn an_address_past_the_lookahead_names_its_coins() {
        let mut f = Fixture::new();
        let near = BitcoinBip32Path::external(NormalIndex::new(0).unwrap());
        let far = BitcoinBip32Path::external(NormalIndex::new(1500).unwrap());
        let txid = f.fund_paths(&[(near, 10_000), (far, 20_000)], 100);
        let far_coin = OutPoint::new(txid, 1);
        let text = lines(&[
            json!({"type": "addr", "ref": receive_address(&f, 1500), "keypath": "/0/1500", "label": "Far payer"}),
            json!({"type": "output", "ref": far_coin.to_string(), "label": "Far payer", "spendable": false}),
            json!({"type": "tx", "ref": txid.to_string(), "label": "Far payer"}),
        ]);
        assert_eq!(
            import(&mut f, &text).unwrap(),
            ImportSummary {
                labels_set: 1,
                freezes_changed: 1,
                addresses_revealed: 1,
                ..ImportSummary::default()
            }
        );
        assert!(
            frozen(&f, far_coin),
            "the coin is the wallet's, so its freeze lands"
        );
        assert_eq!(label(&f, LabelRef::Output(far_coin)), None);
        assert_eq!(label(&f, LabelRef::Tx(txid)), None);
        assert_eq!(
            f.wallet.output_label(f.master_appkey, far_coin).as_deref(),
            Some("Far payer")
        );
    }

    /// A file can name an address at the very end of the keychain. A `keypath` that derives the
    /// address proves the address is the wallet's at any depth, so the file is still this
    /// wallet's. Revealing the address would derive every address before it, so the reveal stops
    /// well short of it, and a label lands only on an address the wallet reveals or watches,
    /// since only such an address comes back out in an export. The blind search stays bounded
    /// however the file is written.
    #[test]
    fn a_far_keypath_never_stretches_the_search() {
        use frostsnap_core::schnorr_fun::fun::Point;
        use std::{sync::mpsc, thread, time::Duration};
        const LAST: u32 = (1 << 31) - 1;
        let mut f = Fixture::new();
        let edge = receive_address(&f, LAST);
        let other = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let theirs = bitcoin::Address::from_script(
            &crate::bitcoin::peek_spk(
                other,
                BitcoinBip32Path::external(NormalIndex::new(0).unwrap()),
            ),
            f.wallet.network,
        )
        .unwrap()
        .to_string();
        let text = lines(&[
            json!({"type": "addr", "ref": receive_address(&f, 0), "label": "Near"}),
            json!({"type": "addr", "ref": edge, "keypath": format!("/0/{LAST}"), "label": "Edge"}),
            json!({"type": "addr", "ref": theirs, "label": "Theirs"}),
        ]);
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let summary = import(&mut f, &text);
            let next = f.wallet.next_address(f.master_appkey).index;
            done.send(summary.map(|summary| (summary, next)))
        });
        let (summary, next) = finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the import ends")
            .unwrap();
        assert_eq!(summary.labels_set, 1);
        assert_eq!(
            summary.skipped_not_in_wallet, 2,
            "an address too far out to reveal can't hold a label the wallet could export"
        );
        assert!(
            next < 1000,
            "the reveal stops well short of the far address"
        );
    }

    /// The change index `f`'s next send pays its change to, as `commit_send` picks it.
    fn next_change_index(f: &mut Fixture) -> u32 {
        let plan = f.plan(10_000);
        let template = f.wallet.commit_send(&plan, []).unwrap();
        template
            .outputs()
            .iter()
            .filter_map(|output| output.local_owner())
            .find(|owner| owner.bip32_path.account_keychain == BitcoinAccountKeychain::internal())
            .map(|owner| owner.bip32_path.index.to_u32())
            .unwrap()
    }

    /// A change address the file shows was handed out or paid is marked used, so the next send
    /// never pays its change there, even after a restart before a sync has seen the address's
    /// payment.
    #[test]
    fn a_send_never_takes_change_the_file_shows_was_used() {
        let mut f = unsynced_sparrow_wallet();
        import(&mut f, SPARROW_EXPORT).unwrap();
        f.restart();
        f.wallet.list_addresses(f.master_appkey);
        f.fund(5, 100_000, 100);
        assert_ne!(
            next_change_index(&mut f),
            0,
            "change #0 was paid in Sparrow"
        );
    }

    /// The export holds every address the wallet revealed, labelled or not, such as an address
    /// handed out unpaid before labels were required. A restore marks each one used, so Receive
    /// moves past it.
    #[test]
    fn a_restore_moves_past_every_address_the_wallet_handed_out() {
        let mut source = Fixture::new();
        source
            .wallet
            .mark_address_shared(source.master_appkey, 3)
            .unwrap();
        let exported = export(&mut source);

        let mut restored = Fixture::new();
        restored.master_appkey = source.master_appkey;
        restored.wallet.list_addresses(restored.master_appkey);
        let summary = import(&mut restored, &exported).unwrap();
        assert_eq!(summary.addresses_revealed, 4);
        assert_eq!(
            restored.wallet.next_address(restored.master_appkey).index,
            4
        );
    }

    /// Sparrow's `heights` leave out a payment still confirming, but the payment's `output`
    /// record, or the `input` record that spends it, names its address by `keypath`. Each such
    /// address is revealed, when the file's own record of the address shows it is the wallet's.
    #[test]
    fn a_coin_record_reveals_the_address_its_keypath_names() {
        let mut f = Fixture::new();
        let text = lines(&[
            json!({"type": "addr", "ref": receive_address(&f, 5), "keypath": "/0/5", "heights": []}),
            json!({"type": "addr", "ref": receive_address(&f, 7), "keypath": "/0/7", "heights": []}),
            json!({"type": "output", "ref": format!("{}:0", "ab".repeat(32)), "keypath": "/0/5", "height": null}),
            json!({"type": "input", "ref": format!("{}:0", "cd".repeat(32)), "keypath": "/0/7"}),
            json!({"type": "output", "ref": format!("{}:1", "ab".repeat(32)), "keypath": "/0/20"}),
        ]);
        let summary = import(&mut f, &text).unwrap();
        assert_eq!(summary.addresses_revealed, 2);
        assert_eq!(
            f.wallet.next_address(f.master_appkey).index,
            8,
            "a keypath with no record of its address in the file proves nothing"
        );
    }

    /// An import that only marks addresses used says how many, instead of saying the file
    /// changed nothing.
    #[test]
    fn an_import_that_only_reveals_counts_the_addresses() {
        let mut f = Fixture::new();
        let text = lines(
            &(0..3)
                .map(|i| json!({"type": "addr", "ref": receive_address(&f, i), "heights": [100]}))
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            import(&mut f, &text).unwrap(),
            ImportSummary {
                addresses_revealed: 3,
                ..ImportSummary::default()
            }
        );
    }

    /// In a file without origins, a `tx` record can't say which wallet it comes from when two of
    /// the app's wallets hold the transaction. Unless the file shows an address or coin of this
    /// wallet, the record is skipped and counted. A transaction only this wallet holds still
    /// takes the label.
    #[test]
    fn a_shared_transaction_from_an_unknown_wallet_is_skipped() {
        use frostsnap_core::schnorr_fun::fun::Point;
        let mut f = Fixture::new();
        let key = f.master_appkey;
        let other = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        f.wallet.list_addresses(other);
        let first = BitcoinBip32Path::external(NormalIndex::new(0).unwrap());
        let shared = f.fund_keys(&[(key, first, 10_000), (other, first, 20_000)], 100);
        let alone = f.fund(1, 30_000, 101);
        set(&mut f, LabelRef::Tx(shared), "From salary");

        let file = lines(&[
            json!({"type": "tx", "ref": shared.to_string(), "label": "To savings"}),
            json!({"type": "tx", "ref": alone.txid.to_string(), "label": "Refund"}),
        ]);
        let summary = import(&mut f, &file).unwrap();
        assert_eq!(summary.skipped_ambiguous, 1);
        assert_eq!(summary.labels_set, 1);
        assert_eq!(
            label(&f, LabelRef::Tx(shared)).as_deref(),
            Some("From salary")
        );

        let ours = lines(&[
            json!({"type": "addr", "ref": receive_address(&f, 0), "keypath": "/0/0"}),
            json!({"type": "tx", "ref": shared.to_string(), "label": "To savings"}),
        ]);
        assert_eq!(import(&mut f, &ours).unwrap().labels_set, 1);
        assert_eq!(
            label(&f, LabelRef::Tx(shared)).as_deref(),
            Some("To savings")
        );
    }

    /// Frostsnap's own export of an address far past the search cap comes back: its `keypath`
    /// derives the address, which proves the address is the wallet's at any depth.
    #[test]
    fn our_own_export_with_a_far_address_imports_after_a_restore() {
        let mut source = Fixture::new();
        let key = source.master_appkey;
        let index = SEARCH_LOOKAHEADS * source.wallet.lookahead() + 1;
        let address = receive_address(&source, index);
        source.wallet.mark_address_shared(key, index).unwrap();
        set(
            &mut source,
            LabelRef::Addr(address),
            "Invoice already handed out",
        );
        let exported = export(&mut source);

        let mut restored = Fixture::new();
        restored.master_appkey = key;
        restored.wallet.list_addresses(key);
        let result = import(&mut restored, &exported);
        assert!(
            result.is_ok(),
            "our own export is never another wallet's: {result:?}"
        );
        assert!(restored.wallet.next_address(key).index > index);
        let again = records(&export(&mut restored))
            .flatten()
            .collect::<Vec<_>>();
        assert!(
            again.iter().any(|record| record.label.is_some()),
            "the far address's label comes back out"
        );
    }

    /// A send's label is required, so an import never clears it, whether the send is still being
    /// signed or already on the network. The empty label is skipped and counted.
    #[test]
    fn an_import_never_clears_a_sends_label() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let plan = f.plan(30_000);
        let template = f.wallet.commit_send(&plan, []).unwrap();
        set(&mut f, LabelRef::Tx(template.txid()), "Rent");
        let text = lines(&[json!({"type": "tx", "ref": template.txid().to_string(), "label": ""})]);
        let summary = import_labels(
            &mut f.wallet,
            f.master_appkey,
            &text,
            &[template.to_rust_bitcoin_tx()],
        )
        .unwrap();
        assert_eq!(summary.kept_send_labels, 1);
        assert_eq!(summary.labels_set, 0);
        assert_eq!(
            label(&f, LabelRef::Tx(template.txid())).as_deref(),
            Some("Rent")
        );
    }

    /// A send's change keeps a label of its own, even when an import into an empty label store
    /// writes it with the same text as the send's. Relabelling the send later still leaves the
    /// change alone. Only a received coin can inherit its label instead of keeping a copy.
    #[test]
    fn restoring_labels_keeps_a_sends_change_independent() {
        let (mut f, [_, _, change]) = sparrow_wallet();
        set(&mut f, LabelRef::Tx(change.txid), "Rent");
        set(&mut f, LabelRef::Output(change), "Rent");
        let exported = export(&mut f);
        f.wallet
            .apply_label_mutations(vec![LabelsMutation::ForgetWallet {
                key: f.master_appkey,
            }])
            .unwrap();
        import(&mut f, &exported).unwrap();
        set(&mut f, LabelRef::Tx(change.txid), "Rent corrected");
        assert_eq!(
            f.wallet.output_label(f.master_appkey, change).as_deref(),
            Some("Rent")
        );
    }

    /// A send being signed is a send whether or not the wallet's own view holds the coins it
    /// spends: a PSBT brings its prevouts with it. An import never clears its label.
    #[test]
    fn an_import_never_clears_a_signing_sends_label_whatever_the_graph_holds() {
        let mut f = Fixture::new();
        let change = crate::bitcoin::peek_spk(
            f.master_appkey,
            BitcoinBip32Path::internal(NormalIndex::new(0).unwrap()),
        );
        let send = bitcoin::Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([0x42; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(9_000),
                script_pubkey: change,
            }],
        };
        let txid = send.compute_txid();
        set(&mut f, LabelRef::Tx(txid), "Rent");
        let text = lines(&[json!({"type": "tx", "ref": txid.to_string(), "label": ""})]);
        let summary = import_labels(
            &mut f.wallet,
            f.master_appkey,
            &text,
            std::slice::from_ref(&send),
        )
        .unwrap();
        assert_eq!(summary.kept_send_labels, 1);
        assert_eq!(label(&f, LabelRef::Tx(txid)).as_deref(), Some("Rent"));
    }
}
