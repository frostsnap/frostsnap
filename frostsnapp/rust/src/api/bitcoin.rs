use anyhow::Result;
use base64::prelude::*;
pub use bitcoin::Transaction as RTransaction;
pub use bitcoin::{
    psbt::Error as PsbtError, Address, Network as BitcoinNetwork, OutPoint, Psbt, ScriptBuf, TxOut,
    Txid,
};
use flutter_rust_bridge::frb; // or, for example, easy_ext's;
use frostsnap_coordinator::bitcoin::chain_sync::{
    default_backup_electrum_server, default_electrum_server, SUPPORTED_NETWORKS,
};
pub use frostsnap_coordinator::bitcoin::wallet::ConfirmationTime;
use frostsnap_coordinator::bitcoin::wallet::Transaction as WalletTransaction;
pub use frostsnap_coordinator::frostsnap_core::{self, MasterAppkey};
use frostsnap_core::bitcoin_transaction::{ScopedTo, TransactionTemplate};
use frostsnap_core::message::EncodedSignature;
pub use frostsnap_core::tweak::BitcoinBip32Path;
use frostsnap_core::tweak::Keychain;

use std::collections::HashMap;
use std::ops::Deref;
use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use super::super_wallet::TxState;
pub use frostsnap_coordinator::bitcoin::address_input::{
    AddressInput, AddressInputStatus, AddressNetwork,
};

// Teach FRB where to get `Network`
#[frb(mirror(BitcoinNetwork))]
enum _BitcoinNetwork {
    /// Mainnet Bitcoin.
    Bitcoin,
    /// Bitcoin's testnet network. (In future versions this will be combined
    /// into a single variant containing the version)
    Testnet,
    /// Bitcoin's testnet4 network. (In future versions this will be combined
    /// into a single variant containing the version)
    Testnet4,
    /// Bitcoin's signet network.
    Signet,
    /// Bitcoin's regtest network.
    Regtest,
}

#[derive(Debug, Clone)]
#[frb(type_64bit_int)]
pub struct SendToRecipient {
    pub address: Address,
    pub amount: Option<u64>,
}

pub trait BitcoinNetworkExt {
    #[frb(sync)]
    fn name(&self) -> String;

    #[frb(sync)]
    fn is_mainnet(&self) -> bool;

    #[frb(sync)]
    fn descriptor_for_key(&self, master_appkey: MasterAppkey) -> String;

    #[frb(sync)]
    fn from_string(string: String) -> Option<BitcoinNetwork>;

    #[frb(sync)]
    fn validate_destination_address(&self, uri: &str) -> Result<SendToRecipient, String>;

    #[frb(sync)]
    fn check_address_input(&self, text: String) -> AddressInput;

    #[frb(sync)]
    fn default_electrum_server(&self) -> String;

    #[frb(sync)]
    fn default_backup_electrum_server(&self) -> String;

    #[frb(ignore)]
    fn bdk_file(&self, app_dir: impl AsRef<Path>) -> PathBuf;

    #[frb(sync)]
    fn supported_networks() -> Vec<BitcoinNetwork>;
}

impl BitcoinNetworkExt for BitcoinNetwork {
    #[frb(sync)]
    fn from_string(string: String) -> Option<BitcoinNetwork> {
        BitcoinNetwork::from_str(&string).ok()
    }

    #[frb(sync)]
    fn name(&self) -> String {
        (*self).to_string()
    }

    #[frb(sync)]
    fn is_mainnet(&self) -> bool {
        bitcoin::NetworkKind::from(*self).is_mainnet()
    }

    #[frb(sync)]
    fn descriptor_for_key(&self, master_appkey: MasterAppkey) -> String {
        let descriptor = frostsnap_coordinator::bitcoin::multi_x_descriptor_for_account(
            master_appkey,
            frostsnap_core::tweak::BitcoinAccount::default(),
            (*self).into(),
        );
        descriptor.to_string()
    }

    #[frb(sync)]
    fn check_address_input(&self, text: String) -> AddressInput {
        AddressInput::parse(&text, *self)
    }

    #[frb(sync)]
    fn validate_destination_address(&self, uri: &str) -> Result<SendToRecipient, String> {
        let uri = uri.trim();

        // The scheme is case-insensitive, and QR codes often carry "BITCOIN:" because uppercase
        // packs smaller. `get` rather than a slice: the bip21 crate slices its first eight bytes
        // unchecked and panics when that cuts a multi-byte character, so never hand it one.
        let is_bip21_uri = uri
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("bitcoin:"));

        if is_bip21_uri {
            // Input with the scheme can never parse as a plain address, so a failure here is
            // the error to show. The crate's outer error only says "invalid BIP21 URI"; the
            // detail is in the inner one.
            let parsed = uri
                .parse::<bip21::Uri<bitcoin::address::NetworkUnchecked>>()
                .map_err(|e| {
                    let detail = match e {
                        bip21::de::Error::Uri(uri_err) => uri_err.to_string(),
                        bip21::de::Error::Extras(never) => match never {},
                    };
                    format!("Invalid BIP21 URI: {detail}")
                })?;
            let amount = parsed.amount.map(|amt| amt.to_sat());
            let address = parsed
                .address
                .require_network(*self)
                .map_err(|e| format!("Wrong network: {}", e))?;
            return Ok(SendToRecipient { address, amount });
        }

        let address = bitcoin::Address::from_str(uri)
            // Rust-bitcoin ParseError is generally inappropriate "legacy address base58 string"
            .map_err(|_| "Invalid address".to_string())?
            .require_network(*self)
            .map_err(|e| format!("Wrong network: {}", e))?;
        Ok(SendToRecipient {
            address,
            amount: None,
        })
    }

    #[frb(sync)]
    fn default_electrum_server(&self) -> String {
        default_electrum_server(*self).to_string()
    }

    #[frb(sync)]
    fn default_backup_electrum_server(&self) -> String {
        default_backup_electrum_server(*self).to_string()
    }

    #[frb(ignore)]
    fn bdk_file(&self, app_dir: impl AsRef<Path>) -> PathBuf {
        app_dir.as_ref().join(format!("wallet-{}.sql", self))
    }

    #[frb(sync)]
    fn supported_networks() -> Vec<BitcoinNetwork> {
        SUPPORTED_NETWORKS.into_iter().collect()
    }
}

#[derive(Debug, Clone)]
#[frb(type_64bit_int)]
pub struct Transaction {
    pub inner: RTransaction,
    pub txid: String,
    pub confirmation_time: Option<ConfirmationTime>,
    /// Confirmations computed by the wallet model for this transaction snapshot.
    pub confirmations: u32,
    pub first_seen: Option<u64>,
    pub last_seen: Option<u64>,
    pub prevouts: HashMap<bitcoin::OutPoint, bitcoin::TxOut>,
    pub is_mine: HashMap<bitcoin::ScriptBuf, BitcoinBip32Path>,
    /// Fee over the size this transaction has *signed*, in sats/vB.
    ///
    /// Supplied by whichever constructor knows it rather than derived here, because the two
    /// provenances know it differently and neither can be recovered from these fields alone.
    /// `None` means it could not be determined: an observed transaction may be missing a
    /// prevout, so the fee is unknown; one built from a template may hold an input we cannot
    /// witness, so the signed size is.
    pub feerate: Option<f64>,
}

impl Transaction {
    pub(crate) fn from_template(tx_temp: &TransactionTemplate<ScopedTo>) -> Self {
        let raw_tx = tx_temp.to_rust_bitcoin_tx();
        let txid = tx_temp.txid();
        let is_mine = tx_temp.our_spks().into_iter().collect::<HashMap<_, _>>();
        let prevouts = tx_temp
            .inputs()
            .iter()
            .map(|input| (input.outpoint(), input.txout()))
            .collect::<HashMap<bitcoin::OutPoint, bitcoin::TxOut>>();
        Self {
            inner: raw_tx,
            txid: txid.to_string(),
            confirmation_time: None,
            confirmations: 0,
            first_seen: None,
            last_seen: None,
            prevouts,
            is_mine,
            // `raw_tx` has no witnesses yet, so its own size is not the size this will be
            // broadcast at. The template knows: every input it can sign is a taproot keyspend
            // witnessed by exactly 64 bytes.
            feerate: tx_temp.feerate(),
        }
    }

    #[frb(sync)]
    pub fn raw_txid(&self) -> Txid {
        self.inner.compute_txid()
    }

    /// The same view, witnessed with the signatures that signed it.
    ///
    /// Witnessing happens here, where the template is, rather than on a built `Transaction`:
    /// `signatures_by_input_index` decides which signature belongs to which input, and a
    /// `Transaction` no longer carries a template that could answer that.
    pub(crate) fn signed_from_template(
        tx_temp: &TransactionTemplate<ScopedTo>,
        signatures: &[EncodedSignature],
    ) -> Result<Self> {
        let inner = tx_temp.to_signed_rust_bitcoin_tx(signatures)?;
        Ok(Self {
            inner,
            ..Self::from_template(tx_temp)
        })
    }

    /// The fee, from prevouts and a transaction that need not be built yet.
    ///
    /// Free-standing so a constructor can compute the feerate before there is a `Self` to ask.
    /// `None` when any input's prevout is absent, which is what makes the fee unknowable.
    fn fee_from(
        prevouts: &HashMap<bitcoin::OutPoint, bitcoin::TxOut>,
        tx: &RTransaction,
    ) -> Option<u64> {
        let inputs: u64 = tx
            .input
            .iter()
            .map(|txin| {
                prevouts
                    .get(&txin.previous_output)
                    .map(|o| o.value.to_sat())
            })
            .sum::<Option<u64>>()?;
        Some(inputs.saturating_sub(tx.output.iter().map(|o| o.value.to_sat()).sum()))
    }

    /// Computes the total value of inputs whose previous output script pubkey passes `filter`.
    /// The result is `None` if any input is missing a previous output.
    fn sum_inputs(&self, filter: impl Fn(&bitcoin::Script) -> bool) -> Option<u64> {
        let prevouts = self
            .inner
            .input
            .iter()
            .map(|txin| self.prevouts.get(&txin.previous_output))
            .collect::<Option<Vec<_>>>()?;
        Some(
            prevouts
                .into_iter()
                .filter(|prevout| filter(&prevout.script_pubkey))
                .map(|prevout| prevout.value.to_sat())
                .sum(),
        )
    }

    /// Computes the total value of inputs whose previous output script pubkey passes `filter`,
    /// skipping inputs whose previous output we don't hold.
    fn sum_known_inputs(&self, filter: impl Fn(&bitcoin::Script) -> bool) -> u64 {
        self.inner
            .input
            .iter()
            .filter_map(|txin| self.prevouts.get(&txin.previous_output))
            .filter(|prevout| filter(&prevout.script_pubkey))
            .map(|prevout| prevout.value.to_sat())
            .sum()
    }

    /// Computes the total value of outputs whose script pubkey passes `filter`.
    fn sum_outputs(&self, filter: impl Fn(&bitcoin::Script) -> bool) -> u64 {
        self.inner
            .output
            .iter()
            .filter(|txout| filter(&txout.script_pubkey))
            .map(|txout| txout.value.to_sat())
            .sum()
    }

    /// Computes the total value of inputs that spend a previous output with the given `spk`.
    ///
    /// Returns `None` if any input is missing a previous output.
    #[frb(sync, type_64bit_int)]
    pub fn sum_inputs_spending_spk(&self, spk: &bitcoin::ScriptBuf) -> Option<u64> {
        self.sum_inputs(|s| s == spk.as_script())
    }

    /// Computes the total value of outputs that send to the given script pubkey.
    #[frb(sync, type_64bit_int)]
    pub fn sum_outputs_to_spk(&self, spk: &bitcoin::ScriptBuf) -> u64 {
        self.sum_outputs(|s| s == spk.as_script())
    }

    /// Computes the net change in our owned balance: owned outputs minus owned inputs.
    ///
    /// An input whose previous output we don't hold is not ours: the wallet keeps every
    /// transaction that pays it. A chain source that never fetches a payer's coins (compact
    /// filters) leaves those unknown.
    #[frb(sync, type_64bit_int)]
    pub fn balance_delta(&self) -> i64 {
        let owned_inputs_sum: i64 = self
            .sum_known_inputs(|s| self.is_mine(s))
            .try_into()
            .expect("net spent value must convert to i64");
        let owned_outputs_sum: i64 = self
            .sum_outputs(|s| self.is_mine(s))
            .try_into()
            .expect("net created value must convert to i64");
        owned_outputs_sum.saturating_sub(owned_inputs_sum)
    }

    /// Computes the transaction fee as the difference between total input and output value.
    /// Returns `None` if any input is missing a previous output.
    #[frb(sync, type_64bit_int)]
    pub fn fee(&self) -> Option<u64> {
        Self::fee_from(&self.prevouts, &self.inner)
    }

    #[frb(sync, type_64bit_int)]
    pub fn timestamp(&self) -> Option<u64> {
        self.confirmation_time
            .as_ref()
            .map(|t| t.time)
            .or(self.first_seen)
            // Rows persisted before bdk tracked `first_seen` have none, and a `None` here reads
            // as "never broadcast".
            .or(self.last_seen)
    }

    fn is_mine(&self, spk: &bitcoin::Script) -> bool {
        self.is_mine.contains_key(spk)
    }

    #[frb(sync)]
    pub fn recipients(&self) -> Vec<TxOutInfo> {
        self.inner
            .output
            .iter()
            .zip(0_u32..)
            .map(|(txout, vout)| {
                let owner = self.is_mine.get(&txout.script_pubkey);
                TxOutInfo {
                    vout,
                    amount: txout.value.to_sat(),
                    script_pubkey: txout.script_pubkey.clone(),
                    is_mine: owner.is_some(),
                    derivation_index: owner
                        .filter(|path| path.account_keychain.keychain == Keychain::External)
                        .map(|path| path.index.to_u32()),
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
#[frb(type_64bit_int)]
pub struct TxOutInfo {
    pub vout: u32,
    pub amount: u64,
    pub script_pubkey: bitcoin::ScriptBuf,
    pub is_mine: bool,
    /// The receive index; `None` for change, which the user never handed out.
    pub derivation_index: Option<u32>,
}

impl TxOutInfo {
    #[frb(sync)]
    pub fn address(&self, network: BitcoinNetwork) -> Option<bitcoin::Address> {
        bitcoin::Address::from_script(&self.script_pubkey, network).ok()
    }
}

#[frb(mirror(OutPoint), unignore)]
pub struct _OutPoint {
    /// The referenced transaction's txid.
    pub txid: Txid,
    /// The index of the referenced output in its transaction's vout.
    pub vout: u32,
}

#[frb(mirror(ConfirmationTime, unignore))]
pub struct _ConfirmationTime {
    pub height: u32,
    pub time: u64,
}

impl From<Vec<WalletTransaction>> for TxState {
    fn from(txs: Vec<WalletTransaction>) -> Self {
        let txs = txs
            .into_iter()
            .map(From::from)
            .collect::<Vec<Transaction>>();

        let mut balance = 0_i64;
        let mut untrusted_pending_balance = 0_i64;

        for tx in &txs {
            let net_spent: i64 = tx
                .sum_known_inputs(|s| tx.is_mine(s))
                .try_into()
                .expect("spent value must fit into i64");
            let net_created: i64 = tx
                .sum_outputs(|s| tx.is_mine(s))
                .try_into()
                .expect("created value must fit into i64");
            if net_spent == 0 && tx.confirmation_time.is_none() {
                untrusted_pending_balance += net_created;
            } else {
                balance += net_created;
                balance -= net_spent;
            }
        }

        // Workaround as we are too lazy to exclude spends from unconfirmed as
        // `untrusted_pending_balance`.
        if balance < 0 {
            untrusted_pending_balance += balance;
            balance = 0;
        }

        Self {
            balance,
            untrusted_pending_balance,
            txs,
        }
    }
}

impl From<WalletTransaction> for Transaction {
    fn from(value: WalletTransaction) -> Self {
        let inner: RTransaction = (value.inner).deref().clone();
        // In the canonical graph means broadcast or seen on chain, so `inner` carries real
        // witnesses and its own size is the signed size.
        let feerate =
            Self::fee_from(&value.prevouts, &inner).map(|fee| fee as f64 / inner.vsize() as f64);
        Self {
            inner,
            txid: value.txid.to_string(),
            confirmation_time: value.confirmation_time,
            confirmations: value.confirmations,
            first_seen: value.first_seen,
            last_seen: value.last_seen,
            prevouts: value.prevouts,
            is_mine: value.is_mine,
            feerate,
        }
    }
}

#[frb(mirror(Address), opaque)]
pub struct _Address {}

#[frb(mirror(AddressInput), non_opaque)]
pub struct _AddressInput {
    pub status: AddressInputStatus,
    pub bad_chars: Vec<u32>,
}

#[frb(mirror(AddressInputStatus), non_opaque)]
pub enum _AddressInputStatus {
    Empty,
    Valid(Address),
    NotTaproot,
    WrongNetwork { address_network: AddressNetwork },
    InvalidCharacters,
    MixedCase,
    WrongLength,
    BadChecksum,
    NotAnAddress,
}

#[frb(mirror(AddressNetwork))]
pub enum _AddressNetwork {
    Mainnet,
    Testnet,
    Regtest,
}

pub trait AddressExt {
    #[frb(sync)]
    fn spk(&self) -> ScriptBuf;

    #[frb(sync, type_64bit_int)]
    fn bip21_uri(&self, amount: Option<u64>, label: Option<String>) -> String;

    #[frb(sync)]
    fn from_string(s: &str, network: &BitcoinNetwork) -> Option<Address>;
}

#[frb(external)]
impl Address {
    #[frb(sync)]
    pub fn to_string(&self) -> String {}
}

impl AddressExt for bitcoin::Address {
    #[frb(sync)]
    fn spk(&self) -> ScriptBuf {
        self.script_pubkey()
    }

    #[frb(sync, type_64bit_int)]
    fn bip21_uri(&self, amount: Option<u64>, label: Option<String>) -> String {
        let mut uri = bip21::Uri::new(self.clone());

        if let Some(sats) = amount {
            uri.amount = Some(bitcoin::Amount::from_sat(sats));
        }

        if let Some(label_str) = label {
            uri.label = Some(label_str.into());
        }

        uri.to_string()
    }

    #[frb(sync)]
    fn from_string(s: &str, network: &BitcoinNetwork) -> Option<Self> {
        Address::from_str(s).ok()?.require_network(*network).ok()
    }
}

#[frb(external)]
impl Psbt {
    #[frb(sync)]
    pub fn serialize(&self) -> Vec<u8> {}
}

/// Parses a file the user picked in the file picker: a binary PSBT, or the Base64 text
/// form that Bitcoin Core and other wallets export.
///
/// The encoding is decided by its first bytes, not by trial-decoding the whole input: a
/// file that is not a PSBT at all is rejected on a magic-byte compare, whatever its size.
#[frb(sync)]
pub fn parse_imported_psbt(bytes: &[u8]) -> std::result::Result<Psbt, PsbtError> {
    if bytes.starts_with(b"psbt\xff") {
        return Psbt::deserialize(bytes);
    }

    // A file saved by Notepad starts with a UTF-8 BOM, which `trim_ascii` does not remove;
    // one saved by `base64` or `openssl base64` is wrapped at 64 or 76 columns, so the
    // embedded newlines are stripped before decoding.
    let text = bytes
        .strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(bytes)
        .trim_ascii_start();
    if text.starts_with(b"cHNidP") {
        let compact: Vec<u8> = text
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        if let Ok(decoded) = BASE64_STANDARD.decode(&compact) {
            return Psbt::deserialize(&decoded);
        }
    }

    Psbt::deserialize(bytes)
}

#[frb(external)]
impl PsbtError {
    #[frb(sync)]
    pub fn to_string(&self) -> String {}
}

#[frb(sync)]
pub fn compute_txid_of_psbt(psbt: &Psbt) -> Txid {
    psbt.unsigned_tx.compute_txid()
}

#[frb(sync)]
pub fn txid_hex_string(txid: &Txid) -> String {
    txid.to_string()
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::api::signer_selection::{SignerRefusal, SignerSelection};
    use crate::api::signing::UnsignedTx;
    use crate::coordinator::{SignerDevice, Signers};
    use bitcoin::{
        bip32::ChildNumber, hashes::Hash, psbt, Amount, OutPoint, ScriptBuf, TxOut, Txid,
    };
    use frostsnap_core::DeviceId;
    use frostsnap_core::{
        bitcoin_transaction::{LocalSpk, PushInput},
        schnorr_fun::fun::{g, marker::*, Scalar, G},
        tweak::{AppTweak, AppTweakKind, BitcoinBip32Path, NormalIndex},
    };

    fn idx(n: u32) -> NormalIndex {
        NormalIndex::new(n).expect("test index is in range")
    }

    fn key() -> MasterAppkey {
        MasterAppkey::derive_from_rootkey(g!(2 * G).normalize())
    }

    fn signature(tag: u8) -> EncodedSignature {
        let mut bytes = [1u8; 64];
        bytes[0] = tag;
        EncodedSignature(bytes)
    }

    fn outpoint(vout: u32) -> OutPoint {
        OutPoint {
            txid: Txid::from_byte_array([9u8; 32]),
            vout,
        }
    }

    /// Ours in, two payments to the SAME foreign address, then an OP_RETURN — three things
    /// the old `Vec<(String, u64)>` could not represent: a key it shared, a script with no
    /// address form, and a value it had to pre-render.
    fn template_with_a_duplicate_payee_and_a_data_output() -> TransactionTemplate {
        let key = key();
        let path = BitcoinBip32Path::external(idx(0));
        let owner = LocalSpk {
            master_appkey: key,
            bip32_path: path,
        };
        let mut template = TransactionTemplate::new();
        let ours = TxOut {
            value: Amount::from_sat(300_000),
            script_pubkey: owner.spk(),
        };
        template
            .push_owned_input(PushInput::spend_outpoint(&ours, outpoint(0)), owner)
            .unwrap();

        let payee = ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xdd; 32][..]].concat());
        template.push_foreign_output(TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: payee.clone(),
        });
        template.push_foreign_output(TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: payee,
        });
        template.push_foreign_output(TxOut {
            value: Amount::from_sat(0),
            script_pubkey: ScriptBuf::from_bytes(vec![0x6a, 0x04, 0xde, 0xad, 0xbe, 0xef]),
        });
        template
    }

    /// The app half of the panic: `effect` unwrapped an address for every foreign output, so a
    /// data output crashed the review screen.
    #[test]
    fn effect_reports_a_data_output_instead_of_panicking_on_it() {
        let unsigned = UnsignedTx::new(template_with_a_duplicate_payee_and_a_data_output(), key())
            .expect("the template spends an input of ours");
        let effect = unsigned.effect().unwrap();
        let data_output = effect.foreign_outputs.last().unwrap();

        assert!(
            data_output.address(BitcoinNetwork::Bitcoin).is_none(),
            "no address form, reported as absent rather than unwrapped"
        );
        assert_eq!(data_output.amount, 0);
    }

    /// Keyed by script, two payments to one address became one row and the review screen
    /// understated what was leaving.
    #[test]
    fn two_payments_to_one_address_stay_two_rows() {
        let unsigned = UnsignedTx::new(template_with_a_duplicate_payee_and_a_data_output(), key())
            .expect("the template spends an input of ours");
        let effect = unsigned.effect().unwrap();

        assert_eq!(effect.foreign_outputs.len(), 3);
        assert_eq!(
            effect.foreign_outputs[0].script_pubkey, effect.foreign_outputs[1].script_pubkey,
            "same payee"
        );
        assert_eq!(
            (
                effect.foreign_outputs[0].amount,
                effect.foreign_outputs[1].amount
            ),
            (100_000, 50_000),
            "both amounts survive, where merging showed one row of 150_000"
        );
    }

    /// `owned` of our inputs after one foreign one, which must not count towards any nonce need.
    fn psbt_with_owned_inputs(owned: u32) -> Psbt {
        let foreign = psbt::Input {
            witness_utxo: Some(TxOut {
                value: Amount::from_sat(100_000),
                script_pubkey: ScriptBuf::from_bytes(
                    [&[0x51u8, 0x20][..], &[0xaa; 32][..]].concat(),
                ),
            }),
            ..Default::default()
        };
        let ours = (0..owned).map(|i| {
            let path = BitcoinBip32Path::external(idx(i));
            let internal_key = AppTweak::Bitcoin(path)
                .derive_xonly_key(&key().to_xpub())
                .into();
            let fingerprint = key().derive_appkey(AppTweakKind::Bitcoin).fingerprint();
            let derivation = path
                .path_segments_from_bitcoin_appkey()
                .map(|i| ChildNumber::from_normal_idx(i).unwrap())
                .collect();
            let owner = LocalSpk {
                master_appkey: key(),
                bip32_path: path,
            };
            psbt::Input {
                witness_utxo: Some(TxOut {
                    value: Amount::from_sat(100_000),
                    script_pubkey: owner.spk(),
                }),
                tap_internal_key: Some(internal_key),
                tap_key_origins: [(internal_key, (vec![], (fingerprint, derivation)))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }
        });
        let inputs = std::iter::once(foreign).chain(ours).collect::<Vec<_>>();
        let unsigned_tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: (0..inputs.len())
                .map(|i| bitcoin::TxIn {
                    previous_output: outpoint(i as u32),
                    ..Default::default()
                })
                .collect(),
            output: vec![],
        };
        Psbt {
            unsigned_tx,
            version: 0,
            xpub: Default::default(),
            proprietary: Default::default(),
            unknown: Default::default(),
            inputs,
            outputs: vec![],
        }
    }

    #[test]
    fn a_psbt_with_more_owned_inputs_than_a_device_has_nonces_greys_it_out() {
        let device = DeviceId([1; 33]);
        let mut selection = SignerSelection::new(Signers {
            threshold: 1,
            devices: vec![SignerDevice {
                id: device,
                name: None,
                share_index: Scalar::<Public, Zero>::from(1u32).non_zero().unwrap(),
                nonces: 2,
            }],
        });
        selection.select(device).unwrap();

        UnsignedTx::from_psbt(&psbt_with_owned_inputs(2), key(), &mut selection).unwrap();
        assert_eq!(selection.selected(), vec![device]);

        UnsignedTx::from_psbt(&psbt_with_owned_inputs(3), key(), &mut selection).unwrap();
        assert!(selection.selected().is_empty());
        assert_eq!(
            selection.rows()[0].refusal,
            Some(SignerRefusal::TooFewNonces {
                available: 2,
                needed: 3
            })
        );
    }

    /// One input, ours — so the signed size is fully knowable and the rate is `Some`.
    fn single_owned_input_template() -> TransactionTemplate {
        let key = key();
        let path = BitcoinBip32Path::external(idx(0));
        let owner = LocalSpk {
            master_appkey: key,
            bip32_path: path,
        };
        let mut template = TransactionTemplate::new();
        let ours = TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: owner.spk(),
        };
        template
            .push_owned_input(PushInput::spend_outpoint(&ours, outpoint(0)), owner)
            .unwrap();
        template.push_foreign_output(TxOut {
            value: Amount::from_sat(90_000),
            script_pubkey: ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xcc; 32][..]].concat()),
        });
        template
    }

    /// Input 0 is foreign, input 1 is ours — so we cannot weigh a witness for every input and
    /// the rate is `None`.
    fn template_with_a_foreign_input_first() -> TransactionTemplate {
        let key = key();
        let path = BitcoinBip32Path::external(idx(0));
        let mut template = TransactionTemplate::new();

        let foreign = TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xaa; 32][..]].concat()),
        };
        template.push_foreign_input(PushInput::spend_outpoint(&foreign, outpoint(0)));

        let ours = TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: LocalSpk {
                master_appkey: key,
                bip32_path: path,
            }
            .spk(),
        };
        template
            .push_owned_input(
                PushInput::spend_outpoint(&ours, outpoint(1)),
                LocalSpk {
                    master_appkey: key,
                    bip32_path: path,
                },
            )
            .unwrap();
        template.push_foreign_output(TxOut {
            value: Amount::from_sat(150_000),
            script_pubkey: ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xbb; 32][..]].concat()),
        });
        template
    }

    /// Witnessing at construction must place signatures the same way the template does —
    /// placing them here instead is how four copies of that loop drifted apart.
    ///
    /// There is no longer a test that a wallet-read transaction refuses to be signed: it has
    /// no `with_signatures` to call, so the compiler states it and a runtime assertion would
    /// only be able to restate it more weakly.
    #[test]
    fn signing_at_construction_agrees_with_the_template_it_delegates_to() {
        let template = template_with_a_foreign_input_first();
        let scoped = template.as_seen_by(key());

        for signatures in [vec![], vec![signature(7)], vec![signature(1), signature(2)]] {
            assert_eq!(
                Transaction::signed_from_template(&scoped, &signatures)
                    .ok()
                    .map(|tx| tx.inner),
                scoped.to_signed_rust_bitcoin_tx(&signatures).ok(),
                "construction must not have its own idea of where a signature goes"
            );
        }
    }

    /// Broadcasting later was dead: the screen for a finished session read its signatures off
    /// the live signing stream, which that screen never subscribes to, so it always asked for
    /// a transaction witnessed with none — and the strict count check refused, every time.
    ///
    /// The empty list is the failure, and this pins that it is a failure rather than a no-op:
    /// master's positional `zip` silently returned the already-witnessed transaction instead.
    #[test]
    fn signing_with_no_signatures_is_refused_rather_than_silently_empty() {
        let scoped = single_owned_input_template().as_seen_by(key());

        assert!(
            Transaction::signed_from_template(&scoped, &[]).is_err(),
            "no signatures cannot mean a broadcastable transaction"
        );
        assert!(
            Transaction::signed_from_template(&scoped, &[signature(1)]).is_ok(),
            "and the same call with what the session produced succeeds — the signatures were \
             never far away, the screen was asking the wrong object for them"
        );
    }

    /// A PSBT can leave us inputs we do not own. Signing ours still leaves those witnessless,
    /// because the template has nowhere to put anyone else's signature, so the result is a
    /// transaction the network rejects. Offering to broadcast it is the failure this guards.
    #[test]
    fn a_transaction_with_an_input_that_is_not_ours_cannot_be_broadcast_by_us() {
        let ours_only = single_owned_input_template().as_seen_by(key());
        let partly_theirs = template_with_a_foreign_input_first().as_seen_by(key());

        assert!(ours_only.owns_every_input());
        assert!(!partly_theirs.owns_every_input());

        assert!(
            partly_theirs.has_any_inputs_to_sign(),
            "we can still contribute — which is why `has_any_inputs_to_sign` cannot be the \
             guard: it answers a different question"
        );

        let signed = Transaction::signed_from_template(&partly_theirs, &[signature(7)]).unwrap();
        assert!(
            signed.inner.input[0].witness.is_empty(),
            "and this is what would be broadcast: an input nobody has signed"
        );
    }

    /// The bug this whole line of work started from: `with_signatures` used to `zip` the
    /// signature list against every input, so a foreign input at position 0 took the signature
    /// produced for our input at position 1 — and the result was broadcastable-looking and
    /// invalid. Signatures come back per *owned* input, in owned order, so only the template
    /// can say where each belongs.
    #[test]
    fn a_signature_lands_on_our_input_and_not_the_foreign_one() {
        let scoped = template_with_a_foreign_input_first().as_seen_by(key());
        assert!(
            scoped.inputs()[0].owner().local_owner().is_none(),
            "input 0 is the foreign one: the ordering that made zip wrong"
        );

        let tx = Transaction::signed_from_template(&scoped, &[signature(7)]).unwrap();

        assert!(
            tx.inner.input[0].witness.is_empty(),
            "the foreign input keeps no witness of ours"
        );
        assert!(
            !tx.inner.input[1].witness.is_empty(),
            "our input is the one that gets signed"
        );
    }

    /// A template-built transaction has no witnesses yet, so its own size is not the size it
    /// will be broadcast at. Deriving the rate from it inflated the number on precisely the
    /// screen a user reads while deciding whether to sign.
    #[test]
    fn feerate_is_over_the_signed_size_not_the_unsigned_one() {
        let scoped = single_owned_input_template().as_seen_by(key());
        let tx = Transaction::from_template(&scoped);

        let unsigned_rate = tx.fee().unwrap() as f64 / tx.inner.vsize() as f64;

        assert_eq!(tx.feerate, scoped.feerate());
        assert!(
            tx.feerate.unwrap() < unsigned_rate,
            "witnessing can only make it bigger, so the honest rate is below the empty-witness \
             one ({:?} vs {unsigned_rate})",
            tx.feerate
        );
    }

    /// The two constructors are one rule, not two answers: a Schnorr signature is exactly the
    /// 64 bytes the template weighs with, so witnessing cannot move the rate.
    #[test]
    fn witnessing_does_not_change_the_feerate() {
        let scoped = single_owned_input_template().as_seen_by(key());
        let unsigned = Transaction::from_template(&scoped);
        let signed = Transaction::signed_from_template(&scoped, &[signature(1)]).unwrap();

        assert_eq!(signed.feerate, unsigned.feerate);
        assert_eq!(
            signed.feerate.unwrap(),
            signed.fee().unwrap() as f64 / signed.inner.vsize() as f64,
            "now that it is witnessed, its own size agrees with the template's"
        );
    }

    /// The old `details()` built this from the wallet index, which only knows scripts it has
    /// already derived — so an owned output past the lookahead was shown as a stranger's.
    fn recipients_with_an_owned_output_at(path: BitcoinBip32Path) -> Vec<TxOutInfo> {
        let key = key();
        let owner = LocalSpk {
            master_appkey: key,
            bip32_path: path,
        };
        let mut template = template_with_a_foreign_input_first();
        template
            .push_owned_output_checked(
                &TxOut {
                    value: Amount::from_sat(40_000),
                    script_pubkey: owner.spk(),
                },
                owner,
            )
            .unwrap();
        Transaction::from_template(&template.as_seen_by(key)).recipients()
    }

    #[test]
    fn recipients_marks_an_owned_output_past_any_lookahead_as_ours() {
        let recipients =
            recipients_with_an_owned_output_at(BitcoinBip32Path::external(idx(400_000)));

        let ours = recipients.last().unwrap();
        assert!(ours.is_mine, "an owned output is ours at any depth");
        assert_eq!(ours.derivation_index, Some(400_000));
        assert!(!recipients[0].is_mine, "the foreign output is not ours");
    }

    /// "Received at #3" for change #3 names a receive address the user may have handed out,
    /// which is a different script.
    #[test]
    fn a_change_output_is_ours_but_has_no_receive_index() {
        let recipients = recipients_with_an_owned_output_at(BitcoinBip32Path::internal(idx(3)));

        let change = recipients.last().unwrap();
        assert!(change.is_mine);
        assert_eq!(change.derivation_index, None);
    }

    fn pending(first_seen: Option<u64>, last_seen: Option<u64>) -> WalletTransaction {
        let tx = Transaction::from_template(&single_owned_input_template().as_seen_by(key()));
        WalletTransaction {
            txid: tx.raw_txid(),
            inner: std::sync::Arc::new(tx.inner),
            confirmation_time: None,
            confirmations: 0,
            first_seen,
            last_seen,
            prevouts: tx.prevouts,
            is_mine: tx.is_mine,
        }
    }

    #[test]
    fn a_pending_transaction_keeps_its_time_when_seen_again() {
        let seen_once = Transaction::from(pending(Some(1_000), Some(1_000)));
        let seen_again = Transaction::from(pending(Some(1_000), Some(2_000)));

        assert_eq!(seen_once.timestamp(), Some(1_000));
        assert_eq!(seen_again.timestamp(), Some(1_000));
    }

    #[test]
    fn a_pending_transaction_without_first_seen_still_has_a_time() {
        let legacy = Transaction::from(pending(None, Some(2_000)));

        assert_eq!(legacy.timestamp(), Some(2_000));
    }

    /// The old `details()` looked prevouts up in the wallet's graph, which does not contain a
    /// PSBT's foreign inputs. `fee_from` returns `None` if any is missing, so fee and
    /// feerate disappeared from the review screen for exactly those transactions.
    #[test]
    fn fee_survives_an_input_the_wallet_has_never_seen() {
        let tx =
            Transaction::from_template(&template_with_a_foreign_input_first().as_seen_by(key()));

        assert_eq!(tx.prevouts.len(), 2, "both inputs, foreign one included");
        assert_eq!(tx.fee(), Some(50_000));
        assert_eq!(
            tx.feerate, None,
            "the fee is knowable but the signed size is not: we cannot weigh a witness for an \
             input that is not ours. `is_some()` here is what let an inflated rate stand."
        );
    }

    /// A real PSBT produced by Bitcoin Core's `walletcreatefundedpsbt`.
    const CORE_SELFSEND_PSBT: &[u8] =
        include_bytes!("../../../../frostsnap_coordinator/tests/fixtures/core_selfsend.psbt");

    fn wrap_at(column: usize, encoded: &str) -> String {
        encoded
            .as_bytes()
            .chunks(column)
            .map(|chunk| core::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn parse_imported_psbt_accepts_binary_psbt() {
        assert!(parse_imported_psbt(CORE_SELFSEND_PSBT).is_ok());
    }

    #[test]
    fn parse_imported_psbt_accepts_base64_psbt() {
        let encoded = BASE64_STANDARD.encode(CORE_SELFSEND_PSBT);
        let parsed = parse_imported_psbt(encoded.as_bytes()).expect("base64 form parses");
        let binary = parse_imported_psbt(CORE_SELFSEND_PSBT).unwrap();
        assert_eq!(
            parsed.unsigned_tx.compute_txid(),
            binary.unsigned_tx.compute_txid(),
            "the same PSBT, whichever encoding it arrived in"
        );
    }

    /// `base64 tx.psbt` wraps at 76 columns and `openssl base64` at 64; the standard
    /// decoder rejects the embedded newlines, so they must be stripped first.
    #[test]
    fn parse_imported_psbt_accepts_line_wrapped_base64() {
        let encoded = BASE64_STANDARD.encode(CORE_SELFSEND_PSBT);
        for column in [64, 76] {
            let wrapped = wrap_at(column, &encoded);
            assert!(
                parse_imported_psbt(wrapped.as_bytes()).is_ok(),
                "base64 wrapped at {column} columns parses"
            );
        }
    }

    /// A file saved by Notepad: a leading UTF-8 BOM and CRLF line endings.
    #[test]
    fn parse_imported_psbt_accepts_a_notepad_saved_file() {
        let encoded = BASE64_STANDARD.encode(CORE_SELFSEND_PSBT);
        let notepad = format!(
            "\u{FEFF}{}\r\n",
            wrap_at(76, &encoded).replace('\n', "\r\n")
        );
        assert!(parse_imported_psbt(notepad.as_bytes()).is_ok());
    }

    /// A wrong pick in the file picker must fail on a magic-byte compare, not decode.
    #[test]
    fn parse_imported_psbt_rejects_a_file_that_is_not_a_psbt() {
        assert!(parse_imported_psbt(b"not a PSBT").is_err());
        assert!(parse_imported_psbt(&[0xFFu8; 1024]).is_err());
    }

    // The BIP173 test vector: the address of private key 1, so nobody's funds.
    const TESTNET_ADDR: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

    /// A "bitcoin:" URI can never parse as a plain address, so falling back to that path
    /// used to hide every URI problem behind "Invalid address".
    #[test]
    fn a_bip21_uri_with_an_unknown_required_param_names_it() {
        let uri = format!("bitcoin:{TESTNET_ADDR}?req-somethingnew=1");
        let err = BitcoinNetwork::Signet
            .validate_destination_address(&uri)
            .unwrap_err();
        assert!(err.contains("req-somethingnew"), "got: {err}");
    }

    #[test]
    fn a_bip21_uri_with_a_bad_amount_says_so() {
        let uri = format!("bitcoin:{TESTNET_ADDR}?amount=lots");
        let err = BitcoinNetwork::Signet
            .validate_destination_address(&uri)
            .unwrap_err();
        assert!(err.to_lowercase().contains("amount"), "got: {err}");
    }

    /// The bip21 crate panics when its eighth byte falls inside a multi-byte character.
    /// Pasted text can contain one (here a ratio colon), so it must come back as an error.
    #[test]
    fn a_multi_byte_character_across_the_scheme_boundary_is_an_error_not_a_panic() {
        assert!(BitcoinNetwork::Signet
            .validate_destination_address("bitcoin\u{2236}x")
            .is_err());
    }

    /// Some chain sources do not supply coins for previous outputs.
    /// These transactions still have an interpretable net balance.
    #[test]
    fn balance_delta_ignores_inputs_with_unknown_prevouts() {
        let ours = ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xaa; 32][..]].concat());
        let inner = RTransaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: outpoint(0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(70_000),
                script_pubkey: ours.clone(),
            }],
        };
        let tx = Transaction {
            txid: inner.compute_txid().to_string(),
            inner,
            confirmation_time: None,
            confirmations: 0,
            first_seen: None,
            last_seen: None,
            prevouts: HashMap::new(),
            is_mine: HashMap::from([(ours, BitcoinBip32Path::external(idx(0)))]),
            feerate: None,
        };
        assert_eq!(tx.balance_delta(), 70_000);
    }

    /// Spending our coin alongside a coin whose parent the chain source never fetched still
    /// takes our coin out of the balance.
    #[test]
    fn balance_subtracts_our_inputs_beside_unknown_prevouts() {
        let ours = ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xaa; 32][..]].concat());
        let theirs = ScriptBuf::from_bytes([&[0x51u8, 0x20][..], &[0xbb; 32][..]].concat());
        let wallet_tx =
            |inner: RTransaction, prevouts: HashMap<OutPoint, TxOut>| WalletTransaction {
                txid: inner.compute_txid(),
                inner: std::sync::Arc::new(inner),
                confirmation_time: Some(ConfirmationTime { height: 1, time: 0 }),
                confirmations: 1,
                first_seen: None,
                last_seen: None,
                prevouts,
                is_mine: HashMap::from([(ours.clone(), BitcoinBip32Path::external(idx(0)))]),
            };
        let funding_out = TxOut {
            value: Amount::from_sat(100_000),
            script_pubkey: ours.clone(),
        };
        let funding = RTransaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: outpoint(0),
                ..Default::default()
            }],
            output: vec![funding_out.clone()],
        };
        let our_coin = OutPoint {
            txid: funding.compute_txid(),
            vout: 0,
        };
        let spend = RTransaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![
                bitcoin::TxIn {
                    previous_output: our_coin,
                    ..Default::default()
                },
                bitcoin::TxIn {
                    previous_output: outpoint(1),
                    ..Default::default()
                },
            ],
            output: vec![
                TxOut {
                    value: Amount::from_sat(30_000),
                    script_pubkey: ours.clone(),
                },
                TxOut {
                    value: Amount::from_sat(150_000),
                    script_pubkey: theirs,
                },
            ],
        };
        let state = TxState::from(vec![
            wallet_tx(funding, HashMap::new()),
            wallet_tx(spend, HashMap::from([(our_coin, funding_out)])),
        ]);
        assert_eq!(state.balance, 30_000);
        assert_eq!(state.untrusted_pending_balance, 0);
    }
}
