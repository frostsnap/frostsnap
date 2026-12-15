//! Why a bump can't be offered or planned, in words the app shows as they are.

use std::fmt;

/// Why a transaction can't be bumped a given way, whatever the feerate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BumpRefusal {
    /// The wallet holds no pending transaction with this txid. It never saw one, or one has
    /// replaced it.
    NotFound,
    Confirmed,
    /// An input isn't this wallet's, so this wallet can't sign a replacement alone.
    ForeignInput,
    /// No input signals BIP125 and it isn't version 3, so nodes keep the original.
    DoesNotSignal,
    /// A later transaction spends one of its outputs. Replacing it would drop that one too, so
    /// the later transaction is the one to bump.
    HasDescendants,
    /// It spends a coin the wallet can't value, or pays out more than it spends, so what it pays
    /// is unknown.
    FeeUnknown,
    /// It pays nobody outside this wallet, so there is no payment to cancel.
    NothingToCancel,
    /// It spends a coin the user froze. Signing refuses any transaction that spends a frozen
    /// coin, a replacement included.
    SpendsFrozenCoin,
    /// It pays a coin the user froze. A replacement has a new txid, so the coin and its freeze
    /// would be gone.
    PaysFrozenCoin,
    /// None of its outputs is an unspent coin of this wallet, so there is nothing for a child to
    /// spend.
    NoCoinToSpend,
    /// Every unspent coin of this wallet among its outputs is frozen, and a child would spend one.
    CoinsFrozen,
    /// Nodes allow a version 3 (BIP431) transaction at most one pending parent or pending child,
    /// and this transaction already has a linked pending transaction.
    VersionThreeLimit,
    /// It ends a chain of pending transactions as long or as large as nodes accept, so they
    /// would refuse a child.
    ChainTooLong,
}

impl fmt::Display for BumpRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BumpRefusal::NotFound => "This transaction isn't pending in this wallet anymore.",
            BumpRefusal::Confirmed => "This transaction is already confirmed.",
            BumpRefusal::ForeignInput => {
                "This transaction spends a coin from another wallet, so this wallet can't \
                 replace it alone."
            }
            BumpRefusal::DoesNotSignal => {
                "This transaction didn't signal replace-by-fee, so the network won't accept a \
                 replacement."
            }
            BumpRefusal::HasDescendants => {
                "A later transaction spends this transaction's coins, and replacing this one \
                 would cancel the later transaction too."
            }
            BumpRefusal::FeeUnknown => {
                "This wallet can't tell what fee this transaction pays, because it doesn't know \
                 every coin the transaction spends."
            }
            BumpRefusal::SpendsFrozenCoin => {
                "This transaction spends a frozen coin, so this wallet won't sign a replacement."
            }
            BumpRefusal::PaysFrozenCoin => {
                "This transaction pays a coin you froze, and a replacement would end the \
                 freeze. Unfreeze the coin on the Coins page first."
            }
            BumpRefusal::NoCoinToSpend => {
                "None of this transaction's outputs is an unspent coin of this wallet."
            }
            BumpRefusal::CoinsFrozen => {
                "Every unspent coin this transaction pays to this wallet is frozen. Unfreeze one \
                 on the Coins page to speed up the transaction."
            }
            BumpRefusal::VersionThreeLimit => {
                "This is a version 3 transaction that already has another pending transaction \
                 linked to it, and the network allows only one linked transaction."
            }
            BumpRefusal::ChainTooLong => {
                "This transaction ends a chain of pending transactions as long as the network \
                 accepts, so a transaction spending it would be refused."
            }
            BumpRefusal::NothingToCancel => {
                "This transaction only moves coins within this wallet, so there's no payment to \
                 cancel."
            }
        })
    }
}

/// Why a bump couldn't be planned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FeeBumpError {
    Refused(BumpRefusal),
    /// The rate isn't above what the transaction already pays, in sat/vB.
    FeerateTooLow {
        paying: f64,
    },
    /// The change and the wallet's confirmed coins that aren't frozen are `missing` sats short of
    /// the higher fee.
    InsufficientFunds {
        missing: u64,
    },
    /// The transaction spends more coins than the devices can sign at once.
    TooManyInputs {
        inputs: usize,
        max_inputs: usize,
    },
    /// Paying the fee needs more coins than the devices can sign at once.
    NeedsMoreInputs {
        max_inputs: usize,
    },
    /// A replacement would be `vsize` vB, over the `max_vsize` nodes allow it.
    TooLarge {
        vsize: u64,
        max_vsize: u64,
    },
    /// The `value` sats a bump moves can't pay its `fee` and leave an output above dust.
    CannotPayFee {
        value: u64,
        fee: u64,
    },
}

impl FeeBumpError {
    /// Whether a different feerate could plan what this one refused.
    pub fn rate_dependent(&self) -> bool {
        match self {
            FeeBumpError::FeerateTooLow { .. }
            | FeeBumpError::InsufficientFunds { .. }
            | FeeBumpError::NeedsMoreInputs { .. }
            | FeeBumpError::TooLarge { .. }
            | FeeBumpError::CannotPayFee { .. } => true,
            FeeBumpError::Refused(_) | FeeBumpError::TooManyInputs { .. } => false,
        }
    }
}

impl fmt::Display for FeeBumpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            FeeBumpError::Refused(refusal) => refusal.fmt(f),
            FeeBumpError::FeerateTooLow { paying } => write!(
                f,
                "This transaction already pays {paying:.1} sat/vB. Pick a higher feerate."
            ),
            FeeBumpError::InsufficientFunds { missing } => write!(
                f,
                "The change and your confirmed coins that aren't frozen are {missing} sat short \
                 of this fee. Pick a lower feerate."
            ),
            FeeBumpError::TooManyInputs { inputs, max_inputs } => write!(
                f,
                "This transaction spends {inputs} coin{}, and your devices can only sign \
                 {max_inputs} at a time right now.",
                if inputs == 1 { "" } else { "s" }
            ),
            FeeBumpError::NeedsMoreInputs { max_inputs } => write!(
                f,
                "Paying this fee needs more coins than the {max_inputs} your devices can sign at \
                 a time right now. Pick a lower feerate."
            ),
            FeeBumpError::TooLarge { vsize, max_vsize } => write!(
                f,
                "The replacement would be {vsize} vB, and the network takes this transaction \
                 only up to {max_vsize} vB. Pick a lower feerate."
            ),
            FeeBumpError::CannotPayFee { value, fee } => write!(
                f,
                "The {value} sat this moves can't pay the {fee} sat fee and leave a usable \
                 output. Pick a lower feerate."
            ),
        }
    }
}

impl std::error::Error for FeeBumpError {}

impl From<BumpRefusal> for FeeBumpError {
    fn from(refusal: BumpRefusal) -> Self {
        FeeBumpError::Refused(refusal)
    }
}
