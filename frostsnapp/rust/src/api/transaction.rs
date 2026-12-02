use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use bitcoin::Address;
use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::coin_select::SelectCoinsError;
use frostsnap_coordinator::bitcoin::send::SendRequest;
use frostsnap_core::{AccessStructureId, MasterAppkey};

use crate::api::bitcoin::BitcoinNetworkExt;
use crate::api::broadcast::Broadcast;
use crate::api::send::SendPlan;
use crate::frb_generated::RustAutoOpaque;
use frostsnapp_macros::broadcast_handle;

use super::{
    coordinator::{AccessStructure, FrostKey},
    super_wallet::SuperWallet,
};

#[derive(Default, Clone, Copy, PartialEq)]
pub enum ConfirmationTarget {
    Low,
    #[default]
    Medium,
    High,
    /// Custom feerate.
    Custom(f32),
}

impl ConfirmationTarget {
    #[frb(sync)]
    pub fn feerate(self, estimates: Option<ConfirmationEstimates>) -> Option<f32> {
        Some(match self {
            ConfirmationTarget::Low => estimates?.low,
            ConfirmationTarget::Medium => estimates?.medium,
            ConfirmationTarget::High => estimates?.high,
            ConfirmationTarget::Custom(feerate) => feerate,
        })
    }

    #[frb(sync)]
    pub fn is_low(&self) -> bool {
        matches!(self, Self::Low)
    }

    #[frb(sync)]
    pub fn is_medium(&self) -> bool {
        matches!(self, Self::Medium)
    }

    #[frb(sync)]
    pub fn is_high(&self) -> bool {
        matches!(self, Self::High)
    }

    #[frb(sync)]
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }
}

#[derive(Clone, Copy, PartialEq)]
#[frb(type_64bit_int)]
pub struct ConfirmationEstimates {
    /// Unix timestamp of last refresh.
    pub last_refresh: u64,
    /// 1 confirmation.
    pub low: f32,
    /// 2 confirmations.
    pub medium: f32,
    /// 3 confirmations.
    pub high: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[frb(type_64bit_int)]
pub enum AmountType {
    /// Send all.
    SendMax,
    /// Value in satoshis.
    Value(u64),
}

impl AmountType {
    #[frb(sync, type_64bit_int)]
    pub fn from_value(value: u64) -> Self {
        Self::Value(value)
    }

    #[frb(sync, type_64bit_int)]
    pub fn value(&self) -> Option<u64> {
        match self {
            Self::SendMax => None,
            Self::Value(v) => Some(*v),
        }
    }

    #[frb(sync)]
    pub fn is_send_max(&self) -> bool {
        matches!(self, Self::SendMax)
    }
}

#[derive(Clone, Default)]
pub struct Recipient {
    pub address: Option<Address>,
    pub amount: Option<AmountType>,
}

impl Recipient {
    #[frb(sync)]
    pub fn new(address: Option<Address>, amount: Option<AmountType>) -> Self {
        Self { address, amount }
    }
}

pub(crate) struct BuildTxInner {
    /// Confirmation estimates.
    pub(crate) confirmation_estimates: Option<ConfirmationEstimates>,
    /// Feerate in sats/vb.
    pub(crate) confirmation_target: ConfirmationTarget,
    /// Recipients to send to and amounts.
    pub(crate) recipients: Vec<Recipient>,
    /// The selected access structure.
    pub(crate) access_id: Option<AccessStructureId>,
}

impl BuildTxInner {
    fn get_or_create_recipient(&mut self, recipient: u32) -> &mut Recipient {
        let i: usize = recipient.try_into().expect("recipient index too large");
        while self.recipients.len() <= i {
            self.recipients.push(Recipient::default());
        }
        self.recipients.get_mut(i).expect("must exist")
    }

    /// Send max takes what the other recipients leave, so at most one recipient has it. Returns
    /// whether the form changed.
    fn set_send_max(&mut self, recipient: u32) -> bool {
        let mut changed = false;
        for (i, r) in self.recipients.iter_mut().enumerate() {
            if i != recipient as usize && r.amount == Some(AmountType::SendMax) {
                r.amount = None;
                changed = true;
            }
        }
        let r = self.get_or_create_recipient(recipient);
        if r.amount != Some(AmountType::SendMax) {
            r.amount = Some(AmountType::SendMax);
            changed = true;
        }
        changed
    }

    /// Whether `recipient` was send max before toggling, or `None` when there is no such
    /// recipient.
    fn toggle_send_max(&mut self, recipient: u32, fallback_amount: Option<u64>) -> Option<bool> {
        let r = self.recipients.get_mut(recipient as usize)?;
        let was_send_max = r.amount == Some(AmountType::SendMax);
        if was_send_max {
            r.amount = fallback_amount.map(AmountType::Value);
        } else {
            self.set_send_max(recipient);
        }
        Some(was_send_max)
    }

    /// Returns `None` if confirmation target is set to low/medium/high but we don't have confirmation estimates.
    fn feerate(&self) -> Option<f32> {
        self.confirmation_target
            .feerate(self.confirmation_estimates)
    }

    /// Returns `None` if no feerate is specified.
    fn available_amount(
        &self,
        super_wallet: &SuperWallet,
        master_appkey: MasterAppkey,
        recipient: u32,
        max_inputs: Option<u32>,
    ) -> Option<u64> {
        Some(
            super_wallet.calculate_available(
                master_appkey,
                self.recipients
                    .iter()
                    .skip(recipient.saturating_sub(1) as usize)
                    .filter_map(|r| r.address.clone())
                    .map(RustAutoOpaque::new)
                    .collect(),
                self.feerate()?,
                max_inputs,
            ),
        )
    }
}

broadcast_handle! { pub struct UnitBcast(pub Broadcast<()>); }

pub struct BuildTxState {
    pub(crate) super_wallet: SuperWallet,
    pub(crate) frost_key: FrostKey,
    pub(crate) broadcast: Broadcast<()>,
    pub(crate) is_refreshing: Arc<AtomicBool>,
    pub(crate) inner: Arc<RwLock<BuildTxInner>>,
}

impl BuildTxState {
    #[frb(sync)]
    pub fn changes(&self) -> UnitBcast {
        UnitBcast::new(self.broadcast.clone())
    }

    #[frb(sync)]
    pub fn master_appkey(&self) -> MasterAppkey {
        self.frost_key.master_appkey()
    }

    #[frb(sync)]
    pub fn confirmation_estimates(&self) -> Option<ConfirmationEstimates> {
        self.inner.read().unwrap().confirmation_estimates
    }

    #[frb(sync)]
    pub fn is_refreshing_confirmation_estimates(&self) -> bool {
        use std::sync::atomic::Ordering;

        self.is_refreshing.load(Ordering::Relaxed)
    }

    /// Refresh confirmation estimates.
    ///
    /// Returns `None` if a previous refresh request has not completed yet.
    pub fn refresh_confirmation_estimates(&self) -> anyhow::Result<Option<ConfirmationEstimates>> {
        use std::sync::atomic::Ordering;

        if self
            .is_refreshing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Ok(None);
        }
        self._trigger_changed();

        let estimates = self._refresh_confirmation_estimates()?;

        self.is_refreshing.store(false, Ordering::Release);
        self._trigger_changed();

        Ok(Some(estimates))
    }

    fn _refresh_confirmation_estimates(&self) -> anyhow::Result<ConfirmationEstimates> {
        let estimates = self.super_wallet.estimate_fee(vec![3, 2, 1])?;
        let confirmation_estimates = ConfirmationEstimates {
            last_refresh: std::time::UNIX_EPOCH.elapsed()?.as_secs(),
            low: estimates[0].1 as _,
            medium: estimates[1].1 as _,
            high: estimates[2].1 as _,
        };
        let mut inner = self.inner.write().unwrap();
        if inner.confirmation_estimates != Some(confirmation_estimates) {
            inner.confirmation_estimates = Some(confirmation_estimates);
        }
        Ok(confirmation_estimates)
    }

    #[frb(sync)]
    pub fn confirmation_blocks_of_feerate(&self) -> Option<u32> {
        let inner = self.inner.read().unwrap();
        match inner.confirmation_target {
            ConfirmationTarget::Low => return Some(3),
            ConfirmationTarget::Medium => return Some(2),
            ConfirmationTarget::High => return Some(1),
            ConfirmationTarget::Custom(feerate) => {
                let targets = inner.confirmation_estimates?;
                if feerate <= targets.high {
                    return Some(1);
                }
                if feerate <= targets.medium {
                    return Some(2);
                }
                if feerate <= targets.low {
                    return Some(3);
                }
                return None;
            }
        };
    }

    /// Remaining amount that is available for recipient, no more than a transaction of
    /// `max_inputs` inputs can spend.
    ///
    /// Returns `None` if no feerate is specified.
    #[frb(sync)]
    pub fn available_amount(&self, recipient: u32, max_inputs: u32) -> Option<u64> {
        let inner = self.inner.read().unwrap();
        inner.available_amount(
            &self.super_wallet,
            self.frost_key.master_appkey(),
            recipient,
            Some(max_inputs),
        )
    }

    /// What [`Self::available_amount`] would be if signing nonces were plentiful.
    #[frb(sync)]
    pub fn available_amount_ignoring_nonces(&self, recipient: u32) -> Option<u64> {
        let inner = self.inner.read().unwrap();
        inner.available_amount(
            &self.super_wallet,
            self.frost_key.master_appkey(),
            recipient,
            None,
        )
    }

    #[frb(sync)]
    pub fn access_structures(&self) -> Vec<AccessStructure> {
        self.frost_key.access_structures()
    }

    #[frb(sync)]
    pub fn access_struct(&self) -> Option<AccessStructure> {
        let inner = self.inner.read().unwrap();
        let access_id = inner.access_id?;
        self.frost_key.get_access_structure(access_id)
    }

    #[frb(sync)]
    pub fn access_id(&self) -> Option<AccessStructureId> {
        self.inner.read().unwrap().access_id
    }

    #[frb(sync)]
    pub fn set_access_id(&self, access_id: &AccessStructureId) {
        let mut inner = self.inner.write().unwrap();
        if inner.access_id.as_ref() != Some(access_id) {
            inner.access_id = Some(*access_id);
            self._trigger_changed();
        }
    }

    #[frb(sync)]
    pub fn recipient_count(&self) -> u64 {
        let inner = self.inner.read().unwrap();
        inner.recipients.len() as u64
    }

    #[frb(sync)]
    pub fn recipient(&self, recipient: u32) -> Option<Recipient> {
        let inner = self.inner.read().unwrap();
        inner.recipients.get(recipient as usize).cloned()
    }

    /// Determines the target feerate.
    ///
    /// If confirmation target is not `Custom`, this value uses the `ConfirmationEstimates` to
    /// determine the feerate.
    #[frb(sync)]
    pub fn feerate(&self) -> Option<f32> {
        let inner = self.inner.read().unwrap();
        inner
            .confirmation_target
            .feerate(inner.confirmation_estimates)
    }

    #[frb(sync)]
    pub fn confirmation_target(&self) -> ConfirmationTarget {
        let inner = self.inner.read().unwrap();
        inner.confirmation_target
    }

    #[frb(sync)]
    pub fn set_confirmation_target(&self, target: ConfirmationTarget) {
        let mut inner = self.inner.write().unwrap();
        if inner.confirmation_target != target {
            inner.confirmation_target = target;
            self._trigger_changed();
        }
    }

    /// Coin-select the form into a [`SendPlan`] — the moment the amount is confirmed. The plan
    /// is a pure value the flow holds and interrogates; nothing about the wallet changes until
    /// it is passed back through `SuperWallet::commit_send`.
    #[frb(sync)]
    pub fn try_finish(&self, max_inputs: u32) -> Result<SendPlan, TryFinishTxError> {
        let (request, feerate) = {
            let inner = self.inner.read().unwrap();
            let feerate = inner.feerate().ok_or(TryFinishTxError::MissingFeerate)?;
            let recipients = inner
                .recipients
                .iter()
                .filter_map(|r| Some((r.address.clone()?, r.amount?.value())))
                .collect::<Vec<_>>();
            if recipients.len() != inner.recipients.len() {
                return Err(TryFinishTxError::IncompleteRecipientValues);
            }
            let mut request = SendRequest::default();
            for (address, value) in recipients {
                match value {
                    Some(value) => request.recipients.push((address, value)),
                    None => {
                        let previous = request.drain.replace(address);
                        debug_assert!(
                            previous.is_none(),
                            "set_send_max keeps the form to one send-max recipient"
                        );
                    }
                }
            }
            (request, feerate)
        };
        let plan = self
            .super_wallet
            .inner
            .lock()
            .unwrap()
            .plan_send(
                self.frost_key.master_appkey(),
                request,
                feerate,
                Some(max_inputs as usize),
            )
            .map_err(|e| match e.downcast_ref::<SelectCoinsError>() {
                Some(SelectCoinsError::InputLimitExceeded { .. }) => {
                    TryFinishTxError::NonceLimitExceeded
                }
                _ => TryFinishTxError::InsufficientBalance,
            })?;
        Ok(SendPlan(plan))
    }

    /// Sets only the address. Returns the URI's amount, if it carried one, for the amount field to
    /// take up: the field is the one writer of the recipient's amount.
    #[frb(sync, type_64bit_int)]
    pub fn set_recipient_with_uri(&self, recipient: u32, uri: &str) -> Result<Option<u64>, String> {
        let info = self
            .super_wallet
            .network
            .validate_destination_address(uri)?;

        let mut inner = self.inner.write().unwrap();
        let r = inner.get_or_create_recipient(recipient);
        if r.address.as_ref() != Some(&info.address) {
            r.address = Some(info.address);
            self._trigger_changed();
        }

        Ok(info.amount)
    }

    #[frb(sync)]
    pub fn remove_recipient(&self, recipient: u32) -> bool {
        let i: usize = recipient
            .try_into()
            .expect("recipient index must fit into usize");
        let mut inner = self.inner.write().unwrap();
        if inner.recipients.len() <= i {
            false
        } else {
            inner.recipients.remove(i);
            self._trigger_changed();
            true
        }
    }

    #[frb(sync)]
    pub fn set_address(&self, recipient: u32, address: &Address) {
        let mut inner = self.inner.write().unwrap();
        let r = inner.get_or_create_recipient(recipient);
        if r.address.as_ref() != Some(address) {
            r.address = Some(address.clone());
            self._trigger_changed();
        }
    }

    #[frb(sync)]
    pub fn clear_address(&self, recipient: u64) {
        let i: usize = recipient
            .try_into()
            .expect("recipient index must fit in usize");
        let mut inner = self.inner.write().unwrap();
        let addr_opt = inner.recipients.get_mut(i).map(|r| &mut r.address);
        if let Some(addr) = addr_opt {
            if addr.is_some() {
                *addr = None;
                self._trigger_changed();
            }
        }
    }

    #[frb(sync)]
    pub fn set_amount(&self, recipient: u32, amount: u64) {
        let mut inner = self.inner.write().unwrap();
        let r = inner.get_or_create_recipient(recipient);
        if r.amount != Some(AmountType::Value(amount)) {
            r.amount = Some(AmountType::Value(amount));
            self._trigger_changed();
        }
    }

    #[frb(sync)]
    pub fn set_send_max(&self, recipient: u32) {
        if self.inner.write().unwrap().set_send_max(recipient) {
            self._trigger_changed();
        }
    }

    #[frb(sync)]
    pub fn clear_amount(&self, recipient: u32) {
        let mut inner = self.inner.write().unwrap();
        if let Some(r) = inner.recipients.get_mut(recipient as usize) {
            if r.amount.is_some() {
                r.amount = None;
                self._trigger_changed();
            }
        }
    }

    /// Only returns `Some` if the amount is valid and a recipient address is provided.
    #[frb(sync)]
    pub fn amount(&self, recipient: u32, max_inputs: u32) -> Result<u64, AmountError> {
        let available = self
            .available_amount(recipient, max_inputs)
            .ok_or(AmountError::UnspecifiedFeerate)?;
        // A wallet whose devices can't sign anything still has a balance to measure a typed amount
        // against.
        if available == 0
            && self
                .available_amount_ignoring_nonces(recipient)
                .unwrap_or(0)
                == 0
        {
            // TODO: Have amount below dust error.
            return Err(AmountError::NoAmountAvailable);
        }

        let r = self.recipient(recipient);

        let amount = match r
            .as_ref()
            .and_then(|r| r.amount)
            .ok_or(AmountError::UnspecifiedAmount)?
        {
            AmountType::SendMax => available,
            AmountType::Value(target) => {
                if target > available {
                    return Err(AmountError::TargetExceedsAvailable { target, available });
                }
                target
            }
        };

        let addr = r
            .and_then(|r| r.address.clone())
            .ok_or(AmountError::UnspecifiedAddress)?;

        let min_non_dust = addr.script_pubkey().minimal_non_dust().to_sat();
        if amount < min_non_dust {
            return Err(AmountError::AmountBelowDust { min_non_dust });
        }

        Ok(amount)
    }

    #[frb(sync)]
    pub fn is_send_max(&self, recipient: u32) -> bool {
        let inner = self.inner.read().unwrap();
        inner
            .recipients
            .get(recipient as usize)
            .map_or(false, |r| match r.amount {
                None => false,
                Some(t) => t.is_send_max(),
            })
    }

    #[frb(sync)]
    pub fn toggle_send_max(&self, recipient: u32, fallback_amount: Option<u64>) -> bool {
        let toggled = self
            .inner
            .write()
            .unwrap()
            .toggle_send_max(recipient, fallback_amount);
        if toggled.is_some() {
            self._trigger_changed();
        }
        toggled.unwrap_or(false)
    }

    fn _trigger_changed(&self) {
        self.broadcast.add(&());
    }
}

#[derive(Debug)]
pub enum AmountError {
    UnspecifiedFeerate,
    UnspecifiedAmount,
    UnspecifiedAddress,
    NoAmountAvailable,
    AmountBelowDust { min_non_dust: u64 },
    TargetExceedsAvailable { target: u64, available: u64 },
}

#[derive(Debug)]
pub enum TryFinishTxError {
    /// Occurs when feerate target set to low/medium/high, however, we do not have feerate estimates.
    MissingFeerate,
    IncompleteRecipientValues,
    InsufficientBalance,
    /// The balance covers the amount but no threshold of devices has the nonces to sign the
    /// inputs it takes.
    NonceLimitExceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmountDenomination {
    Bitcoin,
    Satoshi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseAmountError {
    TooPrecise,
    TooLarge,
    Invalid,
}

#[frb(sync)]
pub fn parse_amount(text: &str, denomination: AmountDenomination) -> Result<u64, ParseAmountError> {
    use bitcoin::amount::{Denomination, ParseAmountError as E};
    let denomination = match denomination {
        AmountDenomination::Bitcoin => Denomination::Bitcoin,
        AmountDenomination::Satoshi => Denomination::Satoshi,
    };
    let amount = bitcoin::Amount::from_str_in(text, denomination).map_err(|e| match e {
        E::TooPrecise(_) => ParseAmountError::TooPrecise,
        E::OutOfRange(e) if e.is_above_max() => ParseAmountError::TooLarge,
        E::InputTooLarge(_) => ParseAmountError::TooLarge,
        _ => ParseAmountError::Invalid,
    })?;
    // Also keeps the result inside Dart's int, which the bridge would otherwise saturate.
    if amount > bitcoin::Amount::MAX_MONEY {
        return Err(ParseAmountError::TooLarge);
    }
    Ok(amount.to_sat())
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_core::coordinator::{CompleteKey, CoordFrostKey};
    use frostsnap_core::schnorr_fun::fun::{g, G};
    use frostsnap_core::{device::KeyPurpose, SymmetricKey};

    // The BIP173 test vector: the address of private key 1, so nobody's funds.
    const TESTNET_ADDR: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

    fn build_tx_state() -> (
        BuildTxState,
        frostsnap_coordinator::bitcoin::chain_sync::ConnectionHandler,
    ) {
        let network = bitcoin::Network::Signet;
        let (super_wallet, handler) = SuperWallet::in_memory(network);
        let rootkey = g!(2 * G).normalize();
        let master_appkey = MasterAppkey::derive_from_rootkey(rootkey);
        let frost_key = FrostKey(CoordFrostKey {
            key_id: master_appkey.key_id(),
            complete_key: CompleteKey {
                master_appkey,
                encrypted_rootkey: frostsnap_core::Ciphertext::encrypt(
                    SymmetricKey([0; 32]),
                    &rootkey,
                    &mut rand::thread_rng(),
                ),
                access_structures: Default::default(),
            },
            key_name: "test".into(),
            purpose: KeyPurpose::Bitcoin(network),
        });
        let state = BuildTxState {
            super_wallet,
            frost_key,
            broadcast: Broadcast::default(),
            is_refreshing: Arc::new(AtomicBool::new(false)),
            inner: Arc::new(RwLock::new(BuildTxInner {
                confirmation_estimates: None,
                confirmation_target: ConfirmationTarget::default(),
                recipients: Vec::new(),
                access_id: None,
            })),
        };
        (state, handler)
    }

    #[test]
    fn a_uri_sets_only_the_address_and_hands_back_its_amount() {
        let (state, _handler) = build_tx_state();
        state.set_amount(0, 5_000);

        let uri_amount = state
            .set_recipient_with_uri(0, &format!("bitcoin:{TESTNET_ADDR}?amount=0.0001"))
            .unwrap();

        assert_eq!(uri_amount, Some(10_000));
        let recipient = state.recipient(0).unwrap();
        assert_eq!(recipient.address.unwrap().to_string(), TESTNET_ADDR);
        assert!(recipient.amount == Some(AmountType::Value(5_000)));
    }

    fn form(recipients: usize) -> BuildTxInner {
        BuildTxInner {
            confirmation_estimates: None,
            confirmation_target: ConfirmationTarget::default(),
            recipients: vec![Recipient::default(); recipients],
            access_id: None,
        }
    }

    #[test]
    fn send_max_moves_rather_than_spreads() {
        let mut inner = form(2);
        inner.set_send_max(0);
        assert_eq!(inner.toggle_send_max(1, None), Some(false));
        assert!(inner.recipients[0].amount.is_none());
        assert!(inner.recipients[1].amount == Some(AmountType::SendMax));
    }

    fn btc(text: &str) -> Result<u64, ParseAmountError> {
        parse_amount(text, AmountDenomination::Bitcoin)
    }

    fn sat(text: &str) -> Result<u64, ParseAmountError> {
        parse_amount(text, AmountDenomination::Satoshi)
    }

    #[test]
    fn bitcoin_amounts() {
        assert_eq!(btc("0.00000001"), Ok(1));
        assert_eq!(btc("0.0000001"), Ok(10));
        assert_eq!(btc("1.5"), Ok(150_000_000));
        assert_eq!(btc("1."), Ok(100_000_000));
        assert_eq!(btc(".5"), Ok(50_000_000));
        assert_eq!(btc("."), Ok(0));
    }

    #[test]
    fn sub_satoshi_bitcoin_amounts_are_too_precise() {
        assert_eq!(btc("0.000000001"), Err(ParseAmountError::TooPrecise));
        assert_eq!(btc("0.000000019"), Err(ParseAmountError::TooPrecise));
        assert_eq!(btc("0.00000012345"), Err(ParseAmountError::TooPrecise));
    }

    #[test]
    fn satoshi_amounts() {
        assert_eq!(sat("123"), Ok(123));
        assert_eq!(sat("1.5"), Err(ParseAmountError::TooPrecise));
    }

    #[test]
    fn too_large_amounts() {
        assert_eq!(btc("21000000"), Ok(2_100_000_000_000_000));
        assert_eq!(btc("21000000.00000001"), Err(ParseAmountError::TooLarge));
        assert_eq!(sat("2100000000000000"), Ok(2_100_000_000_000_000));
        assert_eq!(sat("2100000000000001"), Err(ParseAmountError::TooLarge));
        assert_eq!(sat("9223372036854775808"), Err(ParseAmountError::TooLarge));
        assert_eq!(sat("18446744073709551616"), Err(ParseAmountError::TooLarge));
        assert_eq!(
            btc("184467440737.09551616"),
            Err(ParseAmountError::TooLarge)
        );
    }

    #[test]
    fn malformed_amounts_are_invalid() {
        for text in ["", "abc", "1,5", "-1", " 1"] {
            assert_eq!(btc(text), Err(ParseAmountError::Invalid), "{text:?}");
            assert_eq!(sat(text), Err(ParseAmountError::Invalid), "{text:?}");
        }
    }
}
