//! Building a spend, as the two stages with different rights over the wallet: planning may only
//! read, committing is the single place a change address comes from. The boundary value
//! [`SendPlan`] is a finished coin selection that has reserved nothing, so a caller can plan (and
//! re-plan) as often as it likes — a fee display bound to a plan cannot move the wallet's
//! keychain indices.

use super::coin_select::{self, SelectCoinsError};
use super::coins::bip32_path;
use super::wallet::{CoordSuperWallet, KeychainId};
use anyhow::{anyhow, Result};
use bdk_chain::{
    bitcoin::{self, Amount, OutPoint, TxOut},
    indexer::keychain_txout,
};
use bdk_coin_select::{
    Candidate, ChangePolicy, CoinSelector, Drain, DrainWeights, FeeRate, InsufficientFunds, Target,
    TargetFee, TargetOutputs, TR_DUST_RELAY_MIN_VALUE, TR_KEYSPEND_TXIN_WEIGHT, TXOUT_BASE_WEIGHT,
};
use frostsnap_core::{
    bitcoin_transaction::{LocalSpk, PushInput, TransactionTemplate},
    tweak::{BitcoinAccountKeychain, BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// A coin a restore with this scan window cannot reach gets force-spent by every automatic plan.
/// From last used index p a restore derives p+1..=p+window and stalls where no history appears; 20
/// is BIP44's gap limit, the strictest convention in common use, and defending it covers every
/// wider window too (bdk's default 25 included) — whatever a 20-window crawl reaches, a wider
/// one reaches a fortiori. It must stay below the wallet's own lookahead — a coin past a bigger
/// gap never enters the UTXO set, so there is nothing to force.
const RISKY_GAP: u32 = 20;

/// Which coins a send may spend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CoinChoice {
    /// The wallet chooses: the lowest-fee selection from every coin the user has not frozen, plus
    /// any coin a restore would miss (see [`RISKY_GAP`]).
    #[default]
    Automatic,
    /// The user chose: the send spends exactly these coins, every one of them and nothing else, as
    /// Bitcoin Core's and Sparrow's coin control do. Choosing is about which coins a transaction
    /// links on-chain, so the wallet neither drops a coin the user named nor adds one they left
    /// out — not even a gap-stranded coin it would otherwise rescue, and not to fit an input cap.
    /// A set, so no coin can be named twice.
    Manual(BTreeSet<OutPoint>),
}

/// A finished coin selection that has reserved nothing.
///
/// Each selected input is pinned as the keychain outpoint it came from — derivation path and
/// outpoint, its immutable identity, plus the value it carried when selected; only its
/// spendability can change. Every input is a taproot keyspend of weight
/// [`TR_KEYSPEND_TXIN_WEIGHT`], and the change output is a value without an address. The plan
/// carries the outputs it was selected FOR and the fee the selection fixed, so the fee it reports
/// is the fee the committed transaction pays. Only [`CoordSuperWallet::commit_send`] turns it into
/// something the wallet is committed to.
#[derive(Debug)]
pub struct SendPlan {
    master_appkey: MasterAppkey,
    selected: Vec<(BitcoinBip32Path, OutPoint, u64)>,
    recipients: Vec<TxOut>,
    change_value: Option<u64>,
    fee: u64,
}

impl SendPlan {
    /// The only way to make a plan, so what a plan means is checked once here instead of trusted
    /// at each site that reads one: the inputs it pins pay for the outputs it carries and the fee
    /// it reports, exactly.
    ///
    /// The check has teeth because the two sides come from different places. A planner derives the
    /// fee from its coin selector's own running total, while `selected` is the input set the plan
    /// will actually be committed with — so this is where the two are made to agree, and a
    /// selection that drifted from the set it priced cannot become a plan.
    fn new(
        master_appkey: MasterAppkey,
        selected: Vec<(BitcoinBip32Path, OutPoint, u64)>,
        recipients: Vec<TxOut>,
        change_value: Option<u64>,
        fee: u64,
    ) -> Result<Self> {
        let inputs: u64 = selected.iter().map(|&(_, _, value)| value).sum();
        let outputs: u64 = recipients.iter().map(|txo| txo.value.to_sat()).sum::<u64>()
            + change_value.unwrap_or(0);
        let spent = outputs
            .checked_add(fee)
            .ok_or_else(|| anyhow!("plan outputs plus fee overflow"))?;
        if inputs != spent {
            return Err(anyhow!(
                "plan does not balance: {inputs} sats of inputs against {outputs} of outputs \
                 and a {fee} sat fee"
            ));
        }
        Ok(Self {
            master_appkey,
            selected,
            recipients,
            change_value,
            fee,
        })
    }

    pub fn master_appkey(&self) -> MasterAppkey {
        self.master_appkey
    }

    pub fn change_value(&self) -> Option<u64> {
        self.change_value
    }

    pub fn fee(&self) -> u64 {
        self.fee
    }

    pub fn input_count(&self) -> usize {
        self.selected.len()
    }

    /// The total value the plan spends: the sum of the inputs it pins, as they stood when
    /// selected. Not a wallet lookup, so it is what the committed transaction consumes even if the
    /// wallet's view moves after planning.
    pub fn input_total(&self) -> u64 {
        self.selected.iter().map(|&(_, _, value)| value).sum()
    }

    /// The coins this plan spends, in selection order.
    pub fn selected_outpoints(&self) -> impl Iterator<Item = OutPoint> + '_ {
        self.selected.iter().map(|&(_, outpoint, _)| outpoint)
    }

    /// What this plan pays recipient `index`, the value the committed transaction carries.
    ///
    /// For send max this is the maximum as the selection fixed it, not as the wallet reports it
    /// now: a deposit landing after planning does not raise it. A display that re-asks the
    /// wallet "what is the max?" shows a number this plan does not pay.
    pub fn recipient_value(&self, index: usize) -> Option<u64> {
        self.recipients.get(index).map(|txo| txo.value.to_sat())
    }
}

/// Why a consolidation cannot be planned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConsolidateError {
    /// Fewer coins are held than the consolidation needs, whatever the feerate.
    TooFewCoins { held: usize },
    /// Enough coins are held, but fewer than the consolidation needs are worth more than the
    /// `input_cost` sats each costs to spend at `feerate`.
    TooFewWorthMoving {
        held: usize,
        worth_moving: usize,
        input_cost: u64,
        feerate: f32,
    },
    /// The devices can sign fewer inputs than merging needs.
    InputLimitTooLow { max_inputs: usize },
    /// What the coins hold cannot pay the fee and still leave an output above dust.
    CannotPayFee { coins: usize, sum: u64, fee: u64 },
}

impl ConsolidateError {
    /// Whether a different feerate could plan what this one refused.
    pub fn rate_dependent(&self) -> bool {
        match self {
            ConsolidateError::TooFewWorthMoving { .. } | ConsolidateError::CannotPayFee { .. } => {
                true
            }
            ConsolidateError::TooFewCoins { .. } | ConsolidateError::InputLimitTooLow { .. } => {
                false
            }
        }
    }
}

impl core::fmt::Display for ConsolidateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            ConsolidateError::TooFewCoins { held: 0 } => {
                write!(f, "There are no coins to consolidate.")
            }
            ConsolidateError::TooFewCoins { .. } => write!(
                f,
                "There is only one coin, and merging one coin only pays a fee."
            ),
            ConsolidateError::TooFewWorthMoving {
                held,
                worth_moving,
                input_cost,
                feerate,
            } => {
                let cost = format!(
                    "the ~{} sat it costs to spend at {feerate} sat/vB",
                    group_digits(input_cost)
                );
                match (held, worth_moving) {
                    (1, 0) => write!(
                        f,
                        "The coin isn't worth more than {cost}. Pick a lower feerate."
                    ),
                    (_, 0) => write!(
                        f,
                        "None of the {held} coins is worth more than {cost}. Pick a lower feerate."
                    ),
                    _ => write!(
                        f,
                        "Only {worth_moving} of the {held} coins is worth more than {cost}, and \
                         merging one coin only pays a fee. Pick a lower feerate."
                    ),
                }
            }
            ConsolidateError::InputLimitTooLow { max_inputs } => write!(
                f,
                "Your devices can only sign {max_inputs} input at a time right now, and merging \
                 needs at least 2."
            ),
            ConsolidateError::CannotPayFee { coins, sum, fee } => write!(
                f,
                "The {coins} coin(s) hold {} sat, not enough to pay the {} sat fee and leave a \
                 usable output.",
                group_digits(sum),
                group_digits(fee)
            ),
        }
    }
}

impl std::error::Error for ConsolidateError {}

/// Why the coins a caller named cannot go into a plan.
///
/// Typed rather than a message because a caller that let the user pick coins has to tell this
/// apart from a balance that falls short: here the choice itself needs fixing, and which coin is
/// what the user needs to hear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnspendableCoin {
    /// No coin was named. Spending nothing is not a send, and reading it as "let the wallet
    /// choose" would spend coins nobody chose.
    NoneChosen,
    /// Not an unspent coin of this key: spent since the caller listed it, or never this key's.
    NotHeld(OutPoint),
    /// Frozen by the user, and not spent until they unfreeze it.
    Frozen(OutPoint),
}

impl fmt::Display for UnspendableCoin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoneChosen => write!(f, "no coins were chosen to spend"),
            Self::NotHeld(outpoint) => {
                write!(f, "{outpoint} is not an unspent coin of this wallet")
            }
            Self::Frozen(outpoint) => write!(
                f,
                "{outpoint} is frozen, and a frozen coin is not spent until it is unfrozen"
            ),
        }
    }
}

impl std::error::Error for UnspendableCoin {}

fn input_candidate(value: u64) -> Candidate {
    Candidate {
        input_count: 1,
        value,
        weight: TR_KEYSPEND_TXIN_WEIGHT,
        is_segwit: true,
    }
}

fn worth_moving(value: u64, rate: FeeRate) -> bool {
    input_candidate(value).effective_value(rate) > 0.0
}

/// A selector with every one of `candidates` selected: what a manual choice spends.
fn select_all(candidates: &[Candidate]) -> CoinSelector<'_> {
    let mut cs = CoinSelector::new(candidates);
    cs.select_all();
    cs
}

pub(super) fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    grouped
}

/// What a send pays, and from which coins.
#[derive(Clone, Debug, Default)]
pub struct SendRequest {
    /// Fixed amounts. May be empty when there is a drain.
    pub recipients: Vec<(bitcoin::Address, u64)>,
    /// Send max: everything left after `recipients` and the fee goes here, with no change back to
    /// the wallet.
    pub drain: Option<bitcoin::Address>,
    /// The coins the send may spend.
    pub coins: CoinChoice,
}

/// A coin as a plan pins it: derivation path, outpoint, and the value it carries.
type PlannedCoin = (BitcoinBip32Path, OutPoint, u64);

impl CoordSuperWallet {
    /// Coin-select for a send. Reads the wallet and reserves nothing, so a display path may call
    /// this freely; only [`commit_send`](Self::commit_send) consumes the result.
    ///
    /// With `max_inputs` the plan spends at most that many coins, failing with
    /// [`SelectCoinsError::InputLimitExceeded`] when that can't reach the amount.
    ///
    /// Which coins the send may draw on is `request.coins`. A manual choice is spent whole: send
    /// max is the named coins' total less the fee for spending all of them, and a choice of more
    /// coins than `max_inputs` fails with the same input-limit error rather than being trimmed. A
    /// manual choice naming a coin that cannot be spent fails with an [`UnspendableCoin`], so the
    /// caller can tell a choice that needs fixing from a balance that falls short.
    pub fn plan_send(
        &mut self,
        master_appkey: MasterAppkey,
        request: SendRequest,
        feerate: f32,
        max_inputs: Option<usize>,
    ) -> Result<SendPlan> {
        self.lazily_initialize_key(master_appkey);
        let (pool, stranded) = self.coin_pool(master_appkey, &request.coins, max_inputs)?;
        let manual = matches!(request.coins, CoinChoice::Manual(_));
        let candidates = pool
            .iter()
            .map(|&(_, _, value)| input_candidate(value))
            .collect::<Vec<_>>();

        let feerate = FeeRate::from_sat_per_vb(feerate);
        let mut target_outputs = request
            .recipients
            .into_iter()
            .map(|(address, value)| TxOut {
                value: Amount::from_sat(value),
                script_pubkey: address.script_pubkey(),
            })
            .collect::<Vec<_>>();
        let target = Target {
            fee: TargetFee::from_feerate(feerate),
            outputs: TargetOutputs::fund_outputs(
                target_outputs
                    .iter()
                    .map(|txo| (txo.weight().to_wu(), txo.value.to_sat())),
            ),
        };
        let (cs, change_value) = match request.drain {
            Some(address) => {
                let cs = if manual {
                    select_all(&candidates)
                } else {
                    coin_select::select_spendable(&candidates, feerate, max_inputs)
                };
                let script_pubkey = address.script_pubkey();
                // drain_value wants strictly more than min_value, and an output of exactly the
                // dust limit is standard.
                let drain_policy = ChangePolicy::min_value(
                    DrainWeights {
                        output_weight: TXOUT_BASE_WEIGHT + script_pubkey.len() as u64 * 4,
                        spend_weight: 0,
                        n_outputs: 1,
                    },
                    script_pubkey.minimal_non_dust().to_sat() - 1,
                );
                let value = match cs.drain_value(target, drain_policy) {
                    Some(value) => value,
                    None if max_inputs == Some(0) => {
                        return Err(SelectCoinsError::InputLimitExceeded { max_inputs: 0 }.into())
                    }
                    None => {
                        let excess = cs.excess(
                            target,
                            Drain {
                                weights: drain_policy.drain_weights,
                                value: 0,
                            },
                        );
                        let missing = (drain_policy.min_value as i64 + 1 - excess) as u64;
                        return Err(SelectCoinsError::InsufficientFunds(InsufficientFunds {
                            missing,
                        })
                        .into());
                    }
                };
                target_outputs.push(TxOut {
                    value: Amount::from_sat(value),
                    script_pubkey,
                });
                (cs, None)
            }
            None => {
                // we try and guess the usual feerate from the existing transactions in the graph
                // This is not a great heuristic since it doesn't focus on transactions the user has
                // sent recently.
                let long_term_feerate_guess = {
                    let feerates = self
                        .tx_graph
                        .graph()
                        .full_txs()
                        .filter_map(|tx| {
                            Some(
                                self.tx_graph.graph().calculate_fee(&tx).ok()?.to_sat() as f32
                                    / tx.weight().to_wu() as f32,
                            )
                        })
                        .collect::<Vec<_>>();

                    let mut average = feerates.iter().sum::<f32>() / feerates.len() as f32;

                    if !average.is_normal() {
                        average = 10.0;
                    }
                    FeeRate::from_sat_per_vb(average)
                };

                let change_policy = ChangePolicy::min_value_and_waste(
                    DrainWeights::TR_KEYSPEND,
                    TR_DUST_RELAY_MIN_VALUE,
                    feerate,
                    long_term_feerate_guess,
                );

                let cs = if manual {
                    // Every chosen coin and nothing else, so there is nothing to search.
                    let cs = select_all(&candidates);
                    let excess = cs.excess(target, Drain::NONE);
                    if excess < 0 {
                        let missing = excess.unsigned_abs();
                        return Err(SelectCoinsError::InsufficientFunds(InsufficientFunds {
                            missing,
                        })
                        .into());
                    }
                    cs
                } else {
                    let mut cs = CoinSelector::new(&candidates);
                    for position in stranded {
                        // A coin below its spend cost is the same coin `calculate_avaliable_value`
                        // leaves out of the spendable figure, so forcing it would both destroy
                        // value and set a target the selection can no longer fund.
                        if candidates[position].effective_value(feerate) > 0.0 {
                            cs.select(position);
                        }
                    }
                    coin_select::select_coins(
                        cs,
                        target,
                        change_policy,
                        long_term_feerate_guess,
                        max_inputs,
                    )?
                };
                let change_value = cs.drain_value(target, change_policy);
                (cs, change_value)
            }
        };

        let selected = cs
            .selected_indices()
            .iter()
            .map(|&position| pool[position])
            .collect();

        let recipient_value: u64 = target_outputs.iter().map(|txo| txo.value.to_sat()).sum();
        // Not saturating: a selection that does not cover its own outputs is a bug in the
        // selection, and clamping the fee to zero would hide it behind a plausible number.
        let fee = cs
            .selected_value()
            .checked_sub(recipient_value + change_value.unwrap_or(0))
            .ok_or_else(|| anyhow!("selection does not cover its outputs"))?;
        SendPlan::new(master_appkey, selected, target_outputs, change_value, fee)
    }

    /// The coins a send may draw on, and the positions among them of the gap-stranded coins an
    /// automatic plan forces in. A manual choice is resolved coin by coin before anything is
    /// priced, so a chosen coin that went stale or was frozen is the error reported rather than
    /// the shortfall its absence would cause. A manual choice the devices could not sign whole is
    /// refused as the input limit it hits.
    fn coin_pool(
        &mut self,
        master_appkey: MasterAppkey,
        coins: &CoinChoice,
        max_inputs: Option<usize>,
    ) -> Result<(Vec<PlannedCoin>, Vec<usize>)> {
        let outpoints = match coins {
            CoinChoice::Automatic => return Ok(self.automatic_pool(master_appkey)),
            CoinChoice::Manual(outpoints) if outpoints.is_empty() => {
                return Err(UnspendableCoin::NoneChosen.into())
            }
            CoinChoice::Manual(outpoints) => outpoints,
        };
        let chosen = self.owned_unspent(master_appkey, outpoints.iter().copied())?;
        match max_inputs {
            Some(max_inputs) if chosen.len() > max_inputs => {
                Err(SelectCoinsError::InputLimitExceeded { max_inputs }.into())
            }
            _ => Ok((chosen, Vec::new())),
        }
    }

    /// The coins automatic selection draws on — every unspent coin the user has not frozen — and
    /// the positions among them of coins a [`RISKY_GAP`]-window restore would miss. Frozen coins
    /// are gone before any cap applies, so they never take a place under it.
    fn automatic_pool(&mut self, master_appkey: MasterAppkey) -> (Vec<PlannedCoin>, Vec<usize>) {
        let (keychain_indices, utxos): (Vec<(KeychainId, u32)>, Vec<bdk_chain::FullTxOut<_>>) =
            self.unfrozen_unspent(master_appkey).into_iter().unzip();
        let stranded = self.gap_stranded(master_appkey, &keychain_indices);
        let pool = keychain_indices
            .into_iter()
            .zip(utxos)
            .map(|(keychain_index, utxo)| {
                (
                    bip32_path(keychain_index),
                    utxo.outpoint,
                    utxo.txout.value.to_sat(),
                )
            })
            .collect();
        (pool, stranded)
    }

    /// Positions in `coins` of ones a [`RISKY_GAP`]-window restore cannot discover, found by
    /// simulating its crawl per keychain: the window starts covering the first RISKY_GAP indices,
    /// and each REACHABLE used index u extends it through u + RISKY_GAP. Reachability is
    /// transitive — history sitting above the window extends nothing, so a whole cluster above
    /// one wide gap is stranded together; measuring only the run below each coin would let
    /// unreachable history reset the gap and leave the cluster's upper coins stranded forever.
    /// "Used" is the indexer's is_used semantics — some txout was indexed there, spent or not —
    /// because spent history feeds a restore's crawl just the same.
    ///
    /// Only an automatic send without a drain consults this: a drain (send max) already spends
    /// every coin worth spending, stranded or not, up to the cap, and a manual choice spends what it
    /// names (see [`CoinChoice::Manual`]).
    fn gap_stranded(&self, master_appkey: MasterAppkey, coins: &[(KeychainId, u32)]) -> Vec<usize> {
        let mut used: BTreeMap<KeychainId, BTreeSet<u32>> = BTreeMap::new();
        for ((keychain, index), _) in self
            .tx_graph
            .index
            .keychain_outpoints_in_range(Self::key_index_range(master_appkey))
        {
            used.entry(keychain).or_default().insert(index);
        }
        let mut stranded: BTreeMap<KeychainId, BTreeSet<u32>> = BTreeMap::new();
        for (keychain, indices) in &used {
            let unreachable = stranded.entry(*keychain).or_default();
            let mut reach = RISKY_GAP - 1;
            for &index in indices {
                if index <= reach {
                    reach = index + RISKY_GAP;
                } else {
                    unreachable.insert(index);
                }
            }
        }
        coins
            .iter()
            .enumerate()
            .filter(|(_, (keychain, index))| stranded[keychain].contains(index))
            .map(|(position, _)| position)
            .collect()
    }

    /// How many coins a whole-wallet consolidation could draw on — every coin the user has not
    /// frozen. It is what the "Consolidate (n)" menu action shows and gates on (one coin into one
    /// coin is a pure fee burn). A plain count: which of them a consolidation actually spends
    /// depends on the rate the user has not picked yet.
    pub fn utxo_count(&mut self, master_appkey: MasterAppkey) -> usize {
        self.unfrozen_unspent(master_appkey).len()
    }

    /// Whether every coin `coins` names can still be spent: an unspent coin of this key, and not
    /// frozen. An automatic choice always can.
    ///
    /// For a form still being filled in. The spendable figure skips a chosen coin that has gone
    /// away, so on its own the form would blame the amount; this says what actually happened, in
    /// the terms planning would refuse it with.
    pub fn check_coin_choice(
        &mut self,
        master_appkey: MasterAppkey,
        coins: &CoinChoice,
    ) -> Result<(), UnspendableCoin> {
        match coins {
            CoinChoice::Automatic => Ok(()),
            CoinChoice::Manual(outpoints) if outpoints.is_empty() => {
                Err(UnspendableCoin::NoneChosen)
            }
            CoinChoice::Manual(outpoints) => self
                .owned_unspent(master_appkey, outpoints.iter().copied())
                .map(|_| ()),
        }
    }

    /// Resolve outpoints the caller named into the identities a plan pins: derivation path and
    /// the value each carries right now. Every one must still be an unspent coin of this key — a
    /// plan can outlive a sync that spends one of its coins, and a manual choice can be made from
    /// a stale list — and saying which coin is what lets the caller recover. None may be frozen:
    /// naming a coin is how every explicit spend reaches one, so this is where a freeze is
    /// enforced against them all.
    fn owned_unspent(
        &mut self,
        master_appkey: MasterAppkey,
        outpoints: impl IntoIterator<Item = OutPoint>,
    ) -> Result<Vec<PlannedCoin>, UnspendableCoin> {
        let held: BTreeMap<OutPoint, (BitcoinBip32Path, u64)> = self
            .all_unspent(master_appkey)
            .into_iter()
            .map(|(path, outpoint, value)| (outpoint, (path, value)))
            .collect();
        outpoints
            .into_iter()
            .map(|outpoint| {
                let &(path, value) = held
                    .get(&outpoint)
                    .ok_or(UnspendableCoin::NotHeld(outpoint))?;
                if self.is_frozen(&outpoint) {
                    return Err(UnspendableCoin::Frozen(outpoint));
                }
                Ok((path, outpoint, value))
            })
            .collect()
    }

    /// Every unspent coin, frozen or not, as plan identities.
    fn all_unspent(&mut self, master_appkey: MasterAppkey) -> Vec<PlannedCoin> {
        self.unspent(master_appkey)
            .into_iter()
            .map(|(keychain_index, utxo)| {
                (
                    bip32_path(keychain_index),
                    utxo.outpoint,
                    utxo.txout.value.to_sat(),
                )
            })
            .collect()
    }

    /// The coins a [`RISKY_GAP`]-window restore cannot reach, found the way
    /// [`Self::gap_stranded`] finds them: what the nudge counts and the rescue moves, from one
    /// source, so the remedy always clears the nudge of every coin it is worth moving.
    ///
    /// A frozen coin a restore would miss is left out on purpose. The remedy cannot move it, so
    /// counting it would raise a nudge nothing clears, and keeping it apart was the user's call.
    fn gap_stranded_coins(&mut self, master_appkey: MasterAppkey) -> Vec<PlannedCoin> {
        let (pool, stranded) = self.automatic_pool(master_appkey);
        stranded
            .into_iter()
            .map(|position| pool[position])
            .collect()
    }

    /// How many coins a `RISKY_GAP`-window restore could not discover and would be worth
    /// rescuing at `feerate`, and their total value in sats — what the consolidation nudge shows,
    /// and whether it appears at all.
    ///
    /// `feerate` here is a high-water mark rather than a price: nothing is being spent, and the
    /// caller is asking whether a coin's rescue would be worth paying for at an ordinary rate. It
    /// does not constrain what [`Self::plan_consolidate_stranded`] later moves, which answers the
    /// same question at the rate the user actually picked.
    pub fn gap_stranded_value(&mut self, master_appkey: MasterAppkey, feerate: f32) -> (u64, u64) {
        let rate = FeeRate::from_sat_per_vb(feerate);
        self.gap_stranded_coins(master_appkey)
            .iter()
            .filter(|&&(_, _, value)| worth_moving(value, rate))
            .fold((0, 0), |(count, sats), (_, _, value)| {
                (count + 1, sats + value)
            })
    }

    /// Plan merging every coin worth moving at `feerate` into one change output. A frozen coin is
    /// left where it is, and it is gone before any cap applies, so the largest coins under the cap
    /// are the largest the user lets the wallet move.
    ///
    /// Refuses when that would be one coin into one coin, which only pays a fee.
    pub fn plan_consolidate_wallet(
        &mut self,
        master_appkey: MasterAppkey,
        feerate: f32,
        max_inputs: Option<usize>,
    ) -> Result<SendPlan> {
        let mut coins = self.all_unspent(master_appkey);
        coins.retain(|(_, outpoint, _)| !self.is_frozen(outpoint));
        self.plan_consolidation(master_appkey, coins, feerate, max_inputs, 2)
    }

    /// Plan moving every stranded coin worth moving at `feerate` to a change address a restore
    /// can reach. A single coin is enough, since moving it is the point.
    pub fn plan_consolidate_stranded(
        &mut self,
        master_appkey: MasterAppkey,
        feerate: f32,
        max_inputs: Option<usize>,
    ) -> Result<SendPlan> {
        let coins = self.gap_stranded_coins(master_appkey);
        self.plan_consolidation(master_appkey, coins, feerate, max_inputs, 1)
    }

    /// Every one of `coins` worth more than it costs to spend at `feerate` goes in, the largest
    /// `max_inputs` of them with a cap, and one change output, allocated by
    /// [`Self::commit_send`] like any other, comes back. There is no recipient.
    ///
    /// A coin below its own spend cost is left where it is, because moving it destroys value and
    /// forfeits spending it later at a rate where it does pay. That is the same coin
    /// [`Self::plan_send`] declines to force and [`Self::calculate_avaliable_value`] leaves out of
    /// the spendable figure.
    fn plan_consolidation(
        &mut self,
        master_appkey: MasterAppkey,
        coins: Vec<PlannedCoin>,
        feerate: f32,
        max_inputs: Option<usize>,
        min_inputs: usize,
    ) -> Result<SendPlan> {
        let rate = FeeRate::from_sat_per_vb(feerate);
        let min_inputs = min_inputs.max(1);
        let held = coins.len();
        // Refusals no feerate lifts come first, so none is reported as the feerate's.
        if held < min_inputs {
            return Err(ConsolidateError::TooFewCoins { held }.into());
        }
        match max_inputs {
            Some(0) => return Err(SelectCoinsError::InputLimitExceeded { max_inputs: 0 }.into()),
            Some(max_inputs) if max_inputs < min_inputs => {
                return Err(ConsolidateError::InputLimitTooLow { max_inputs }.into())
            }
            _ => {}
        }
        let coins = coins
            .into_iter()
            .filter(|&(_, _, value)| worth_moving(value, rate))
            .collect::<Vec<_>>();
        if coins.len() < min_inputs {
            return Err(ConsolidateError::TooFewWorthMoving {
                held,
                worth_moving: coins.len(),
                input_cost: input_candidate(0).implied_fee(rate).ceil() as u64,
                feerate,
            }
            .into());
        }

        let candidates = coins
            .iter()
            .map(|&(_, _, value)| input_candidate(value))
            .collect::<Vec<_>>();
        let mut cs = coin_select::largest_first(&candidates);
        match max_inputs {
            Some(max_inputs) => {
                for _ in 0..max_inputs {
                    cs.select_next();
                }
            }
            None => cs.select_all(),
        }
        let coins = cs.apply_selection(&coins).cloned().collect::<Vec<_>>();
        let target = Target {
            fee: TargetFee::from_feerate(rate),
            outputs: TargetOutputs::fund_outputs([]),
        };
        let fee = cs.implied_fee(target, DrainWeights::TR_KEYSPEND);
        let sum = cs.selected_value();
        let change_value = sum
            .checked_sub(fee)
            .filter(|value| *value >= TR_DUST_RELAY_MIN_VALUE)
            .ok_or(ConsolidateError::CannotPayFee {
                coins: coins.len(),
                sum,
                fee,
            })?;

        SendPlan::new(master_appkey, coins, vec![], Some(change_value), fee)
    }

    /// Turn a [`SendPlan`] into a signable template. Its change comes from
    /// [`Self::allocate_change`], the wallet's single change-address allocation point: the
    /// lowest revealed-unused index not in `reserved_change`, revealing
    /// fresh only when nothing passes. `reserved_change` is the caller's view of in-flight
    /// reservations (see [`FrostCoordinator::reserved_change_indices`]); the wallet stores
    /// nothing. A fresh reveal cannot collide with it, since reservations come from committed
    /// templates whose indices are at or below the frontier.
    ///
    /// The plan pinned its inputs' immutable identities, so committing re-canonicalizes only
    /// the plan's own outpoints to re-check the two mutable facts: each must still be unspent —
    /// a plan can outlive a sync that spends one of its coins — and none may have been frozen
    /// since. The plan is dead then; the caller builds a new one.
    ///
    /// [`FrostCoordinator::reserved_change_indices`]:
    ///     frostsnap_core::coordinator::FrostCoordinator::reserved_change_indices
    pub fn commit_send(
        &mut self,
        plan: &SendPlan,
        reserved_change: impl IntoIterator<Item = u32>,
    ) -> Result<TransactionTemplate> {
        self.lazily_initialize_key(plan.master_appkey);

        self.owned_unspent(plan.master_appkey, plan.selected_outpoints())
            .map_err(|err| anyhow!("a planned input is no longer spendable: {err}"))?;

        let mut template = TransactionTemplate::new();

        for &(bip32_path, outpoint, _) in &plan.selected {
            let prev_tx = self
                .tx_graph
                .graph()
                .get_tx(outpoint.txid)
                .expect("unspent output implies its tx is in the graph");
            template
                .push_owned_input(
                    PushInput::spend_tx_output(prev_tx.as_ref(), outpoint.vout),
                    LocalSpk {
                        master_appkey: plan.master_appkey,
                        bip32_path,
                    },
                )
                .expect("must be able to add input");
        }

        if let Some(value) = plan.change_value {
            let bip32_path = self.allocate_change(plan.master_appkey, reserved_change)?;
            template.push_owned_output(
                Amount::from_sat(value),
                LocalSpk {
                    master_appkey: plan.master_appkey,
                    bip32_path,
                },
            );
        }

        for txo in &plan.recipients {
            // A recipient can be an address of our own: pasting one is how a user moves coins
            // between their own wallets. Claim it here or the signing device has nothing to name
            // it by, and the user is asked to approve a bare address the app already told them
            // was theirs. Checked because the device derives a claimed output's script from the
            // path rather than reading it here, so a path that did not reproduce this script
            // would move the payment to a different address of ours.
            match self.spk_path(plan.master_appkey, txo.script_pubkey.clone()) {
                Some(bip32_path) => template
                    .push_owned_output_checked(
                        txo,
                        LocalSpk {
                            master_appkey: plan.master_appkey,
                            bip32_path,
                        },
                    )
                    .expect("spk_path resolved this path from this very script"),
                None => template.push_foreign_output(txo.clone()),
            }
        }

        Ok(template)
    }

    /// The change address a new transaction pays back to: the lowest revealed-unused internal
    /// index not in `reserved_change`, revealing fresh only when nothing passes. Every change
    /// output the wallet builds, a send's or a fee bump's, takes its address here, so two
    /// in-flight transactions never pay change to one address. [`Self::commit_send`] says where
    /// `reserved_change` comes from.
    pub(super) fn allocate_change(
        &mut self,
        master_appkey: MasterAppkey,
        reserved_change: impl IntoIterator<Item = u32>,
    ) -> Result<BitcoinBip32Path> {
        let internal = (master_appkey, BitcoinAccountKeychain::internal());
        let reserved: BTreeSet<u32> = reserved_change.into_iter().collect();
        let mut db = self.db.lock().unwrap();
        let index = self.tx_graph.mutate(&mut db, |tx_graph| {
            let unreserved = tx_graph
                .index
                .unused_keychain_spks(internal)
                .map(|(index, _)| index)
                .find(|index| !reserved.contains(index));
            Ok(match unreserved {
                Some(index) => (index, keychain_txout::ChangeSet::default()),
                None => {
                    let ((index, _spk), changeset) = tx_graph
                        .index
                        .reveal_next_spk(internal)
                        .expect("keychain initialized: we are spending from this wallet");
                    (index, changeset)
                }
            })
        })?;
        Ok(BitcoinBip32Path {
            account_keychain: BitcoinAccountKeychain::internal(),
            index: NormalIndex::new(index)
                .expect("bdk never reveals a change spk past BIP32_MAX_INDEX"),
        })
    }
}
#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::bitcoin::chain_sync::{ChainClient, ConnectionHandler, ElectrumConfig};
    use crate::bitcoin::wallet::CoordSuperWallet;
    use crate::persist::Persisted;
    use crate::settings::ElectrumEnabled;
    use bdk_chain::{
        bitcoin::{
            bip32::{ChildNumber, DerivationPath},
            hashes::Hash,
            BlockHash, Psbt, TxIn, XOnlyPublicKey,
        },
        BlockId, CanonicalizationParams, CheckPoint, ConfirmationBlockTime, TxUpdate,
    };
    use bdk_coin_select::{CoinSelector, Drain};
    use frostsnap_core::schnorr_fun::fun::Point;
    use frostsnap_core::tweak::{AppTweak, AppTweakKind, NormalIndex};
    use std::str::FromStr;
    use std::sync::{Arc, Mutex};

    const NETWORK: bitcoin::Network = bitcoin::Network::Bitcoin;

    /// The rate the app raises the nudge at: worth mentioning a coin whose rescue pays for itself
    /// at an ordinary feerate. It is the app's number, not the wallet's — these tests pass it
    /// explicitly for the same reason the Dart caller does.
    const NUDGE_BAR: f32 = 10.0;

    /// The handler owns the receiving ends of the client's channels, so it must outlive every
    /// `ChainClient` call or `monitor_keychain`'s send panics.
    pub(crate) fn chain_client(
        db: &Arc<Mutex<rusqlite::Connection>>,
    ) -> (ChainClient, ConnectionHandler) {
        let trusted = {
            let mut conn = db.lock().unwrap();
            Persisted::new(&mut *conn, NETWORK).unwrap()
        };
        ChainClient::new(
            bitcoin::constants::genesis_block(NETWORK).block_hash(),
            ElectrumConfig {
                enabled: ElectrumEnabled::None,
                primary: String::new(),
                backup: String::new(),
            },
            trusted,
            db.clone(),
        )
    }

    /// One input of a fixture PSBT. `claimed` is whether the PSBT names this key as its signer;
    /// an unclaimed one is read as foreign, and the key does not sign it.
    struct PsbtInput {
        coin: OutPoint,
        path: BitcoinBip32Path,
        value: u64,
        claimed: bool,
    }

    struct Fixture {
        wallet: CoordSuperWallet,
        handler: ConnectionHandler,
        master_appkey: MasterAppkey,
        recipient: bitcoin::Address,
        blocks: Vec<BlockId>,
        /// Where an [`on_disk`](Self::on_disk) fixture keeps its database file.
        dir: Option<tempfile::TempDir>,
    }

    impl Fixture {
        const DB_FILE: &str = "wallet.sql";

        fn new() -> Self {
            Self::with_db(rusqlite::Connection::open_in_memory().unwrap(), None)
        }

        /// A fixture whose database is a file, so [`restart`](Self::restart) can open it afresh
        /// the way a relaunch does: whatever only the old connection held is gone.
        fn on_disk() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let conn = rusqlite::Connection::open(dir.path().join(Self::DB_FILE)).unwrap();
            Self::with_db(conn, Some(dir))
        }

        fn with_db(conn: rusqlite::Connection, dir: Option<tempfile::TempDir>) -> Self {
            let db = Arc::new(Mutex::new(conn));
            let (client, handler) = chain_client(&db);
            let master_appkey =
                MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
            let mut wallet = CoordSuperWallet::load_or_init(db, NETWORK, client).unwrap();
            wallet.list_addresses(master_appkey);
            let recipient =
                bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
                    .unwrap()
                    .require_network(NETWORK)
                    .unwrap();
            Self {
                wallet,
                handler,
                master_appkey,
                recipient,
                blocks: vec![BlockId {
                    height: 0,
                    hash: bitcoin::constants::genesis_block(NETWORK).block_hash(),
                }],
                dir,
            }
        }

        /// Deliver a confirmed external payment the way a sync would.
        fn fund(&mut self, index: u32, value: u64, height: u32) -> OutPoint {
            self.fund_keychain(BitcoinAccountKeychain::external(), index, value, height)
        }

        /// Deliver a confirmed payment to either keychain. Change lands on the internal one,
        /// which is where the burned indices are.
        fn fund_keychain(
            &mut self,
            account_keychain: BitcoinAccountKeychain,
            index: u32,
            value: u64,
            height: u32,
        ) -> OutPoint {
            let spk = crate::bitcoin::peek_spk(
                self.master_appkey,
                BitcoinBip32Path {
                    account_keychain,
                    index: NormalIndex::new(index).expect("fixture index is a literal below 2^31"),
                },
            );
            let tx = bitcoin::Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: bitcoin::absolute::LockTime::ZERO,
                input: vec![TxIn::default()],
                output: vec![TxOut {
                    value: Amount::from_sat(value),
                    script_pubkey: spk,
                }],
            };
            let block = BlockId {
                height,
                hash: BlockHash::from_byte_array([height as u8; 32]),
            };
            self.blocks.push(block);
            let mut tx_update = TxUpdate::default();
            tx_update.txs = vec![Arc::new(tx.clone())];
            tx_update.anchors = [(
                ConfirmationBlockTime {
                    block_id: block,
                    confirmation_time: 1_700_000_000,
                },
                tx.compute_txid(),
            )]
            .into();
            self.wallet
                .apply_update(bdk_electrum_streaming::Update {
                    tx_update,
                    last_active_indices: [((self.master_appkey, account_keychain), index)].into(),
                    chain_update: Some(
                        CheckPoint::from_block_ids(self.blocks.iter().copied()).unwrap(),
                    ),
                })
                .unwrap();
            OutPoint {
                txid: tx.compute_txid(),
                vout: 0,
            }
        }

        /// Deliver a spend of one of our coins that pays change to `change_index`, with the server
        /// naming nothing.
        ///
        /// This is the shape the whole recovery rests on and the one `fund_keychain` cannot make: a
        /// server only reports activity on scripts it subscribes to, so change sent past that window
        /// arrives as an unattributed output of a transaction we hold only because we own a spent
        /// prevout. Nothing in the update points at it.
        fn spend_paying_unannounced_change(
            &mut self,
            spend: OutPoint,
            change_index: u32,
            change_value: u64,
            height: u32,
        ) {
            let change_spk = crate::bitcoin::peek_spk(
                self.master_appkey,
                BitcoinBip32Path {
                    account_keychain: BitcoinAccountKeychain::internal(),
                    index: NormalIndex::new(change_index).expect("fixture index below 2^31"),
                },
            );
            let tx = bitcoin::Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: bitcoin::absolute::LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: spend,
                    ..Default::default()
                }],
                output: vec![
                    TxOut {
                        value: Amount::from_sat(10_000),
                        script_pubkey: self.recipient.script_pubkey(),
                    },
                    TxOut {
                        value: Amount::from_sat(change_value),
                        script_pubkey: change_spk,
                    },
                ],
            };
            let block = BlockId {
                height,
                hash: BlockHash::from_byte_array([height as u8; 32]),
            };
            self.blocks.push(block);
            let mut tx_update = TxUpdate::default();
            tx_update.txs = vec![Arc::new(tx.clone())];
            tx_update.anchors = [(
                ConfirmationBlockTime {
                    block_id: block,
                    confirmation_time: 1_700_000_000,
                },
                tx.compute_txid(),
            )]
            .into();
            self.wallet
                .apply_update(bdk_electrum_streaming::Update {
                    tx_update,
                    last_active_indices: Default::default(),
                    chain_update: Some(
                        CheckPoint::from_block_ids(self.blocks.iter().copied()).unwrap(),
                    ),
                })
                .unwrap();
        }

        /// Load a fresh wallet over a fresh connection to the same database file, as relaunching
        /// the app does.
        fn restart(&mut self) {
            let dir = self
                .dir
                .as_ref()
                .expect("only an on-disk fixture can restart");
            let conn = rusqlite::Connection::open(dir.path().join(Self::DB_FILE)).unwrap();
            let db = Arc::new(Mutex::new(conn));
            let (client, handler) = chain_client(&db);
            self.wallet = CoordSuperWallet::load_or_init(db, NETWORK, client).unwrap();
            self.handler = handler;
        }

        /// Make the database refuse writes, the way a full disk or a locked file does.
        fn refuse_writes(&self, refuse: bool) {
            self.wallet
                .db
                .lock()
                .unwrap()
                .execute_batch(&format!("PRAGMA query_only = {refuse}"))
                .unwrap();
        }

        /// A PSBT spending `inputs` as another wallet watching this key builds one: each prevout,
        /// and for each input the PSBT `claimed` for this key, the key origin that lets it sign.
        fn psbt_spending(&self, inputs: &[PsbtInput]) -> Psbt {
            let fingerprint = self
                .master_appkey
                .derive_appkey(AppTweakKind::Bitcoin)
                .fingerprint();
            let total: u64 = inputs.iter().map(|input| input.value).sum();
            let mut psbt = Psbt::from_unsigned_tx(bitcoin::Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: bitcoin::absolute::LockTime::ZERO,
                input: inputs
                    .iter()
                    .map(|input| TxIn {
                        previous_output: input.coin,
                        ..Default::default()
                    })
                    .collect(),
                output: vec![TxOut {
                    value: Amount::from_sat(total - 1_000),
                    script_pubkey: self.recipient.script_pubkey(),
                }],
            })
            .unwrap();
            for (psbt_input, input) in psbt.inputs.iter_mut().zip(inputs) {
                psbt_input.witness_utxo = Some(TxOut {
                    value: Amount::from_sat(input.value),
                    script_pubkey: crate::bitcoin::peek_spk(self.master_appkey, input.path),
                });
                if input.claimed {
                    let internal_key: XOnlyPublicKey = AppTweak::Bitcoin(input.path)
                        .derive_xonly_key(&self.master_appkey.to_xpub())
                        .into();
                    let derivation: DerivationPath = input
                        .path
                        .path_segments_from_bitcoin_appkey()
                        .map(|i| {
                            ChildNumber::from_normal_idx(i).expect("a wallet path is unhardened")
                        })
                        .collect();
                    psbt_input.tap_internal_key = Some(internal_key);
                    psbt_input.tap_key_origins =
                        [(internal_key, (vec![], (fingerprint, derivation)))].into();
                }
            }
            psbt
        }

        fn freeze(&mut self, coin: OutPoint) {
            self.wallet
                .set_coin_frozen(self.master_appkey, coin, true)
                .unwrap();
        }

        fn is_listed_as_dust_attack(&mut self, coin: OutPoint) -> bool {
            self.wallet
                .list_coins(self.master_appkey)
                .into_iter()
                .find(|listed| listed.outpoint == coin)
                .expect("the coin is unspent, so it is listed")
                .possible_dust_attack
        }

        fn is_listed_frozen(&mut self, coin: OutPoint) -> bool {
            self.wallet
                .list_coins(self.master_appkey)
                .into_iter()
                .find(|listed| listed.outpoint == coin)
                .expect("the coin is unspent, so it is listed")
                .frozen
        }

        fn last_revealed_internal(&self) -> Option<u32> {
            self.wallet
                .tx_graph
                .index
                .last_revealed_index((self.master_appkey, BitcoinAccountKeychain::internal()))
        }

        fn plan_all(&mut self, feerate: f32) -> Result<SendPlan> {
            self.wallet
                .plan_consolidate_wallet(self.master_appkey, feerate, None)
        }

        fn plan_stranded(&mut self, feerate: f32) -> Result<SendPlan> {
            self.wallet
                .plan_consolidate_stranded(self.master_appkey, feerate, None)
        }

        fn plan(&mut self, sats: u64) -> SendPlan {
            self.try_plan(sats).unwrap()
        }

        fn try_plan(&mut self, sats: u64) -> Result<SendPlan> {
            self.plan_with(CoinChoice::Automatic, Some(sats), 1.0, None)
        }

        fn plan_max(&mut self) -> SendPlan {
            self.plan_with(CoinChoice::Automatic, None, 1.0, None)
                .unwrap()
        }

        /// A send of `sats` (send max when `None`) from exactly `coins`.
        fn plan_from(
            &mut self,
            coins: impl IntoIterator<Item = OutPoint>,
            sats: Option<u64>,
            feerate: f32,
        ) -> Result<SendPlan> {
            let coins = CoinChoice::Manual(coins.into_iter().collect());
            self.plan_with(coins, sats, feerate, None)
        }

        /// A send of `sats` (send max when `None`) to the fixture's recipient.
        fn plan_with(
            &mut self,
            coins: CoinChoice,
            sats: Option<u64>,
            feerate: f32,
            max_inputs: Option<usize>,
        ) -> Result<SendPlan> {
            let request = match sats {
                Some(sats) => SendRequest {
                    recipients: vec![(self.recipient.clone(), sats)],
                    drain: None,
                    coins,
                },
                None => SendRequest {
                    recipients: vec![],
                    drain: Some(self.recipient.clone()),
                    coins,
                },
            };
            self.wallet
                .plan_send(self.master_appkey, request, feerate, max_inputs)
        }

        /// What the amount field offers for a send from exactly `coins`.
        fn available_from(
            &mut self,
            coins: impl IntoIterator<Item = OutPoint>,
            feerate: f32,
            max_inputs: Option<usize>,
        ) -> i64 {
            self.wallet.calculate_avaliable_value(
                self.master_appkey,
                [self.recipient.clone()],
                feerate,
                max_inputs,
                &CoinChoice::Manual(coins.into_iter().collect()),
            )
        }
    }

    /// The feature, in the shape that produced it. 0.3 could pay change far past the frontier it
    /// persisted; the transaction is held anyway because we own a spent prevout, and nothing in the
    /// update points at the change. Attributing it is purely a matter of having derived that far, so
    /// this fails at the old lookahead of 50 and passes at `LOOKAHEAD`.
    #[test]
    fn change_the_server_never_named_is_attributed_and_spendable() {
        let mut f = Fixture::new();
        let coin = f.fund(0, 100_000, 100);
        f.spend_paying_unannounced_change(coin, 800, 60_000, 101);

        assert_eq!(
            f.last_revealed_internal(),
            Some(800),
            "the frontier must land on the index that was actually paid"
        );
        // The funding coin is spent, so the recovered change is the only thing a plan can spend.
        let plan = f.plan(20_000);
        assert_eq!(plan.input_count(), 1);
        assert_eq!(plan.input_total(), 60_000);
    }

    /// `LOOKAHEAD` is a parameter, not a boundary: nothing records that a database has been searched,
    /// so a coin the shipped constant passes over is still there for a larger one to find. That is
    /// what makes raising it in a later release a repair rather than a no-op, and it is the one
    /// property that cannot be checked end to end — a drive cannot vary a compiled-in constant.
    #[test]
    fn a_wider_lookahead_finds_what_the_shipped_one_passed_over() {
        let beyond = crate::bitcoin::wallet::LOOKAHEAD + 500;
        let mut f = Fixture::new();
        let coin = f.fund(0, 100_000, 100);
        f.spend_paying_unannounced_change(coin, beyond, 60_000, 101);
        assert_eq!(
            f.last_revealed_internal(),
            None,
            "beyond the window there is nothing to attribute it with"
        );

        let db = f.wallet.db.clone();
        let (client, _handler) = chain_client(&db);
        let mut wider =
            CoordSuperWallet::load_or_init_with_lookahead(db, NETWORK, client, beyond + 10)
                .unwrap();
        // Touching the key is what rebuilds attribution, and the wider window is what lets that
        // pass recognise the change.
        wider.lazily_initialize_key(f.master_appkey);

        // Spendability, not the frontier: the funding coin is spent, so a plan that balances at all
        // is paying from change the narrower window could not see.
        let plan = wider
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(f.recipient.clone(), 20_000)],
                    drain: None,
                    ..Default::default()
                },
                1.0,
                None,
            )
            .unwrap();
        assert_eq!(plan.input_count(), 1);
        assert_eq!(
            plan.input_total(),
            60_000,
            "the same database, searched further, gives the coin back"
        );
    }

    /// The guard the constructor exists for. A plan whose pinned inputs do not pay for what it
    /// says it pays is not a plan, and before the values were carried this was unrepresentable:
    /// `input_total` was derived from the outputs, so such a plan reported the amount it should
    /// have been spending while pinning nothing that could pay it.
    #[test]
    fn a_plan_whose_inputs_do_not_cover_its_outputs_is_refused() {
        let f = Fixture::new();
        let input = (
            BitcoinBip32Path {
                account_keychain: BitcoinAccountKeychain::external(),
                index: NormalIndex::new(0).unwrap(),
            },
            OutPoint::null(),
            10_000,
        );
        let recipient = |value| {
            vec![TxOut {
                value: Amount::from_sat(value),
                script_pubkey: f.recipient.script_pubkey(),
            }]
        };

        SendPlan::new(f.master_appkey, vec![input], recipient(9_000), None, 1_000)
            .expect("10,000 in, 9,000 out, 1,000 fee");

        let err = SendPlan::new(f.master_appkey, vec![input], recipient(9_500), None, 1_000)
            .expect_err("9,500 out and a 1,000 fee cannot come from 10,000");
        assert!(err.to_string().contains("does not balance"), "got: {err}");
    }

    #[test]
    fn planning_reserves_nothing() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        for _ in 0..10 {
            f.plan(10_000);
        }
        assert_eq!(
            f.last_revealed_internal(),
            None,
            "a fee display re-planning every frame must not move the change keychain"
        );
    }

    #[test]
    fn commit_pays_the_planned_fee_from_the_first_change_index() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        let plan = f.plan(10_000);
        let planned_fee = plan.fee();
        let template = f.wallet.commit_send(&plan, []).unwrap();

        assert_eq!(template.fee(), Some(planned_fee), "fee shown is fee paid");
        assert_eq!(
            f.last_revealed_internal(),
            Some(0),
            "the first send's change uses the first change address"
        );
    }

    #[test]
    fn consecutive_broadcast_sends_use_consecutive_change_indices() {
        let mut f = Fixture::new();
        for (i, height) in (0..3).zip(100..) {
            f.fund(i, 1_000_000, height);
        }

        for expected_index in 0..3 {
            // The signers page re-plans on every rebuild; none of that may widen the gap.
            for _ in 0..5 {
                f.plan(10_000);
            }
            let plan = f.plan(10_000);
            let template = f.wallet.commit_send(&plan, []).unwrap();
            assert_eq!(f.last_revealed_internal(), Some(expected_index));
            // Broadcasting puts the tx in the graph, where scanning marks its change index used
            // durably — that, not any in-RAM reservation, is what advances allocation.
            f.wallet.broadcast_success(template.to_rust_bitcoin_tx());
        }
    }

    /// Until a committed tx reaches the graph, a repeat send picks the SAME change index — reuse
    /// between our own in-flight txs, accepted as the rarer, funds-safe failure over a RAM-only
    /// reservation that burned cancelled sends' indices and died on restart regardless.
    #[test]
    fn unbroadcast_sends_reuse_the_change_index() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        for _ in 0..2 {
            let plan = f.plan(10_000);
            f.wallet.commit_send(&plan, []).unwrap();
            assert_eq!(f.last_revealed_internal(), Some(0));
        }
    }

    /// The counterpart of the baseline above: hand commit_send the pending send's index as
    /// reserved and the next send advances instead of reusing it.
    #[test]
    fn a_pending_sends_change_index_is_skipped() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        let plan = f.plan(10_000);
        f.wallet.commit_send(&plan, []).unwrap();
        let plan = f.plan(10_000);
        let template = f.wallet.commit_send(&plan, [0]).unwrap();
        let change_index = template
            .as_seen_by(plan.master_appkey)
            .iter_our_outputs()
            .map(|(_, _, spk)| spk.bip32_path.index.to_u32())
            .next()
            .expect("send has a change output");
        assert_eq!(change_index, 1);
    }

    /// The external-keychain indices the policy would force-spend, straight off the fixture.
    fn stranded_external_indices(f: &Fixture) -> Vec<u32> {
        let w = &f.wallet;
        let (keychain_indices, _): (Vec<(KeychainId, u32)>, Vec<bdk_chain::FullTxOut<_>>) =
            w.tx_graph
                .graph()
                .filter_chain_unspents(
                    w.chain.as_ref(),
                    w.chain.tip().block_id(),
                    CanonicalizationParams::default(),
                    w.tx_graph.index.keychain_outpoints_in_range(
                        CoordSuperWallet::key_index_range(f.master_appkey),
                    ),
                )
                .unzip();
        w.gap_stranded(f.master_appkey, &keychain_indices)
            .into_iter()
            .map(|position| keychain_indices[position].1)
            .collect()
    }

    /// The first index a BIP44-window restore cannot discover is 21 past the last used one (20
    /// never-used below it) — an ordinary send must consolidate the coin sitting there even
    /// though the target needs nothing from it.
    #[test]
    fn an_ordinary_send_consolidates_gap_stranded_coins() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let stranded = f.fund(21, 500_000, 101);

        let plan = f.plan(10_000);
        assert!(
            plan.selected_outpoints().any(|op| op == stranded),
            "the coin past the risky gap must be force-spent"
        );
        f.wallet.commit_send(&plan, []).unwrap();
    }

    /// One index closer and a restore still finds it: a gap of 19 forces nothing.
    #[test]
    fn a_lookahead_safe_gap_is_not_forced() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        f.fund(20, 500_000, 101);
        assert_eq!(stranded_external_indices(&f), Vec::<u32>::new());
    }

    /// Recovery is transitive: history a restore cannot reach extends nothing. With coins at 30
    /// and 45 above one wide gap, BOTH are invisible to a restore stalled at the gap — forcing
    /// only 30 (whose local run is wide) and not 45 (whose local run is 14) would leave 45
    /// stranded forever, since 30's spent history keeps 45's local run short after the sweep.
    #[test]
    fn gap_stranded_reports_a_whole_cluster() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        f.fund(30, 500_000, 101);
        f.fund(45, 500_000, 102);
        assert_eq!(stranded_external_indices(&f), vec![30, 45]);
    }

    /// A spent-through index still shows history to a restore's crawl, so it resets the gap
    /// here too: with index 13 spent, the crawl chains 0 → 13 → 26 in sub-window hops.
    #[test]
    fn spent_history_resets_the_gap() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let spent = f.fund(13, 200_000, 101);
        let spend = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: spent,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(150_000),
                script_pubkey: bitcoin::ScriptBuf::new_op_return([]),
            }],
        };
        f.wallet.broadcast_success(spend);
        f.fund(26, 500_000, 102);
        assert_eq!(stranded_external_indices(&f), Vec::<u32>::new());
    }

    /// The internal keychain is where the burned change indices are, so scattered change is
    /// what a restore cannot reach. The policy has to defend it exactly as it defends receive
    /// addresses.
    #[test]
    fn a_stranded_change_coin_is_forced_too() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let stranded_change = f.fund_keychain(BitcoinAccountKeychain::internal(), 21, 500_000, 101);

        let plan = f.plan(10_000);
        assert!(
            plan.selected_outpoints().any(|op| op == stranded_change),
            "change past the risky gap must be force-spent too"
        );
    }

    /// The nudge and the rescue must agree: the summary counts exactly the coins a plan would
    /// force, so a banner built on it can always be satisfied by one send.
    #[test]
    fn gap_stranded_value_counts_only_rescuable_coins() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (0, 0)
        );

        f.fund(30, 500_000, 101);
        // Stranded and above its spend cost at the 1 sat/vB relay floor, but below it at the
        // summary's 10 sat/vB bar — pins that the bar is 10, not merely relayable.
        f.fund(45, 300, 102);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (1, 500_000)
        );
    }

    /// The plan spends the nudge's exact coin set — nothing reachable, nothing extra — into a
    /// single output, and planning commits the wallet to nothing.
    #[test]
    fn consolidation_spends_exactly_the_nudged_coins_into_one_change_output() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let stranded_ext = f.fund(30, 500_000, 101);
        let stranded_int = f.fund_keychain(BitcoinAccountKeychain::internal(), 25, 200_000, 102);
        let revealed_before = f.last_revealed_internal();

        let plan = f.plan_stranded(10.0).unwrap();

        let planned: BTreeSet<OutPoint> = plan.selected_outpoints().collect();
        assert_eq!(planned, BTreeSet::from([stranded_ext, stranded_int]));
        assert!(plan.recipients.is_empty());
        let change = plan.change_value.expect("the one output is change");
        assert_eq!(
            plan.fee + change,
            700_000,
            "every input sat is accounted for"
        );

        let candidates = [
            Candidate {
                input_count: 1,
                value: 500_000,
                weight: TR_KEYSPEND_TXIN_WEIGHT,
                is_segwit: true,
            },
            Candidate {
                input_count: 1,
                value: 200_000,
                weight: TR_KEYSPEND_TXIN_WEIGHT,
                is_segwit: true,
            },
        ];
        let mut cs = CoinSelector::new(&candidates);
        cs.select(0);
        cs.select(1);
        let implied = cs
            .implied_feerate(
                TargetOutputs::fund_outputs([]),
                Drain {
                    weights: DrainWeights::TR_KEYSPEND,
                    value: change,
                },
            )
            .expect("valid selection")
            .as_sat_vb();
        assert!(
            (10.0..10.5).contains(&implied),
            "the plan pays the requested feerate, got {implied} sat/vB"
        );

        assert_eq!(
            f.last_revealed_internal(),
            revealed_before,
            "planning must not reveal"
        );
    }

    fn refusal(err: &anyhow::Error) -> ConsolidateError {
        *err.downcast_ref::<ConsolidateError>()
            .expect("the planner refuses with a ConsolidateError")
    }

    #[test]
    fn capped_consolidation_moves_the_largest_coins() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let large = f.fund(1, 3_000_000, 101);
        let medium = f.fund(2, 2_000_000, 102);

        let plan = f
            .wallet
            .plan_consolidate_wallet(f.master_appkey, 10.0, Some(2))
            .unwrap();
        assert_eq!(
            plan.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([large, medium])
        );

        let err = f
            .wallet
            .plan_consolidate_wallet(f.master_appkey, 10.0, Some(0))
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<SelectCoinsError>(),
            Some(&SelectCoinsError::InputLimitExceeded { max_inputs: 0 })
        );
    }

    /// The user report: More showed "Consolidate (2)" and the sheet, at 3900 sat/vB, failed with
    /// "there are no coins to consolidate". Both coins cost more to spend than they hold at that
    /// rate, and the error has to say so.
    #[test]
    fn consolidating_coins_not_worth_moving_says_why() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        f.fund(1, 100_000, 101);
        assert_eq!(f.wallet.utxo_count(f.master_appkey), 2);

        let err = f.plan_all(3900.0).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ConsolidateError>(),
            Some(&ConsolidateError::TooFewWorthMoving {
                held: 2,
                worth_moving: 0,
                input_cost: 224_250,
                feerate: 3900.0,
            })
        );
        assert_eq!(
            err.to_string(),
            "None of the 2 coins is worth more than the ~224,250 sat it costs to spend at 3900 \
             sat/vB. Pick a lower feerate."
        );
        assert!(refusal(&err).rate_dependent());
    }

    /// Merging one coin into one coin only pays a fee, whether the feerate or the devices' nonces
    /// leave it the only one.
    #[test]
    fn a_whole_wallet_consolidation_of_one_coin_is_refused() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        f.fund(1, 1_000_000, 101);

        let err = f.plan_all(2000.0).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ConsolidateError>(),
            Some(&ConsolidateError::TooFewWorthMoving {
                held: 2,
                worth_moving: 1,
                input_cost: 115_000,
                feerate: 2000.0,
            })
        );
        assert!(err.to_string().contains("only pays a fee"), "got: {err}");
        assert!(refusal(&err).rate_dependent());

        let err = f
            .wallet
            .plan_consolidate_wallet(f.master_appkey, 10.0, Some(1))
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<ConsolidateError>(),
            Some(&ConsolidateError::InputLimitTooLow { max_inputs: 1 })
        );
        assert!(!refusal(&err).rate_dependent());
    }

    /// At 3900 sat/vB neither coin is worth moving, but the cap already rules the merge out, and a
    /// lower feerate would not change that.
    #[test]
    fn a_cap_below_the_merge_is_not_blamed_on_the_feerate() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        f.fund(1, 100_000, 101);

        let err = f
            .wallet
            .plan_consolidate_wallet(f.master_appkey, 3900.0, Some(1))
            .unwrap_err();
        assert_eq!(
            refusal(&err),
            ConsolidateError::InputLimitTooLow { max_inputs: 1 }
        );
        assert!(!refusal(&err).rate_dependent());
    }

    /// A lower feerate makes the coin worth moving either way. That is all a rescue needs, while
    /// a merge is still one coin short.
    #[test]
    fn one_coin_not_worth_moving_is_the_feerates_doing_only_for_a_rescue() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let err = f.plan_all(3900.0).unwrap_err();
        assert_eq!(refusal(&err), ConsolidateError::TooFewCoins { held: 1 });
        assert!(!refusal(&err).rate_dependent());
        assert_eq!(
            err.to_string(),
            "There is only one coin, and merging one coin only pays a fee."
        );

        let mut f = Fixture::new();
        f.fund(30, 100_000, 100);
        let err = f.plan_stranded(3900.0).unwrap_err();
        assert_eq!(
            refusal(&err),
            ConsolidateError::TooFewWorthMoving {
                held: 1,
                worth_moving: 0,
                input_cost: 224_250,
                feerate: 3900.0,
            }
        );
        assert!(refusal(&err).rate_dependent());
        assert!(
            err.to_string().ends_with("Pick a lower feerate."),
            "got: {err}"
        );
    }

    #[test]
    fn an_amount_the_balance_covers_but_the_cap_does_not_is_an_input_limit_error() {
        let mut f = Fixture::new();
        for i in 0..3 {
            f.fund(i, 100_000, 100 + i);
        }

        for send_to in [
            SendRequest {
                recipients: vec![(f.recipient.clone(), 250_000)],
                drain: None,
                ..Default::default()
            },
            SendRequest {
                recipients: vec![],
                drain: Some(f.recipient.clone()),
                ..Default::default()
            },
        ] {
            let err = f
                .wallet
                .plan_send(f.master_appkey, send_to.clone(), 1.0, Some(0))
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<SelectCoinsError>(),
                Some(&SelectCoinsError::InputLimitExceeded { max_inputs: 0 }),
                "{send_to:?}"
            );
        }

        let err = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(f.recipient.clone(), 250_000)],
                    drain: None,
                    ..Default::default()
                },
                1.0,
                Some(2),
            )
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<SelectCoinsError>(),
            Some(&SelectCoinsError::InputLimitExceeded { max_inputs: 2 })
        );

        let err = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(f.recipient.clone(), 400_000)],
                    drain: None,
                    ..Default::default()
                },
                1.0,
                Some(2),
            )
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<SelectCoinsError>(),
                Some(SelectCoinsError::InsufficientFunds(_))
            ),
            "{err}"
        );
    }

    /// Stranded coins are forced into every send, but a transaction the devices can't sign
    /// rescues nothing.
    #[test]
    fn forced_stranded_coins_give_way_to_the_input_cap() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        f.fund(50, 20_000, 101);
        f.fund(51, 20_000, 102);

        let uncapped = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(f.recipient.clone(), 100_000)],
                    drain: None,
                    ..Default::default()
                },
                1.0,
                None,
            )
            .unwrap();
        assert_eq!(
            uncapped.input_count(),
            3,
            "the stranded coins are forced in"
        );

        let capped = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(f.recipient.clone(), 100_000)],
                    drain: None,
                    ..Default::default()
                },
                1.0,
                Some(1),
            )
            .unwrap();
        assert_eq!(capped.input_count(), 1);
        assert_eq!(capped.input_total(), 1_000_000);
    }

    /// The first of two refusals: the coins cannot cover the fee at all.
    #[test]
    fn consolidation_refuses_when_the_coins_cannot_pay_the_fee() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        f.fund(21, 700, 101); // above the nudge bar, below one input+output of fee at 10 sat/vB

        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (1, 700)
        );
        let err = f
            .plan_stranded(10.0)
            .expect_err("700 sats cannot fund the consolidation");
        assert!(err.to_string().contains("not enough"), "got: {err}");
    }

    /// The second: the coins do cover the fee, and what is left is under the dust floor. Its own
    /// test because the two refusals answer with one message, and the case above reaches this one's
    /// branch never — it fails the subtraction, so the floor could be deleted without it noticing.
    #[test]
    fn consolidation_refuses_a_dust_change_output() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        // Covers the 1,110 sat fee and leaves 290: a real output, under the 330 sat relay floor.
        f.fund(21, 1_400, 101);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (1, 1_400)
        );

        let err = f
            .plan_stranded(10.0)
            .expect_err("290 sats of change is dust");
        assert!(err.to_string().contains("not enough"), "got: {err}");

        // Same coin, same fee, 490 left: the refusal above was the floor and not a shortfall.
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        f.fund(21, 1_600, 101);
        let plan = f.plan_stranded(10.0).unwrap();
        assert_eq!(plan.change_value, Some(490));
    }

    /// Committing flows through the ordinary change allocation, and broadcasting the result is
    /// the remedy the nudge promised: the stranded set empties.
    #[test]
    fn committed_consolidation_clears_the_nudge() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        f.fund(30, 500_000, 101);
        f.fund(60, 400_000, 102);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (2, 900_000)
        );

        let plan = f.plan_stranded(10.0).unwrap();
        let template = f.wallet.commit_send(&plan, []).unwrap();
        assert_eq!(template.fee(), Some(plan.fee), "fee shown is fee paid");
        assert_eq!(
            f.last_revealed_internal(),
            Some(0),
            "the single output rides the ordinary change allocation"
        );

        let tx = template.to_rust_bitcoin_tx();
        assert_eq!(tx.output.len(), 1, "consolidation has exactly one output");
        assert_eq!(tx.output[0].value.to_sat(), plan.change_value.unwrap());
        let spent: BTreeSet<OutPoint> = tx.input.iter().map(|txin| txin.previous_output).collect();
        assert_eq!(spent, plan.selected_outpoints().collect::<BTreeSet<_>>());

        f.wallet.broadcast_success(tx);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (0, 0),
            "the remedy clears the nudge"
        );
    }

    /// A coin the nudge mentioned but that costs more to move than it carries at the rate the user
    /// picked is left where it is. The nudge's bar is a hypothetical — worth telling you about — and
    /// this is the real price.
    ///
    /// The trade-off is deliberate and has a cost worth naming: the remedy does not clear the nudge
    /// here. The coin stays out of a restore's reach and the banner keeps saying so, correctly,
    /// because at this rate moving it would burn more than it holds. A later consolidation at a
    /// lower rate rescues it.
    #[test]
    fn a_coin_not_worth_moving_at_the_chosen_rate_is_left_where_it_is() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let worth_moving = f.fund(30, 500_000, 101);
        // ~575 sats of input cost at 10 sat/vB, ~2,875 at 50: above the nudge's bar, under the
        // price of moving it at the rate this plan pays.
        f.fund(51, 1_500, 102);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (2, 501_500),
            "the nudge counts it, because at an ordinary rate its rescue pays for itself"
        );

        let plan = f.plan_stranded(50.0).unwrap();
        assert_eq!(
            plan.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([worth_moving]),
            "only the coin whose rescue is worth its own fee at this rate"
        );

        let template = f.wallet.commit_send(&plan, []).unwrap();
        f.wallet.broadcast_success(template.to_rust_bitcoin_tx());
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (1, 1_500),
            "so the nudge survives its own remedy, still naming the coin left behind"
        );
    }

    /// Whole-wallet consolidation: every coin worth moving at the chosen rate goes into one
    /// output, and one that is not stays where it is. Cleaning up should not cost more than the
    /// mess — a coin carrying less than its own input cost makes the user poorer by merging it, and
    /// forfeits spending it later at a rate where it pays.
    #[test]
    fn all_scope_leaves_behind_what_costs_more_than_it_carries() {
        let mut f = Fixture::new();
        let reachable = f.fund(0, 1_000_000, 100);
        let stranded = f.fund(30, 500_000, 101);
        let dust = f.fund(1, 1_500, 102); // ~2,875 sats of input cost at the plan rate
        assert_eq!(f.wallet.utxo_count(f.master_appkey), 3);
        let revealed_before = f.last_revealed_internal();

        let plan = f.plan_all(50.0).unwrap();
        assert_eq!(
            f.last_revealed_internal(),
            revealed_before,
            "planning must not reveal"
        );
        let planned: BTreeSet<OutPoint> = plan.selected_outpoints().collect();
        assert_eq!(planned, BTreeSet::from([reachable, stranded]));
        assert!(
            !planned.contains(&dust),
            "merging it would cost more than it carries"
        );
        assert!(plan.recipients.is_empty());
        assert_eq!(
            plan.fee + plan.change_value.unwrap(),
            1_500_000,
            "every input sat is accounted for"
        );
    }

    /// Moving one coin into one coin is a pure fee burn for a coin already within reach and the
    /// entire point for one a restore would miss.
    #[test]
    fn a_lone_coin_is_moved_only_when_it_is_stranded() {
        let mut f = Fixture::new();
        f.fund(0, 500_000, 100);
        let err = f.plan_all(10.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "There is only one coin, and merging one coin only pays a fee."
        );
        assert_eq!(refusal(&err), ConsolidateError::TooFewCoins { held: 1 });
        assert!(!refusal(&err).rate_dependent());

        let mut f = Fixture::new();
        f.fund(30, 500_000, 100);
        let plan = f
            .plan_stranded(10.0)
            .expect("past RISKY_GAP a restore would miss it, so moving it is the point");
        assert_eq!(plan.input_count(), 1);
    }

    /// The shortfall guard is scope-independent, and says so without calling reachable coins
    /// stranded.
    #[test]
    fn all_scope_refuses_when_the_coins_cannot_pay_the_fee() {
        let mut f = Fixture::new();
        // 700 each: above the ~575 sat cost of its own input at this rate, so both survive into
        // the set, and 1,400 together is still under the ~1,685 sat fee for two inputs.
        f.fund(0, 700, 100);
        f.fund(1, 700, 101);
        let err = f
            .plan_all(10.0)
            .expect_err("1,400 sats cannot fund two inputs and an output");
        assert!(err.to_string().contains("not enough"), "got: {err}");
        assert!(
            !err.to_string().contains("stranded"),
            "reachable coins must not be described as stranded: {err}"
        );
        assert!(refusal(&err).rate_dependent());
    }

    /// Rescue must not cost the user their send. A coin worth less than it costs to spend is
    /// left out of the spendable figure, so forcing it would set a target the selection cannot
    /// fund and send max would fail outright on a wallet with a full balance.
    #[test]
    fn a_stranded_coin_below_its_spend_cost_is_left_alone() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let dust = f.fund(21, 300, 101); // past the risky gap, under its own spend cost here

        let available = f.wallet.calculate_avaliable_value(
            f.master_appkey,
            [f.recipient.clone()],
            10.0,
            None,
            &CoinChoice::Automatic,
        );
        let plan = match f.wallet.plan_send(
            f.master_appkey,
            SendRequest {
                recipients: vec![],
                drain: Some(f.recipient.clone()),
                ..Default::default()
            },
            10.0,
            None,
        ) {
            Ok(plan) => plan,
            Err(e) => panic!("wallet advertises {available} spendable but send max fails: {e}"),
        };
        assert!(
            !plan.selected_outpoints().any(|op| op == dust),
            "moving it costs more than it carries, so it stays where it is"
        );
    }

    #[test]
    fn send_max_plans_have_no_change_and_commit_allocates_nothing() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        let plan = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![],
                    drain: Some(f.recipient.clone()),
                    ..Default::default()
                },
                1.0,
                None,
            )
            .unwrap();
        assert_eq!(plan.change_value, None);

        f.wallet.commit_send(&plan, []).unwrap();
        assert_eq!(f.last_revealed_internal(), None);
    }

    /// The app shows the available figure as Send Max's amount, so the plan must pay exactly it,
    /// capped or not.
    #[test]
    fn send_max_pays_exactly_what_is_available() {
        let mut f = Fixture::new();
        for (i, value) in [500_000, 20_000, 7_000, 300].into_iter().enumerate() {
            f.fund(i as u32, value, 100 + i as u32);
        }

        for max_inputs in [None, Some(2)] {
            let available = f.wallet.calculate_avaliable_value(
                f.master_appkey,
                [f.recipient.clone()],
                10.0,
                max_inputs,
                &CoinChoice::Automatic,
            );
            let plan = f
                .wallet
                .plan_send(
                    f.master_appkey,
                    SendRequest {
                        recipients: vec![],
                        drain: Some(f.recipient.clone()),
                        ..Default::default()
                    },
                    10.0,
                    max_inputs,
                )
                .unwrap();
            assert_eq!(
                plan.recipient_value(0),
                Some(available as u64),
                "{max_inputs:?}"
            );
        }
    }

    /// A drain beside fixed recipients takes what they leave, with no change of its own.
    #[test]
    fn a_drain_takes_what_the_fixed_recipients_leave() {
        let mut f = Fixture::new();
        f.fund(0, 500_000, 100);
        f.fund(1, 20_000, 101);

        let available = f.wallet.calculate_avaliable_value(
            f.master_appkey,
            [f.recipient.clone(), f.recipient.clone()],
            10.0,
            None,
            &CoinChoice::Automatic,
        );
        let plan = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(f.recipient.clone(), 100_000)],
                    drain: Some(f.recipient.clone()),
                    ..Default::default()
                },
                10.0,
                None,
            )
            .unwrap();
        assert_eq!(plan.change_value, None);
        assert_eq!(plan.recipient_value(0), Some(100_000));
        assert_eq!(plan.recipient_value(1), Some(available as u64 - 100_000));
    }

    /// A send-max plan's amount is fixed when the plan is. A deposit landing while the user picks
    /// signers must not move it, so the review screen has to read the amount from the plan — the
    /// wallet's live answer to "what is the max?" is a number this transaction does not pay.
    #[test]
    fn a_deposit_after_planning_does_not_move_a_send_max_amount() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        let plan = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![],
                    drain: Some(f.recipient.clone()),
                    ..Default::default()
                },
                1.0,
                None,
            )
            .unwrap();
        let planned = plan.recipient_value(0).expect("the one recipient");

        f.fund(1, 5_000_000, 101);
        assert_eq!(
            plan.recipient_value(0),
            Some(planned),
            "the plan is a snapshot, not a view of the wallet"
        );

        let paid = f
            .wallet
            .commit_send(&plan, [])
            .unwrap()
            .to_rust_bitcoin_tx()
            .output
            .iter()
            .find(|txo| txo.script_pubkey == f.recipient.script_pubkey())
            .expect("the recipient is paid")
            .value
            .to_sat();
        assert_eq!(paid, planned, "the amount shown is the amount paid");
    }

    /// A reveal the wallet only learned about from a sync must survive a restart, and the coin it
    /// makes visible must stay spendable. The reveal was the exact changeset `apply_update`
    /// discarded, so every reload re-indexed stored txs against a too-narrow window and the coin
    /// showed in the balance but never in coin selection.
    #[test]
    fn a_synced_reveal_survives_a_restart_and_its_coin_stays_spendable() {
        const VALUE: u64 = 1_000_000;

        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let master_appkey =
            MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let recipient = bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .require_network(NETWORK)
            .unwrap();
        let external = (master_appkey, BitcoinAccountKeychain::external());
        let blocks = [
            BlockId {
                height: 0,
                hash: bitcoin::constants::genesis_block(NETWORK).block_hash(),
            },
            BlockId {
                height: 100,
                hash: BlockHash::from_byte_array([100u8; 32]),
            },
        ];

        // First run: a sync reports activity at an index the wallet had not revealed itself.
        let far;
        {
            let (client, _handler) = chain_client(&db);
            let mut wallet = CoordSuperWallet::load_or_init(db.clone(), NETWORK, client).unwrap();
            wallet.list_addresses(master_appkey);

            // Past the window the wallet re-derives at load, so only the persisted reveal can
            // bring the coin back: inside it the load-time re-index finds the coin unaided and the
            // test would pass with or without the fix. Read off the wallet rather than written as
            // a literal, so widening the lookahead cannot quietly make this vacuous.
            far = wallet.lookahead() + 10;

            let tx = bitcoin::Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: bitcoin::absolute::LockTime::ZERO,
                input: vec![TxIn::default()],
                output: vec![TxOut {
                    value: Amount::from_sat(VALUE),
                    script_pubkey: crate::bitcoin::peek_spk(
                        master_appkey,
                        BitcoinBip32Path {
                            account_keychain: BitcoinAccountKeychain::external(),
                            index: NormalIndex::new(far)
                                .expect("far is lookahead + 10, well inside the normal range"),
                        },
                    ),
                }],
            };
            let mut tx_update = TxUpdate::default();
            tx_update.txs = vec![Arc::new(tx.clone())];
            tx_update.anchors = [(
                ConfirmationBlockTime {
                    block_id: blocks[1],
                    confirmation_time: 1_700_000_000,
                },
                tx.compute_txid(),
            )]
            .into();

            wallet
                .apply_update(bdk_electrum_streaming::Update {
                    tx_update,
                    last_active_indices: [(external, far)].into(),
                    chain_update: Some(CheckPoint::from_block_ids(blocks).unwrap()),
                })
                .unwrap();

            assert!(
                wallet.calculate_avaliable_value(
                    master_appkey,
                    [recipient.clone()],
                    1.0,
                    None,
                    &CoinChoice::Automatic
                ) > 0,
                "the coin is spendable in the session that discovered it"
            );
        }

        // Restart: same database, fresh wallet.
        let (client, _handler) = chain_client(&db);
        let mut wallet = CoordSuperWallet::load_or_init(db.clone(), NETWORK, client).unwrap();
        wallet.list_addresses(master_appkey);

        assert_eq!(
            wallet.tx_graph.index.last_revealed_index(external),
            Some(far),
            "the frontier the sync established must be on disk"
        );
        let available = wallet.calculate_avaliable_value(
            master_appkey,
            [recipient],
            1.0,
            None,
            &CoinChoice::Automatic,
        );
        assert!(
            available > 0,
            "balance and send max must agree across a restart; send max saw {available}"
        );
    }

    #[test]
    fn a_plan_outlived_by_its_coins_errors_instead_of_committing() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let plan = f.plan(10_000);

        // A sync spends the planned coin out from under the plan.
        let coin = f.wallet.get_tx(plan.selected[0].1.txid).unwrap();
        let spend = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: plan.selected[0].1,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: coin.output[0].value - Amount::from_sat(500),
                script_pubkey: bitcoin::ScriptBuf::new_op_return([]),
            }],
        };
        let block = BlockId {
            height: 101,
            hash: BlockHash::from_byte_array([101u8; 32]),
        };
        let mut tx_update = TxUpdate::default();
        tx_update.txs = vec![Arc::new(spend.clone())];
        tx_update.anchors = [(
            ConfirmationBlockTime {
                block_id: block,
                confirmation_time: 1_700_000_100,
            },
            spend.compute_txid(),
        )]
        .into();
        f.blocks.push(block);
        f.wallet
            .apply_update(bdk_electrum_streaming::Update {
                tx_update,
                last_active_indices: Default::default(),
                chain_update: Some(CheckPoint::from_block_ids(f.blocks.iter().copied()).unwrap()),
            })
            .unwrap();

        let err = f.wallet.commit_send(&plan, []).unwrap_err();
        assert!(
            err.to_string().contains("no longer spendable"),
            "the one real failure mode is a spent planned input: {err}"
        );
        assert_eq!(
            f.last_revealed_internal(),
            None,
            "a failed commit must not allocate"
        );

        // Staleness is recoverable: a fresh plan over what is actually left commits fine.
        f.fund(1, 1_000_000, 102);
        let fresh = f.plan(10_000);
        f.wallet.commit_send(&fresh, []).unwrap();
        assert_eq!(f.last_revealed_internal(), Some(0));
    }

    /// The asymmetry's obligation. The indexer reaches a frontier the server was never asked
    /// about, so a reveal we derived locally has to become a subscription — otherwise the coin is
    /// spendable while its own spend goes unseen.
    #[test]
    fn a_frontier_reached_locally_is_pushed_to_the_chain_source() {
        use bdk_electrum_streaming::ClientAction;

        let mut f = Fixture::new();
        let keychain = BitcoinAccountKeychain::internal();
        let far = 400; // past SUBSCRIPTION_LOOKAHEAD, so only a fresh descriptor covers it
        f.fund_keychain(keychain, far, 60_000, 100);

        let asked = f.handler.drain_tracked().into_iter().fold(
            BTreeMap::<KeychainId, u32>::new(),
            |mut widest, action| {
                if let ClientAction::AddDescriptor {
                    keychain,
                    next_index,
                    ..
                } = action
                {
                    let entry = widest.entry(keychain).or_default();
                    *entry = (*entry).max(next_index);
                }
                widest
            },
        );

        assert_eq!(
            asked.get(&(f.master_appkey, keychain)).copied(),
            Some(far + 1),
            "the keychain that revealed locally is the one the server must be told about: {asked:?}"
        );
    }

    /// Pasting one of our own addresses is how a user moves coins between their own wallets. The
    /// app labels such a recipient off the same index the wallet derives it at, so a template
    /// that hands the device a bare foreign script leaves the two surfaces disagreeing about
    /// what is being approved.
    #[test]
    fn a_recipient_we_derive_is_claimed_so_the_device_can_name_it() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let own_path = BitcoinBip32Path {
            account_keychain: BitcoinAccountKeychain::external(),
            index: NormalIndex::new(7).unwrap(),
        };
        let own_address = bitcoin::Address::from_script(
            &crate::bitcoin::peek_spk(f.master_appkey, own_path),
            NETWORK,
        )
        .unwrap();

        let plan = f
            .wallet
            .plan_send(
                f.master_appkey,
                SendRequest {
                    recipients: vec![(own_address, 500_000)],
                    drain: None,
                    ..Default::default()
                },
                1.0,
                None,
            )
            .unwrap();
        let template = f.wallet.commit_send(&plan, []).unwrap();
        let prompt = template.as_seen_by(f.master_appkey).user_prompt(NETWORK);

        // Change first, then the recipient, both ours: with nothing foreign left to contrast it
        // against, the change output stops being the skippable half of an ordinary send and is
        // disclosed too.
        assert_eq!(
            prompt
                .recipients
                .iter()
                .map(|r| (r.amount.to_sat(), r.owned))
                .collect::<Vec<_>>(),
            vec![
                (
                    plan.change_value.expect("send has change"),
                    Some(BitcoinBip32Path {
                        account_keychain: BitcoinAccountKeychain::internal(),
                        index: NormalIndex::ZERO,
                    })
                ),
                (500_000, Some(own_path)),
            ]
        );
        // Nothing leaves, so the fee warning measures itself against the self-spend total
        // instead of dividing by a foreign value of zero.
        assert_eq!(prompt.foreign_value(), None);
        assert_eq!(prompt.value_at_risk(), prompt.value_moved());
    }
    /// The coin list is every unspent coin and nothing else, in an order that does not shuffle
    /// between rebuilds: unconfirmed first, then newest confirmation first. A coin a send has
    /// spent is gone the moment the send is in the graph, and the change it paid is listed under
    /// the keychain it came back on.
    #[test]
    fn list_coins_describes_every_unspent_coin_newest_first() {
        let mut f = Fixture::new();
        let spent = f.fund(0, 100_000, 100);
        let older = f.fund(1, 200_000, 101);
        let newer = f.fund_keychain(BitcoinAccountKeychain::internal(), 4, 300_000, 102);

        let plan = f.plan_from([spent], Some(10_000), 1.0).unwrap();
        let tx = f
            .wallet
            .commit_send(&plan, [])
            .unwrap()
            .to_rust_bitcoin_tx();
        f.wallet.broadcast_success(tx.clone());
        // Change is the first output a commit writes.
        let change = OutPoint {
            txid: tx.compute_txid(),
            vout: 0,
        };
        f.freeze(older);

        let coins = f.wallet.list_coins(f.master_appkey);
        assert_eq!(
            coins.iter().map(|coin| coin.outpoint).collect::<Vec<_>>(),
            vec![change, newer, older],
        );

        let [change_coin, newer_coin, older_coin] = &coins[..] else {
            unreachable!("three coins, checked above");
        };
        assert_eq!(change_coin.value, plan.change_value().unwrap());
        assert_eq!(
            change_coin.path,
            BitcoinBip32Path::internal(NormalIndex::ZERO)
        );
        assert!(change_coin.confirmation.is_none(), "broadcast, not mined");

        assert_eq!(newer_coin.value, 300_000);
        assert_eq!(
            newer_coin.path,
            BitcoinBip32Path::internal(NormalIndex::new(4).unwrap())
        );
        assert!(!newer_coin.frozen);

        let older_path = BitcoinBip32Path::external(NormalIndex::new(1).unwrap());
        assert_eq!(older_coin.path, older_path);
        assert_eq!(
            older_coin.address,
            bitcoin::Address::from_script(
                &crate::bitcoin::peek_spk(f.master_appkey, older_path),
                NETWORK
            )
            .unwrap()
        );
        assert_eq!(
            older_coin
                .confirmation
                .as_ref()
                .map(|confirmation| (confirmation.height, confirmation.time)),
            Some((101, 1_700_000_000))
        );
        assert!(older_coin.frozen);
    }

    /// A freeze is a standing instruction, so it has to outlive the session that gave it — and so
    /// does lifting one, or the coin comes back frozen on the next launch.
    #[test]
    fn a_freeze_and_its_lifting_both_survive_a_restart() {
        let mut f = Fixture::on_disk();
        f.fund(0, 1_000_000, 100);
        let coin = f.fund(1, 500_000, 101);

        f.freeze(coin);
        f.restart();
        assert!(f.is_listed_frozen(coin), "the freeze is on disk");
        assert!(
            !f.plan_max().selected_outpoints().any(|op| op == coin),
            "and the reloaded wallet acts on it, not only reports it"
        );

        f.wallet
            .set_coin_frozen(f.master_appkey, coin, false)
            .unwrap();
        f.restart();
        assert!(!f.is_listed_frozen(coin), "and so is lifting it");
        assert!(
            f.plan_max().selected_outpoints().any(|op| op == coin),
            "an unfrozen coin is spendable again"
        );
    }

    /// A freeze whose write failed is written by the retry. The failed attempt changed nothing,
    /// so the retry is a freeze like any other and must write its row: taken for a repeat with
    /// nothing to write, it would report success with nothing on disk, and the next launch would
    /// spend the coin.
    #[test]
    fn a_freeze_whose_write_failed_is_written_by_the_retry() {
        let mut f = Fixture::on_disk();
        f.fund(0, 1_000_000, 100);
        let coin = f.fund(1, 500_000, 101);

        f.refuse_writes(true);
        f.wallet
            .set_coin_frozen(f.master_appkey, coin, true)
            .expect_err("the database refuses the write");
        f.refuse_writes(false);
        f.freeze(coin);

        f.restart();
        assert!(f.is_listed_frozen(coin), "the retry put the freeze on disk");
    }

    /// A freeze the database refused is not a freeze. The coin list must not show one the next
    /// launch would forget, and the button must not flip to "unfreeze" for a coin that is not frozen.
    #[test]
    fn a_failed_freeze_leaves_the_coin_unfrozen() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let coin = f.fund(1, 500_000, 101);

        f.refuse_writes(true);
        f.wallet
            .set_coin_frozen(f.master_appkey, coin, true)
            .expect_err("the database refuses the write");
        assert!(!f.wallet.is_frozen(&coin));
        assert!(!f.is_listed_frozen(coin));
    }

    /// And an unfreeze the database refused leaves the coin frozen — in the list, which still
    /// says so, and in what the wallet will spend, which must agree with the list: automatic
    /// selection leaves it alone, and a plan made before the freeze still cannot commit it.
    #[test]
    fn a_failed_unfreeze_leaves_the_coin_frozen() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let coin = f.fund(1, 500_000, 101);
        // Send max, so it has no change and committing it writes nothing: the commit below can
        // only fail on the freeze, not on the refused writes.
        let planned_before = f.plan_max();
        assert!(planned_before.selected_outpoints().any(|op| op == coin));
        f.freeze(coin);

        f.refuse_writes(true);
        f.wallet
            .set_coin_frozen(f.master_appkey, coin, false)
            .expect_err("the database refuses the write");
        assert!(f.is_listed_frozen(coin));
        assert!(
            !f.plan_max().selected_outpoints().any(|op| op == coin),
            "automatic selection still leaves it alone"
        );
        let err = f.wallet.commit_send(&planned_before, []).unwrap_err();
        assert!(
            err.to_string().contains(&format!("{coin} is frozen")),
            "got: {err}"
        );
    }

    /// A PSBT is built elsewhere — by a watch-only wallet that knows nothing of this app's freezes,
    /// say — and the signing device shows where the money goes, not which coins it comes from.
    /// Importing it is the last moment a frozen coin can be noticed, so the import refuses it and
    /// names it, and takes the same PSBT once the coin is unfrozen.
    #[test]
    fn a_psbt_spending_a_frozen_coin_is_refused_until_it_is_unfrozen() {
        let mut f = Fixture::new();
        let path = BitcoinBip32Path::external(NormalIndex::new(3).unwrap());
        let coin = f.fund(3, 500_000, 100);
        let psbt = f.psbt_spending(&[PsbtInput {
            coin,
            path,
            value: 500_000,
            claimed: true,
        }]);
        f.wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("an unfrozen coin's PSBT is read as before");

        f.freeze(coin);
        let err = f
            .wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .unwrap_err();
        // Named by what the coin list shows, value and the ends of the address, since the list
        // never shows an outpoint.
        let address = bitcoin::Address::from_script(
            &crate::bitcoin::peek_spk(f.master_appkey, path),
            NETWORK,
        )
        .unwrap()
        .to_string();
        let n = address.len();
        assert_eq!(
            err.to_string(),
            format!(
                "This PSBT spends the frozen coin of 500,000 sats at {} {} … {} {}. To sign this \
                 PSBT, unfreeze the coin on the Coins page.",
                &address[..4],
                &address[4..8],
                &address[n - 8..n - 4],
                &address[n - 4..],
            )
        );

        f.wallet
            .set_coin_frozen(f.master_appkey, coin, false)
            .unwrap();
        f.wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("and again once it is unfrozen");
    }

    /// A replacement PSBT built elsewhere can conflict with a wallet transaction that pays a
    /// frozen coin. Importing the PSBT refuses the replacement and names that frozen coin.
    #[test]
    fn a_psbt_replacing_a_transaction_that_pays_a_frozen_coin_is_refused_until_it_is_unfrozen() {
        let mut f = Fixture::new();
        let path = BitcoinBip32Path::external(NormalIndex::new(3).unwrap());
        let coin = f.fund(3, 500_000, 100);
        let plan = f.plan_from([coin], Some(100_000), 1.0).unwrap();
        let original = f
            .wallet
            .commit_send(&plan, [])
            .unwrap()
            .to_rust_bitcoin_tx();
        let change_value = original.output[0].value.to_sat();
        let change_address =
            bitcoin::Address::from_script(&original.output[0].script_pubkey, NETWORK)
                .unwrap()
                .to_string();
        let change = OutPoint::new(original.compute_txid(), 0);
        f.wallet.broadcast_success(original);

        let psbt = f.psbt_spending(&[PsbtInput {
            coin,
            path,
            value: 500_000,
            claimed: true,
        }]);
        f.wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("no output of the original is frozen yet");

        f.freeze(change);
        let err = f
            .wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .unwrap_err();
        let n = change_address.len();
        assert_eq!(
            err.to_string(),
            format!(
                "This PSBT would replace a transaction that pays the frozen coin of {} sats at \
                 {} {} … {} {}, ending the freeze. To sign this PSBT, unfreeze the coin on the \
                 Coins page.",
                group_digits(change_value),
                &change_address[..4],
                &change_address[4..8],
                &change_address[n - 8..n - 4],
                &change_address[n - 4..],
            )
        );

        f.wallet
            .set_coin_frozen(f.master_appkey, change, false)
            .unwrap();
        f.wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("the replacement PSBT is accepted once the coin is unfrozen");
    }

    /// A mixed-input PSBT with a finalized foreign non-Taproot input carries a non-empty
    /// `script_sig` once broadcast, giving the broadcast transaction a different txid from
    /// `TransactionTemplate::txid()`. Re-importing or re-signing that same PSBT after its change
    /// is frozen must not treat the transaction as replacing itself, while a real RBF replacement
    /// of the same inputs is still refused.
    #[test]
    fn a_mixed_input_psbt_with_a_foreign_script_sig_is_not_treated_as_a_replacement_of_itself() {
        let mut f = Fixture::new();
        let path = BitcoinBip32Path::external(NormalIndex::new(3).unwrap());
        let coin = f.fund(3, 500_000, 100);
        let foreign_coin = OutPoint::new(bitcoin::Txid::from_byte_array([9; 32]), 0);
        let redeem_script =
            bitcoin::ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array([0x11; 20]));
        let foreign_spk = bitcoin::ScriptBuf::new_p2sh(&redeem_script.script_hash());
        let foreign_script_sig = bitcoin::ScriptBuf::builder()
            .push_slice(bitcoin::script::PushBytesBuf::try_from(redeem_script.to_bytes()).unwrap())
            .into_script();
        let foreign_witness =
            bitcoin::Witness::from_slice(&[[0x30u8; 72].as_slice(), [0x02u8; 33].as_slice()]);
        let change_spk = crate::bitcoin::peek_spk(
            f.master_appkey,
            BitcoinBip32Path::internal(NormalIndex::ZERO),
        );

        let fingerprint = f
            .master_appkey
            .derive_appkey(AppTweakKind::Bitcoin)
            .fingerprint();
        let internal_key: XOnlyPublicKey = AppTweak::Bitcoin(path)
            .derive_xonly_key(&f.master_appkey.to_xpub())
            .into();
        let derivation: DerivationPath = path
            .path_segments_from_bitcoin_appkey()
            .map(|i| ChildNumber::from_normal_idx(i).expect("a wallet path is unhardened"))
            .collect();

        let mut psbt = Psbt::from_unsigned_tx(bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![
                TxIn {
                    previous_output: coin,
                    sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                    ..Default::default()
                },
                TxIn {
                    previous_output: foreign_coin,
                    sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                    ..Default::default()
                },
            ],
            output: vec![
                TxOut {
                    value: Amount::from_sat(450_000),
                    script_pubkey: change_spk,
                },
                TxOut {
                    value: Amount::from_sat(200_000),
                    script_pubkey: f.recipient.script_pubkey(),
                },
            ],
        })
        .unwrap();
        psbt.inputs[0].witness_utxo = Some(TxOut {
            value: Amount::from_sat(500_000),
            script_pubkey: crate::bitcoin::peek_spk(f.master_appkey, path),
        });
        psbt.inputs[0].tap_internal_key = Some(internal_key);
        psbt.inputs[0].tap_key_origins =
            [(internal_key, (vec![], (fingerprint, derivation)))].into();
        psbt.inputs[1].witness_utxo = Some(TxOut {
            value: Amount::from_sat(160_000),
            script_pubkey: foreign_spk,
        });
        psbt.inputs[1].final_script_sig = Some(foreign_script_sig.clone());
        psbt.inputs[1].final_script_witness = Some(foreign_witness.clone());

        let template = f
            .wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("initial import of the mixed-input PSBT succeeds");

        let mut broadcast_tx = psbt.unsigned_tx.clone();
        broadcast_tx.input[0].witness = bitcoin::Witness::from_slice(&[[7u8; 64]]);
        broadcast_tx.input[1].script_sig = foreign_script_sig;
        broadcast_tx.input[1].witness = foreign_witness;
        assert_ne!(
            broadcast_tx.compute_txid(),
            template.txid(),
            "the finalized foreign scriptSig gives the broadcast transaction a different txid"
        );
        let change = OutPoint::new(broadcast_tx.compute_txid(), 0);
        let deliver_unconfirmed =
            |wallet: &mut CoordSuperWallet, tx: bitcoin::Transaction, seen_at: u64| {
                let txid = tx.compute_txid();
                let mut tx_update = TxUpdate::default();
                tx_update.txs = vec![Arc::new(tx)];
                tx_update.seen_ats = [(txid, seen_at)].into();
                wallet
                    .apply_update(bdk_electrum_streaming::Update {
                        tx_update,
                        last_active_indices: Default::default(),
                        chain_update: None,
                    })
                    .unwrap();
            };
        deliver_unconfirmed(&mut f.wallet, broadcast_tx, 1_700_000_060);
        f.freeze(change);

        f.wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("re-importing the same mixed-input PSBT does not replace itself");
        assert_eq!(
            f.wallet.frozen_replaced_coin(&template),
            None,
            "re-signing the same mixed-input template does not replace itself"
        );

        // Even when an older replaced transaction also sits in `outspends(coin)` so the check
        // enters the canonical walk, the canonical broadcast transaction still matches the same
        // template and is not treated as a conflict.
        let earlier = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: coin,
                sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(499_000),
                script_pubkey: f.recipient.script_pubkey(),
            }],
        };
        deliver_unconfirmed(&mut f.wallet, earlier, 1_700_000_000);
        f.wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("canonical walk still recognizes the same mixed-input PSBT");
        assert_eq!(
            f.wallet.frozen_replaced_coin(&template),
            None,
            "canonical walk still recognizes the same mixed-input template"
        );

        let mut rbf_psbt = psbt.clone();
        rbf_psbt.unsigned_tx.output[0].value = Amount::from_sat(449_000);
        let err = f
            .wallet
            .template_from_psbt(&rbf_psbt, f.master_appkey)
            .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "This PSBT would replace a transaction that pays the frozen coin of 450,000 sats \
                 at "
            ),
            "got: {err}"
        );
        let rbf_template = TransactionTemplate::from_psbt(&rbf_psbt, &[f.master_appkey]).unwrap();
        assert_eq!(
            f.wallet
                .frozen_replaced_coin(&rbf_template)
                .map(|frozen| frozen.outpoint),
            Some(change),
            "a real RBF replacement of the mixed-input transaction is still refused"
        );
    }

    /// The check covers every input, not just the first: a frozen coin second in line is found.
    #[test]
    fn a_psbt_whose_second_input_is_frozen_is_refused() {
        let mut f = Fixture::new();
        let first = f.fund(3, 500_000, 100);
        let second = f.fund(4, 200_000, 101);
        let at = |index| BitcoinBip32Path::external(NormalIndex::new(index).unwrap());
        let psbt = f.psbt_spending(&[
            PsbtInput {
                coin: first,
                path: at(3),
                value: 500_000,
                claimed: true,
            },
            PsbtInput {
                coin: second,
                path: at(4),
                value: 200_000,
                claimed: true,
            },
        ]);

        f.freeze(second);
        let err = f
            .wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("This PSBT spends the frozen coin of 200,000 sats at "),
            "got: {err}"
        );
    }

    /// Nor only the inputs this key signs. A PSBT that leaves a frozen coin unclaimed — so the key
    /// would sign only the rest — still builds a transaction that spends the coin and links it.
    #[test]
    fn a_psbt_is_refused_for_a_frozen_coin_the_key_does_not_sign() {
        let mut f = Fixture::new();
        let signed = f.fund(3, 500_000, 100);
        let unsigned = f.fund(4, 200_000, 101);
        let at = |index| BitcoinBip32Path::external(NormalIndex::new(index).unwrap());
        let psbt = f.psbt_spending(&[
            PsbtInput {
                coin: signed,
                path: at(3),
                value: 500_000,
                claimed: true,
            },
            PsbtInput {
                coin: unsigned,
                path: at(4),
                value: 200_000,
                claimed: false,
            },
        ]);
        let template = f
            .wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .expect("one input is ours to sign");
        assert!(
            template.inputs()[1].owner().local_owner().is_none(),
            "the unclaimed input is read as one this key does not sign"
        );

        f.freeze(unsigned);
        let err = f
            .wallet
            .template_from_psbt(&psbt, f.master_appkey)
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("This PSBT spends the frozen coin of 200,000 sats at "),
            "got: {err}"
        );
    }

    /// Starting to sign is the last step before the device does, and a transaction can be built —
    /// committed here, or read from a PSBT — before a coin it spends is frozen. So starting asks
    /// the same question of the finished transaction: which of its coins, if any, is frozen now.
    #[test]
    fn a_built_transaction_names_a_coin_frozen_after_it_was_built() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let coin = f.fund(1, 500_000, 101);
        let plan = f.plan_from([coin], Some(10_000), 1.0).unwrap();
        let template = f.wallet.commit_send(&plan, []).unwrap();
        assert_eq!(f.wallet.frozen_input(&template), None);

        f.freeze(coin);
        let frozen = f
            .wallet
            .frozen_input(&template)
            .expect("the coin is frozen");
        assert_eq!(frozen.outpoint, coin);
        assert_eq!(
            frozen.shown_as.map(|(value, _)| value),
            Some(500_000),
            "named by the wallet's own record of the coin"
        );

        f.wallet
            .set_coin_frozen(f.master_appkey, coin, false)
            .unwrap();
        assert_eq!(f.wallet.frozen_input(&template), None);
    }

    /// A refusal names the coin the way the coin list does — its value and the two ends of its
    /// address — because that list is where the user goes to unfreeze it, and it never shows an
    /// outpoint. Only a coin whose transaction the wallet has lost falls back to its outpoint.
    #[test]
    fn a_frozen_coin_is_named_the_way_the_coin_list_shows_it() {
        use crate::bitcoin::coins::FrozenSpend;
        let outpoint = OutPoint {
            txid: bitcoin::Txid::from_byte_array([7; 32]),
            vout: 1,
        };
        let address = bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .require_network(NETWORK)
            .unwrap();
        let named = |value| FrozenSpend {
            outpoint,
            shown_as: Some((value, address.clone())),
        };

        assert_eq!(
            named(1_234_567).to_string(),
            "1,234,567 sats at bc1q w508 … 7kv8 f3t4"
        );
        assert_eq!(named(330).to_string(), "330 sats at bc1q w508 … 7kv8 f3t4");
        assert_eq!(
            FrozenSpend {
                outpoint,
                shown_as: None
            }
            .to_string(),
            outpoint.to_string()
        );
    }

    /// Automatic selection never reaches for a frozen coin, even when it is the only coin that
    /// could pay: the user is told the balance is short rather than having the coin spent.
    #[test]
    fn a_frozen_coin_is_never_chosen_automatically() {
        let mut f = Fixture::new();
        let small = f.fund(0, 100_000, 100);
        let large = f.fund(1, 1_000_000, 101);
        f.plan(500_000);

        f.freeze(large);
        f.try_plan(500_000)
            .expect_err("only the frozen coin could pay this");
        let plan = f.plan(50_000);
        assert_eq!(
            plan.selected_outpoints().collect::<Vec<_>>(),
            vec![small],
            "the coin left to spend pays"
        );
    }

    /// Send max is the unfrozen coins' max: the figure the amount field offers and the plan that
    /// pays it both leave the frozen coin out, so the two still agree.
    #[test]
    fn send_max_and_the_spendable_figure_leave_a_frozen_coin_out() {
        let mut f = Fixture::new();
        let kept = f.fund(0, 100_000, 100);
        let frozen = f.fund(1, 1_000_000, 101);
        let available = |f: &mut Fixture| {
            f.wallet.calculate_avaliable_value(
                f.master_appkey,
                [f.recipient.clone()],
                1.0,
                None,
                &CoinChoice::Automatic,
            )
        };
        let before = available(&mut f);

        f.freeze(frozen);
        let after = available(&mut f);
        assert!(
            after < 100_000 && before - after > 1_000_000 - 100,
            "the figure drops by the frozen coin and its input cost: {before} -> {after}"
        );

        let plan = f.plan_max();
        assert_eq!(plan.selected_outpoints().collect::<Vec<_>>(), vec![kept]);
        assert_eq!(plan.recipient_value(0), Some(after as u64));
    }

    /// Freezing a coin a restore would miss is the user's call about that coin, and both rescue
    /// paths respect it. An ordinary send does not force it, the nudge does not count it, and the
    /// nudge's remedy does not move it: a nudge its remedy cannot clear would never go away.
    #[test]
    fn a_frozen_stranded_coin_is_neither_forced_nor_nudged() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let stranded = f.fund(21, 500_000, 101);
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (1, 500_000)
        );

        f.freeze(stranded);
        assert!(!f.plan(10_000).selected_outpoints().any(|op| op == stranded));
        assert_eq!(
            f.wallet.gap_stranded_value(f.master_appkey, NUDGE_BAR),
            (0, 0)
        );
        assert_eq!(
            refusal(&f.plan_stranded(10.0).unwrap_err()),
            ConsolidateError::TooFewCoins { held: 0 },
            "and the rescue has nothing to move"
        );
    }

    /// "Merge coins" means the coins the user lets the wallet move. The menu's count is the same
    /// set, so it does not offer to merge two coins when one of them is frozen.
    #[test]
    fn whole_wallet_consolidation_leaves_a_frozen_coin_alone() {
        let mut f = Fixture::new();
        let a = f.fund(0, 1_000_000, 100);
        let b = f.fund(1, 500_000, 101);
        let frozen = f.fund(2, 700_000, 102);
        f.freeze(frozen);

        assert_eq!(f.wallet.utxo_count(f.master_appkey), 2);
        assert_eq!(
            f.plan_all(10.0)
                .unwrap()
                .selected_outpoints()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([a, b])
        );
    }

    /// A consolidation picks its own coins, so a freeze holds by those coins never being picked,
    /// even the largest under a cap. A frozen coin is gone before the cap applies: it takes no
    /// place under the cap, and it is not among the coins a capped merge counts itself against.
    #[test]
    fn no_consolidation_spends_a_frozen_coin_even_under_a_cap() {
        let mut f = Fixture::new();
        let frozen = f.fund(0, 3_000_000, 100);
        let large = f.fund(1, 2_000_000, 101);
        let medium = f.fund(2, 1_000_000, 102);
        let small = f.fund(3, 500_000, 103);
        let frozen_stranded = f.fund(30, 4_000_000, 104);
        f.freeze(frozen);
        f.freeze(frozen_stranded);

        let capped = f
            .wallet
            .plan_consolidate_wallet(f.master_appkey, 10.0, Some(2))
            .unwrap();
        assert_eq!(
            capped.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([large, medium]),
            "the two largest coins the user lets the wallet move"
        );
        let uncapped = f.plan_all(10.0).unwrap();
        assert_eq!(
            uncapped.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([large, medium, small]),
            "merging 2 of 3 coins, not 2 of 5"
        );
        assert_eq!(
            refusal(&f.plan_stranded(10.0).unwrap_err()),
            ConsolidateError::TooFewCoins { held: 0 }
        );
    }

    /// Coin control's whole promise: the transaction spends the coins the user chose, all of them
    /// and nothing else — here two coins where lowest-fee selection would spend one. Dropping a
    /// named coin or adding an unnamed one would each link coins the user did not mean to link.
    #[test]
    fn a_manual_choice_spends_exactly_the_named_coins() {
        let mut f = Fixture::new();
        let unnamed = f.fund(0, 1_000_000, 100);
        let a = f.fund(1, 60_000, 101);
        let b = f.fund(2, 50_000, 102);
        assert_eq!(f.plan(20_000).input_count(), 1, "one coin pays this");

        let plan = f.plan_from([a, b], Some(20_000), 1.0).unwrap();
        assert_eq!(
            plan.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([a, b])
        );
        assert!(!plan.selected_outpoints().any(|op| op == unnamed));
        assert!(
            plan.change_value().is_some(),
            "the rest comes back as change"
        );
    }

    /// Send max from a manual choice is the named coins' total less the fee for spending all of
    /// them, with no change. That includes a coin worth less than its own input cost: automatic
    /// send max skips such a coin, but here the user named it, and leaving it behind would break
    /// the promise above.
    #[test]
    fn a_manual_send_max_spends_every_named_coin_and_nothing_else() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let a = f.fund(1, 100_000, 101);
        let dust = f.fund(2, 300, 102); // ~575 sats of input cost at 10 sat/vB

        // The fee for both inputs and the one output at 10 sat/vB, priced from the transaction's
        // shape alone rather than from the spendable figure the plan itself is built on.
        let fee = {
            let candidates = [100_000, 300].map(|value| Candidate {
                input_count: 1,
                value,
                weight: TR_KEYSPEND_TXIN_WEIGHT,
                is_segwit: true,
            });
            let mut cs = CoinSelector::new(&candidates);
            cs.select_all();
            let recipient = TxOut {
                value: Amount::ZERO,
                script_pubkey: f.recipient.script_pubkey(),
            };
            cs.implied_fee(
                Target {
                    fee: TargetFee::from_feerate(FeeRate::from_sat_per_vb(10.0)),
                    outputs: TargetOutputs::fund_outputs([(recipient.weight().to_wu(), 0)]),
                },
                DrainWeights::NONE,
            )
        };

        let plan = f.plan_from([a, dust], None, 10.0).unwrap();
        assert_eq!(
            plan.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([a, dust])
        );
        assert_eq!(plan.change_value(), None);
        assert_eq!(plan.fee(), fee, "the fee for spending both coins, no more");
        assert_eq!(plan.recipient_value(0), Some(100_300 - fee));
        assert_eq!(
            f.available_from([a, dust], 10.0, None),
            (100_300 - fee) as i64,
            "the amount field offers what the plan pays"
        );
    }

    /// The plan is what the user reviews; the committed template is what the device signs. Between
    /// the two the inputs are looked up again, so the template is checked here directly: exactly
    /// the chosen coins, each once, paying exactly the fee the plan showed.
    #[test]
    fn a_committed_manual_choice_spends_exactly_the_named_coins() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let a = f.fund(1, 60_000, 101);
        let b = f.fund(2, 50_000, 102);

        let plan = f.plan_from([a, b], Some(20_000), 1.0).unwrap();
        let template = f.wallet.commit_send(&plan, []).unwrap();

        let spent: Vec<OutPoint> = template
            .inputs()
            .iter()
            .map(|input| input.outpoint())
            .collect();
        assert_eq!(spent.len(), 2, "each chosen coin once");
        assert_eq!(
            spent.into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([a, b])
        );

        // Two inputs, the recipient and change at 1 sat/vB, priced from the shape alone.
        let fee = {
            let candidates = [60_000, 50_000].map(|value| Candidate {
                input_count: 1,
                value,
                weight: TR_KEYSPEND_TXIN_WEIGHT,
                is_segwit: true,
            });
            let mut cs = CoinSelector::new(&candidates);
            cs.select_all();
            let recipient = TxOut {
                value: Amount::from_sat(20_000),
                script_pubkey: f.recipient.script_pubkey(),
            };
            cs.implied_fee(
                Target {
                    fee: TargetFee::from_feerate(FeeRate::from_sat_per_vb(1.0)),
                    outputs: TargetOutputs::fund_outputs([(recipient.weight().to_wu(), 20_000)]),
                },
                DrainWeights::TR_KEYSPEND,
            )
        };
        assert_eq!(plan.fee(), fee);
        assert_eq!(template.fee(), Some(fee), "the fee signed is the fee shown");
    }

    /// A fixed amount from a manual choice, right at the change threshold. The wallet's change
    /// policy (bdk_coin_select's `min_value_and_waste`) makes change only when, after paying for
    /// its own output, it would hold more than the output's waste: 430 sats to add the output at
    /// 10 sat/vB plus 575 to spend it later at the 10 sat/vB long-term rate this fixture's graph
    /// implies — 1,005 sats. At exactly that figure the remainder goes to the fee; one sat more
    /// and it comes back as change. This pins the manual path to that policy, not the policy's
    /// economics. Either way only the chosen coin is spent.
    #[test]
    fn a_manual_send_at_the_change_threshold() {
        const CHANGE_THRESHOLD: u64 = 1_005;
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let coin = f.fund(1, 100_000, 101);

        // One input, the recipient and a change output at 10 sat/vB.
        let fee_with_change = {
            let candidates = [Candidate {
                input_count: 1,
                value: 100_000,
                weight: TR_KEYSPEND_TXIN_WEIGHT,
                is_segwit: true,
            }];
            let mut cs = CoinSelector::new(&candidates);
            cs.select_all();
            let recipient = TxOut {
                value: Amount::ZERO,
                script_pubkey: f.recipient.script_pubkey(),
            };
            cs.implied_fee(
                Target {
                    fee: TargetFee::from_feerate(FeeRate::from_sat_per_vb(10.0)),
                    outputs: TargetOutputs::fund_outputs([(recipient.weight().to_wu(), 0)]),
                },
                DrainWeights::TR_KEYSPEND,
            )
        };

        // Change here would be exactly the threshold, and the policy wants more than that.
        let at_threshold = 100_000 - fee_with_change - CHANGE_THRESHOLD;
        let plan = f.plan_from([coin], Some(at_threshold), 10.0).unwrap();
        assert_eq!(plan.selected_outpoints().collect::<Vec<_>>(), vec![coin]);
        assert_eq!(plan.change_value(), None);
        assert_eq!(
            plan.fee(),
            100_000 - at_threshold,
            "the remainder is absorbed into the fee"
        );

        let plan = f.plan_from([coin], Some(at_threshold - 1), 10.0).unwrap();
        assert_eq!(plan.selected_outpoints().collect::<Vec<_>>(), vec![coin]);
        assert_eq!(plan.change_value(), Some(CHANGE_THRESHOLD + 1));
        assert_eq!(plan.fee(), fee_with_change);
    }

    /// The other floor under change: a change output must be worth relaying. Where change is cheap
    /// to make and to spend later — a 1 sat/vB send, in a wallet whose priced history paid about
    /// that — the waste rule above allows change far smaller than the 330-sat dust limit for a
    /// taproot output, and only the dust limit stops it. A remainder of 200 or 329 sats goes to the
    /// fee; one of 331 comes back as change, which also shows the waste rule is not what decides
    /// here.
    #[test]
    fn change_below_the_dust_limit_is_never_made() {
        let mut f = Fixture::new();
        let funded = f.fund(0, 100_000, 100);
        // A transaction whose fee the wallet can price, paid at 1 sat/vB, so the long-term rate it
        // guesses from its history is low and so is the waste rule's figure.
        let earlier = f.plan_from([funded], Some(10_000), 1.0).unwrap();
        let tx = f
            .wallet
            .commit_send(&earlier, [])
            .unwrap()
            .to_rust_bitcoin_tx();
        f.wallet.broadcast_success(tx.clone());
        // Its change, the first output a commit writes.
        let coin = OutPoint {
            txid: tx.compute_txid(),
            vout: 0,
        };
        let value = earlier.change_value().unwrap();

        // One input, the recipient and a change output at 1 sat/vB.
        let fee_with_change = {
            let candidates = [Candidate {
                input_count: 1,
                value,
                weight: TR_KEYSPEND_TXIN_WEIGHT,
                is_segwit: true,
            }];
            let mut cs = CoinSelector::new(&candidates);
            cs.select_all();
            let recipient = TxOut {
                value: Amount::ZERO,
                script_pubkey: f.recipient.script_pubkey(),
            };
            cs.implied_fee(
                Target {
                    fee: TargetFee::from_feerate(FeeRate::from_sat_per_vb(1.0)),
                    outputs: TargetOutputs::fund_outputs([(recipient.weight().to_wu(), 0)]),
                },
                DrainWeights::TR_KEYSPEND,
            )
        };
        let paying = |remainder: u64| value - fee_with_change - remainder;

        for remainder in [200, TR_DUST_RELAY_MIN_VALUE - 1] {
            let plan = f.plan_from([coin], Some(paying(remainder)), 1.0).unwrap();
            assert_eq!(
                plan.change_value(),
                None,
                "{remainder} sats of change would be dust"
            );
            assert_eq!(plan.fee(), value - paying(remainder));
        }
        let above = TR_DUST_RELAY_MIN_VALUE + 1;
        let plan = f.plan_from([coin], Some(paying(above)), 1.0).unwrap();
        assert_eq!(plan.change_value(), Some(above));
    }

    /// The gap-stranded rescue is something the wallet does on its own initiative, so it rides
    /// automatic sends only. Forcing a stranded coin into a manual choice would link it to coins
    /// the user deliberately kept apart from it.
    #[test]
    fn a_manual_choice_forces_no_gap_stranded_coin() {
        let mut f = Fixture::new();
        let chosen = f.fund(0, 1_000_000, 100);
        let stranded = f.fund(21, 500_000, 101);
        assert!(
            f.plan(10_000).selected_outpoints().any(|op| op == stranded),
            "an automatic send rescues it"
        );

        let plan = f.plan_from([chosen], Some(10_000), 1.0).unwrap();
        assert_eq!(plan.selected_outpoints().collect::<Vec<_>>(), vec![chosen]);
    }

    /// A choice made from a coin list the wallet has since moved past — a coin spent elsewhere, or
    /// one that was never ours — is refused, and refused as a coin problem naming the coin, so the
    /// app sends the user back to the list rather than calling it a short balance.
    #[test]
    fn a_manual_choice_naming_a_coin_the_wallet_does_not_hold_is_refused() {
        let mut f = Fixture::new();
        let spent = f.fund(0, 1_000_000, 100);
        f.fund(1, 1_000_000, 101);
        let plan = f.plan_from([spent], Some(10_000), 1.0).unwrap();
        let tx = f
            .wallet
            .commit_send(&plan, [])
            .unwrap()
            .to_rust_bitcoin_tx();
        f.wallet.broadcast_success(tx);
        let stranger = OutPoint {
            txid: bitcoin::Txid::from_byte_array([7; 32]),
            vout: 0,
        };

        for coin in [spent, stranger] {
            let err = f.plan_from([coin], Some(10_000), 1.0).unwrap_err();
            assert_eq!(
                err.downcast_ref::<UnspendableCoin>(),
                Some(&UnspendableCoin::NotHeld(coin)),
                "got: {err}"
            );
        }
    }

    #[test]
    fn a_manual_choice_naming_a_frozen_coin_is_refused() {
        let mut f = Fixture::new();
        let a = f.fund(0, 1_000_000, 100);
        let frozen = f.fund(1, 1_000_000, 101);
        f.freeze(frozen);

        let err = f.plan_from([a, frozen], Some(10_000), 1.0).unwrap_err();
        assert_eq!(
            err.downcast_ref::<UnspendableCoin>(),
            Some(&UnspendableCoin::Frozen(frozen)),
            "got: {err}"
        );
    }

    /// The send form's question while the user is still choosing: has a chosen coin gone away?
    /// Asked before any amount is planned, so the form can say a coin was spent or frozen instead
    /// of blaming an amount the remaining coins cannot cover — and named coin by coin, the same
    /// refusal planning gives.
    #[test]
    fn a_coin_choice_is_checked_coin_by_coin() {
        let mut f = Fixture::new();
        let kept = f.fund(0, 1_000_000, 100);
        let frozen = f.fund(1, 500_000, 101);
        let spent = f.fund(2, 300_000, 102);
        f.freeze(frozen);
        let plan = f.plan_from([spent], Some(10_000), 1.0).unwrap();
        let tx = f
            .wallet
            .commit_send(&plan, [])
            .unwrap()
            .to_rust_bitcoin_tx();
        f.wallet.broadcast_success(tx);

        let check = |f: &mut Fixture, coins: CoinChoice| {
            f.wallet.check_coin_choice(f.master_appkey, &coins)
        };
        let manual = |coins: &[OutPoint]| CoinChoice::Manual(coins.iter().copied().collect());
        assert_eq!(check(&mut f, CoinChoice::Automatic), Ok(()));
        assert_eq!(check(&mut f, manual(&[kept])), Ok(()));
        assert_eq!(
            check(&mut f, manual(&[])),
            Err(UnspendableCoin::NoneChosen),
            "the same refusal planning gives an empty choice"
        );
        assert_eq!(
            check(&mut f, manual(&[kept, frozen])),
            Err(UnspendableCoin::Frozen(frozen))
        );
        assert_eq!(
            check(&mut f, manual(&[kept, spent])),
            Err(UnspendableCoin::NotHeld(spent))
        );
    }

    /// Spending nothing is not a choice the wallet can carry out, and reading it as "automatic"
    /// here would spend coins nobody chose. The app turns an empty selection into automatic
    /// before it gets this far; the wallet refuses rather than guess.
    #[test]
    fn an_empty_manual_choice_is_refused() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);

        let err = f.plan_from([], Some(10_000), 1.0).unwrap_err();
        assert_eq!(
            err.downcast_ref::<UnspendableCoin>(),
            Some(&UnspendableCoin::NoneChosen),
            "a choice to fix, like any other, not a short balance: {err}"
        );
    }

    /// Coins that cannot pay are a short balance, not a bad choice: the refusal is the ordinary
    /// one, so the app words it as exceeding the chosen coins rather than as a coin gone missing.
    #[test]
    fn a_manual_choice_too_small_to_pay_is_a_short_balance() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let small = f.fund(1, 10_000, 101);

        // 9,950 is under the coin's value but not under its value less the fee.
        let err = f.plan_from([small], Some(9_950), 1.0).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<SelectCoinsError>(),
                Some(SelectCoinsError::InsufficientFunds(_))
            ),
            "got: {err}"
        );
    }

    /// The spendable figure is the amount field's live hint while the user is still choosing, so
    /// it skips a named coin that can no longer be spent instead of failing outright. Planning is
    /// where the choice is held to account, and it refuses that coin by name.
    #[test]
    fn the_spendable_figure_skips_a_named_coin_that_can_no_longer_be_spent() {
        let mut f = Fixture::new();
        let a = f.fund(0, 100_000, 100);
        let frozen = f.fund(1, 1_000_000, 101);
        let stranger = OutPoint {
            txid: bitcoin::Txid::from_byte_array([7; 32]),
            vout: 0,
        };
        f.freeze(frozen);

        assert_eq!(
            f.available_from([a, frozen, stranger], 1.0, None),
            f.available_from([a], 1.0, None)
        );
        assert!(f.available_from([a], 1.0, None) > 0);
        f.plan_from([a, frozen], None, 1.0)
            .expect_err("planning holds the choice to account");
    }

    /// A plan can outlive a freeze the same way it can outlive a sync. Committing is the last
    /// moment before signing, so the freeze is checked there too, before anything is allocated.
    #[test]
    fn a_coin_frozen_after_planning_cannot_be_committed() {
        let mut f = Fixture::new();
        let coin = f.fund(0, 1_000_000, 100);
        let plan = f.plan(10_000);

        f.freeze(coin);
        let err = f.wallet.commit_send(&plan, []).unwrap_err();
        assert!(
            err.to_string().contains(&format!("{coin} is frozen")),
            "got: {err}"
        );
        assert_eq!(
            f.last_revealed_internal(),
            None,
            "a refused commit must not allocate"
        );
    }

    /// Freezing names a coin the user can see, so an outpoint this key does not hold — a stale
    /// list, or another key's coin in the same database — is refused rather than stored as a
    /// freeze nothing will ever display. Lifting one restricts nothing, so it never fails.
    #[test]
    fn only_a_held_coin_can_be_frozen_but_anything_can_be_unfrozen() {
        let mut f = Fixture::new();
        let coin = f.fund(0, 1_000_000, 100);
        let stranger = OutPoint {
            txid: bitcoin::Txid::from_byte_array([7; 32]),
            vout: 0,
        };

        let err = f
            .wallet
            .set_coin_frozen(f.master_appkey, stranger, true)
            .expect_err("the wallet holds no such coin");
        assert!(
            err.to_string().contains("not an unspent coin"),
            "got: {err}"
        );

        let other_key = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        f.wallet
            .set_coin_frozen(other_key, coin, true)
            .expect_err("the coin is this fixture's key's, not the other one's");
        assert!(!f.is_listed_frozen(coin));

        f.wallet
            .set_coin_frozen(f.master_appkey, stranger, false)
            .expect("unfreezing what was never frozen is a no-op");
    }

    /// A manual choice is spent whole, so one the devices could not sign whole is refused rather
    /// than trimmed to the cap: dropping a chosen coin would break coin control's promise. It is
    /// refused as the input limit it hits, not as a short balance, for a fixed amount and for
    /// send max alike, and the amount field offers nothing to send from it. A choice that also
    /// names a frozen coin is refused for that coin first, since the choice needs fixing anyway.
    #[test]
    fn a_manual_choice_over_the_cap_is_refused_as_the_input_limit() {
        let mut f = Fixture::new();
        let coins = [
            f.fund(0, 1_000_000, 100),
            f.fund(1, 1_000_000, 101),
            f.fund(2, 1_000_000, 102),
        ];
        let manual = CoinChoice::Manual(coins.into());

        for sats in [Some(10_000), None] {
            let err = f.plan_with(manual.clone(), sats, 1.0, Some(2)).unwrap_err();
            assert_eq!(
                err.downcast_ref::<SelectCoinsError>(),
                Some(&SelectCoinsError::InputLimitExceeded { max_inputs: 2 }),
                "{sats:?}: got {err}"
            );
        }
        assert_eq!(f.available_from(coins, 1.0, Some(2)), 0);
        assert!(f.available_from(coins, 1.0, None) > 0);

        let frozen = f.fund(3, 1_000_000, 103);
        f.freeze(frozen);
        let named = CoinChoice::Manual([coins[0], coins[1], frozen].into());
        let err = f.plan_with(named, Some(10_000), 1.0, Some(2)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<UnspendableCoin>(),
            Some(&UnspendableCoin::Frozen(frozen))
        );
    }

    /// At the cap a manual choice plans as usual: every chosen coin, for a fixed amount and for
    /// send max.
    #[test]
    fn a_manual_choice_at_the_cap_plans() {
        let mut f = Fixture::new();
        f.fund(0, 1_000_000, 100);
        let a = f.fund(1, 600_000, 101);
        let b = f.fund(2, 500_000, 102);
        let manual = CoinChoice::Manual([a, b].into());

        for sats in [Some(10_000), None] {
            let plan = f.plan_with(manual.clone(), sats, 1.0, Some(2)).unwrap();
            assert_eq!(
                plan.selected_outpoints().collect::<BTreeSet<_>>(),
                BTreeSet::from([a, b]),
                "{sats:?}"
            );
        }
        assert!(f.available_from([a, b], 1.0, Some(2)) > 1_000_000);
    }

    /// Automatic selection leaves frozen coins out before it applies the cap, so a frozen coin
    /// never takes a place under it. Here the frozen coin is the largest: had it been counted
    /// among the two largest and dropped after, the capped selection would have one coin left and
    /// could not pay. Send max and the spendable figure are capped the same way.
    #[test]
    fn automatic_selection_skips_frozen_coins_before_capping() {
        let mut f = Fixture::new();
        let frozen = f.fund(0, 3_000_000, 100);
        let large = f.fund(1, 700_000, 101);
        let medium = f.fund(2, 600_000, 102);
        for i in 3..6 {
            f.fund(i, 100_000, 100 + i);
        }
        f.freeze(frozen);

        let plan = f
            .plan_with(CoinChoice::Automatic, Some(1_200_000), 1.0, Some(2))
            .unwrap();
        assert_eq!(
            plan.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([large, medium])
        );

        let max = f
            .plan_with(CoinChoice::Automatic, None, 1.0, Some(2))
            .unwrap();
        assert_eq!(
            max.selected_outpoints().collect::<BTreeSet<_>>(),
            BTreeSet::from([large, medium])
        );
        let available = f.wallet.calculate_avaliable_value(
            f.master_appkey,
            [f.recipient.clone()],
            1.0,
            Some(2),
            &CoinChoice::Automatic,
        );
        assert_eq!(max.recipient_value(0), Some(available as u64));
    }

    /// A chosen coin that has since been frozen or spent is skipped by the spendable figure, but
    /// it still counts against the cap: the choice as made spends every coin it names, so the
    /// figure must not offer a send that dropping the gone coin would make room for.
    #[test]
    fn a_chosen_coin_gone_since_still_counts_against_the_cap() {
        let mut f = Fixture::new();
        let a = f.fund(0, 1_000_000, 100);
        let b = f.fund(1, 1_000_000, 101);
        let gone = f.fund(2, 1_000_000, 102);
        f.freeze(gone);

        assert_eq!(f.available_from([a, b, gone], 1.0, Some(2)), 0);
        assert!(f.available_from([a, b, gone], 1.0, Some(3)) > 1_000_000);
    }

    /// The figure with nothing frozen is what automatic send max would pay if the user unfroze
    /// everything: the same number the wallet offered before the freeze. A form compares it with
    /// the ordinary figure to tell an amount only frozen coins could cover from a short balance.
    #[test]
    fn the_figure_if_unfrozen_is_what_the_wallet_offered_before_the_freeze() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let frozen = f.fund(1, 1_000_000, 101);
        let figures = |f: &mut Fixture| {
            let recipient = [f.recipient.clone()];
            (
                f.wallet.calculate_avaliable_value(
                    f.master_appkey,
                    recipient.clone(),
                    1.0,
                    None,
                    &CoinChoice::Automatic,
                ),
                f.wallet
                    .calculate_avaliable_value_if_unfrozen(f.master_appkey, recipient, 1.0),
            )
        };
        let (before, before_if_unfrozen) = figures(&mut f);
        assert_eq!(before, before_if_unfrozen, "nothing is frozen yet");

        f.freeze(frozen);
        let (after, after_if_unfrozen) = figures(&mut f);
        assert!(after < 100_000, "the frozen coin is held back: {after}");
        assert_eq!(after_if_unfrozen, before);
    }

    /// A dust attack pays an address that is already public, so the bait is a small coin on an
    /// address that has received before. The address's large first coin isn't small, so it isn't
    /// flagged.
    #[test]
    fn a_small_coin_on_a_reused_address_is_a_possible_dust_attack() {
        let mut f = Fixture::new();
        let first = f.fund(0, 100_000, 100);
        let dust = f.fund(0, 546, 101);

        assert!(f.is_listed_as_dust_attack(dust));
        assert!(!f.is_listed_as_dust_attack(first));
    }

    /// Like Sparrow, the rule doesn't look at which coin came first. Once an address is reused,
    /// every small coin on it looks the same from outside.
    #[test]
    fn every_small_coin_on_a_reused_address_is_flagged() {
        let mut f = Fixture::new();
        let first = f.fund(0, 800, 100);
        let second = f.fund(0, 546, 101);

        assert!(f.is_listed_as_dust_attack(first));
        assert!(f.is_listed_as_dust_attack(second));
    }

    /// A change address that has received twice is reused too.
    #[test]
    fn a_small_coin_on_a_reused_change_address_is_flagged() {
        let mut f = Fixture::new();
        f.fund_keychain(BitcoinAccountKeychain::internal(), 0, 100_000, 100);
        let dust = f.fund_keychain(BitcoinAccountKeychain::internal(), 0, 546, 101);

        assert!(f.is_listed_as_dust_attack(dust));
    }

    /// Bait usually arrives unconfirmed, and is flagged from the moment the wallet sees it.
    #[test]
    fn an_unconfirmed_small_coin_on_a_reused_address_is_flagged() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let dust = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            // Someone else's coin: a null prevout would make this a coinbase.
            input: vec![TxIn {
                previous_output: OutPoint {
                    txid: bitcoin::Txid::from_byte_array([7; 32]),
                    vout: 0,
                },
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(546),
                script_pubkey: crate::bitcoin::peek_spk(
                    f.master_appkey,
                    BitcoinBip32Path::external(NormalIndex::ZERO),
                ),
            }],
        };
        let coin = OutPoint {
            txid: dust.compute_txid(),
            vout: 0,
        };
        f.wallet.broadcast_success(dust);

        assert!(f.is_listed_as_dust_attack(coin));
    }

    /// The address was public the moment its first coin arrived, and spending that coin does not
    /// make it private again.
    #[test]
    fn an_address_whose_first_coin_is_spent_still_counts_as_reused() {
        let mut f = Fixture::new();
        let first = f.fund(0, 100_000, 100);
        let plan = f.plan_from([first], Some(10_000), 1.0).unwrap();
        let tx = f
            .wallet
            .commit_send(&plan, [])
            .unwrap()
            .to_rust_bitcoin_tx();
        f.wallet.broadcast_success(tx);
        let dust = f.fund(0, 546, 101);

        assert!(f.is_listed_as_dust_attack(dust));
    }

    #[test]
    fn the_dust_threshold_is_one_thousand_sats_inclusive() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let at = f.fund(0, 1_000, 101);
        let above = f.fund(0, 1_001, 102);

        assert!(f.is_listed_as_dust_attack(at));
        assert!(!f.is_listed_as_dust_attack(above));
    }

    /// A tiny first payment to a fresh address is just a small payment.
    #[test]
    fn a_small_coin_on_a_fresh_address_is_not_flagged() {
        let mut f = Fixture::new();
        f.fund(0, 100_000, 100);
        let small = f.fund(1, 546, 101);

        assert!(!f.is_listed_as_dust_attack(small));
    }

    /// Small change the wallet paid itself, on an address that received before, came from the
    /// wallet's own coins, so nobody outside chose to send it.
    #[test]
    fn the_wallets_own_small_change_on_a_reused_address_is_not_flagged() {
        let mut f = Fixture::new();
        let spent = f.fund_keychain(BitcoinAccountKeychain::internal(), 0, 20_000, 100);
        f.spend_paying_unannounced_change(spent, 0, 600, 101);
        let change = f
            .wallet
            .list_coins(f.master_appkey)
            .into_iter()
            .find(|coin| coin.value == 600)
            .expect("the change is listed")
            .outpoint;

        assert!(!f.is_listed_as_dust_attack(change));
    }

    /// A small payment from another wallet in the app is flagged like any other. Counting the
    /// app's other wallets as "ours" would depend on which of them were opened since launch.
    #[test]
    fn a_small_payment_from_another_wallet_in_the_app_is_flagged() {
        let mut f = Fixture::new();
        let this_wallet = f.master_appkey;
        let other_wallet =
            MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        f.wallet.list_addresses(other_wallet);
        f.master_appkey = other_wallet;
        let other_coin = f.fund(0, 50_000, 100);
        f.master_appkey = this_wallet;
        f.fund_keychain(BitcoinAccountKeychain::internal(), 0, 100_000, 101);
        // Spends the other wallet's coin and pays this wallet's used change address.
        f.spend_paying_unannounced_change(other_coin, 0, 600, 102);
        let dust = f
            .wallet
            .list_coins(this_wallet)
            .into_iter()
            .find(|coin| coin.value == 600)
            .expect("the payment is listed")
            .outpoint;

        assert!(f.is_listed_as_dust_attack(dust));
    }
}
