//! Coin selection with an optional cap on the number of inputs.
//!
//! The cap exists because a FROST signing session draws one nonce per input from a single
//! nonce stream per device. It arrives here as a plain number; nonce accounting stays with the
//! caller.

use core::cmp::Reverse;

use bdk_coin_select::{
    metrics::LowestFee, Candidate, ChangePolicy, CoinSelector, FeeRate, InsufficientFunds, Target,
};
use tracing::{event, Level};

#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub enum SelectCoinsError {
    InsufficientFunds(InsufficientFunds),
    /// The target is reachable, but not with `max_inputs` inputs.
    InputLimitExceeded {
        max_inputs: usize,
    },
}

impl core::fmt::Display for SelectCoinsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SelectCoinsError::InsufficientFunds(e) => e.fmt(f),
            SelectCoinsError::InputLimitExceeded { max_inputs } => write!(
                f,
                "needs more than {max_inputs} coins, \
                 the most the devices' remaining nonces can sign"
            ),
        }
    }
}

impl std::error::Error for SelectCoinsError {}

/// A selector over `candidates` with the largest first: the cap is per input, so under it the
/// coins worth spending are the ones carrying the most value each.
pub fn largest_first(candidates: &[Candidate]) -> CoinSelector<'_> {
    let mut cs = CoinSelector::new(candidates);
    cs.sort_candidates_by_key(|(_, c)| Reverse(c.value));
    cs
}

/// Selects every candidate worth spending at `feerate`, or with a cap the `max_inputs` largest of
/// them: what a send max spends, and so what is available.
pub fn select_spendable(
    candidates: &[Candidate],
    feerate: FeeRate,
    max_inputs: Option<usize>,
) -> CoinSelector<'_> {
    let mut cs = largest_first(candidates);
    match max_inputs {
        None => cs.select_all_effective(feerate),
        Some(max_inputs) => {
            let largest = cs
                .candidates()
                .filter(|(_, c)| c.effective_value(feerate) > 0.0)
                .take(max_inputs)
                .map(|(i, _)| i)
                .collect::<Vec<_>>();
            for i in largest {
                cs.select(i);
            }
        }
    }
    cs
}

/// Select coins for `target` on top of what `cs` already has selected, using at most
/// `max_inputs` inputs. `cs` can be in any order.
///
/// The cap only intervenes when the natural answer exceeds it: selection is then re-run over only
/// the `max_inputs` largest candidates. Coins already selected on `cs` give way to the cap, since
/// such a coin is only ever a nicety and the transaction must be signable.
pub fn select_coins<'a>(
    cs: CoinSelector<'a>,
    target: Target,
    change_policy: ChangePolicy,
    long_term_feerate: FeeRate,
    max_inputs: Option<usize>,
) -> Result<CoinSelector<'a>, SelectCoinsError> {
    let metric = LowestFee {
        target,
        long_term_feerate,
        change_policy,
    };

    let mut natural = cs.clone();
    select_lowest_fee(&mut natural, metric, target).map_err(SelectCoinsError::InsufficientFunds)?;

    let max_inputs = match max_inputs {
        Some(max_inputs) if natural.selected_indices().len() > max_inputs => max_inputs,
        _ => return Ok(natural),
    };

    let mut capped = cs;
    for i in capped.selected_indices().clone() {
        capped.deselect(i);
    }
    capped.sort_candidates_by_key(|(_, c)| Reverse(c.value));
    let tail = capped
        .unselected_indices()
        .skip(max_inputs)
        .collect::<Vec<_>>();
    for i in tail {
        capped.ban(i);
    }
    select_lowest_fee(&mut capped, metric, target)
        .map_err(|_| SelectCoinsError::InputLimitExceeded { max_inputs })?;
    Ok(capped)
}

fn select_lowest_fee(
    cs: &mut CoinSelector<'_>,
    metric: LowestFee,
    target: Target,
) -> Result<(), InsufficientFunds> {
    match cs.run_bnb(metric, 500_000) {
        Ok(score) => {
            event!(Level::INFO, "coin selection succeeded with score: {score}");
            Ok(())
        }
        Err(_) => {
            event!(Level::ERROR, "unable to find a selection with lowest fee");
            cs.select_until_target_met(target)
        }
    }
}
