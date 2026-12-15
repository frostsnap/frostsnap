//! Fee bumps against a wallet fed the way a sync feeds it: bdk `TxUpdate`s carrying transactions,
//! mempool sightings and block anchors, over a `CheckPoint` chain.
//!
//! Every transaction here is sized as signed (one 64-byte signature per taproot input), so the
//! sizes and fees asserted are the ones a node would see. The shapes that recur, by signed vsize:
//! 1 input to change plus a P2WPKH payment is 142 vB, 1 input to the payment alone is 99 vB,
//! 2 inputs to change plus the payment is 200 vB, and 1 input to change alone is 111 vB.

use super::*;
use crate::bitcoin::{chain_sync::ConnectionHandler, send::test::chain_client};
use bdk_chain::{
    bitcoin::{self, hashes::Hash, BlockHash, OutPoint, Sequence},
    BlockId, CheckPoint, ConfirmationBlockTime, TxUpdate,
};
use frostsnap_core::schnorr_fun::fun::Point;
use std::{
    str::FromStr,
    sync::{Arc, Mutex},
};

const NETWORK: bitcoin::Network = bitcoin::Network::Bitcoin;

pub(super) struct Fixture {
    pub(super) wallet: CoordSuperWallet,
    _handler: ConnectionHandler,
    pub(super) key: MasterAppkey,
    blocks: Vec<BlockId>,
    next_receive: u32,
    clock: u64,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let (client, handler) = chain_client(&db);
        let key = MasterAppkey::derive_from_rootkey(Point::random(&mut rand::thread_rng()));
        let mut wallet = CoordSuperWallet::load_or_init(db, NETWORK, client).unwrap();
        wallet.list_addresses(key);
        Self {
            wallet,
            _handler: handler,
            key,
            blocks: vec![BlockId {
                height: 0,
                hash: bitcoin::constants::genesis_block(NETWORK).block_hash(),
            }],
            next_receive: 0,
            clock: 1_700_000_000,
        }
    }

    pub(super) fn receive_spk(&self, index: u32) -> ScriptBuf {
        crate::bitcoin::peek_spk(
            self.key,
            BitcoinBip32Path::external(NormalIndex::new(index).unwrap()),
        )
    }

    pub(super) fn change_spk(&self, index: u32) -> ScriptBuf {
        crate::bitcoin::peek_spk(
            self.key,
            BitcoinBip32Path::internal(NormalIndex::new(index).unwrap()),
        )
    }

    /// A payment to somebody else: P2WPKH, so it is a different size from our taproot outputs.
    pub(super) fn payment(value: u64) -> TxOut {
        let address = bitcoin::Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .require_network(NETWORK)
            .unwrap();
        TxOut {
            value: Amount::from_sat(value),
            script_pubkey: address.script_pubkey(),
        }
    }

    pub(super) fn txout(value: u64, script_pubkey: ScriptBuf) -> TxOut {
        TxOut {
            value: Amount::from_sat(value),
            script_pubkey,
        }
    }

    /// A transaction from somebody else paying `value` to our next receive address, unconfirmed.
    pub(super) fn incoming(&mut self, value: u64) -> OutPoint {
        let index = self.next_receive;
        self.next_receive += 1;
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([index as u8 + 1; 32]), 0),
                ..Default::default()
            }],
            output: vec![Self::txout(value, self.receive_spk(index))],
        };
        let txid = self.broadcast(tx);
        OutPoint::new(txid, 0)
    }

    /// A coinbase paying `value` to our next receive address, mined in a new block.
    pub(super) fn mine_to_us(&mut self, value: u64) -> OutPoint {
        let index = self.next_receive;
        self.next_receive += 1;
        let coinbase = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![Self::txout(value, self.receive_spk(index))],
        };
        // A coinbase is never in a mempool, so it arrives with its block and no sighting.
        let txid = self.deliver(coinbase, |_, _, _| {});
        self.confirm(txid);
        OutPoint::new(txid, 0)
    }

    /// A confirmed coin of `value` at our next receive address.
    pub(super) fn fund(&mut self, value: u64) -> OutPoint {
        let coin = self.incoming(value);
        self.confirm(coin.txid);
        coin
    }

    /// A transaction spending our `coins` the way the app signs one: version 2, every input
    /// signalling replaceability, a 64-byte signature each.
    pub(super) fn spend(coins: &[OutPoint], output: Vec<TxOut>) -> Transaction {
        let input = coins
            .iter()
            .map(|&previous_output| TxIn {
                previous_output,
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::from_slice(&[[7u8; 64]]),
                ..Default::default()
            })
            .collect();
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input,
            output,
        }
    }

    /// Deliver `tx` as seen in the mempool, later than everything delivered so far.
    pub(super) fn broadcast(&mut self, tx: Transaction) -> Txid {
        self.deliver(tx, |update, txid, now| {
            update.seen_ats = [(txid, now)].into();
        })
    }

    /// Deliver a foreign coin's output, as a sync delivers the prevouts of what it fetched.
    pub(super) fn know_txout(&mut self, outpoint: OutPoint, txout: TxOut) {
        let mut tx_update = TxUpdate::default();
        tx_update.txouts = [(outpoint, txout)].into();
        self.apply(tx_update);
    }

    /// Mine `txid` in a new block.
    pub(super) fn confirm(&mut self, txid: Txid) {
        let height = self.blocks.len() as u32;
        let block = BlockId {
            height,
            hash: BlockHash::from_byte_array([height as u8; 32]),
        };
        self.blocks.push(block);
        let mut tx_update = TxUpdate::default();
        tx_update.anchors = [(
            ConfirmationBlockTime {
                block_id: block,
                confirmation_time: self.clock,
            },
            txid,
        )]
        .into();
        self.apply(tx_update);
    }

    fn deliver(
        &mut self,
        tx: Transaction,
        mark: impl FnOnce(&mut TxUpdate<ConfirmationBlockTime>, Txid, u64),
    ) -> Txid {
        self.clock += 60;
        let txid = tx.compute_txid();
        let mut tx_update = TxUpdate::default();
        tx_update.txs = vec![Arc::new(tx)];
        mark(&mut tx_update, txid, self.clock);
        self.apply(tx_update);
        txid
    }

    fn apply(&mut self, tx_update: TxUpdate<ConfirmationBlockTime>) {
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

    pub(super) fn options(&mut self, txid: Txid) -> FeeBumpOptions {
        self.wallet.fee_bump_options(self.key, txid)
    }

    pub(super) fn increase_fee(&mut self, txid: Txid, feerate: f64) -> Result<FeeBumpPlan> {
        self.wallet
            .plan_increase_fee(self.key, txid, feerate, None, TxSource::Send)
    }

    pub(super) fn cancel(&mut self, txid: Txid, feerate: f64) -> Result<FeeBumpPlan> {
        self.wallet.plan_cancel(self.key, txid, feerate, None)
    }

    pub(super) fn cpfp(&mut self, txid: Txid, feerate: f64) -> Result<FeeBumpPlan> {
        self.wallet.plan_cpfp(self.key, txid, feerate, None)
    }

    pub(super) fn commit(&mut self, plan: &FeeBumpPlan) -> Result<TransactionTemplate> {
        self.wallet.commit_fee_bump(plan, [])
    }

    pub(super) fn freeze(&mut self, coin: OutPoint) {
        self.wallet.set_coin_frozen(self.key, coin, true).unwrap();
    }
}

/// The template as broadcast, witnessed by 64-byte signatures.
pub(super) fn signed(template: &TransactionTemplate) -> Transaction {
    let mut tx = template.to_rust_bitcoin_tx();
    for input in &mut tx.input {
        input.witness = Witness::from_slice(&[[7u8; 64]]);
    }
    tx
}

pub(super) fn refusal(err: &anyhow::Error) -> FeeBumpError {
    *err.downcast_ref::<FeeBumpError>()
        .unwrap_or_else(|| panic!("not a fee bump refusal: {err}"))
}

/// Our send of 50,000 from a 100,000 coin, change first like `commit_send` orders it, paying
/// 284 sat for 142 vB: 2 sat/vB.
fn pending_send(f: &mut Fixture) -> (Txid, Transaction) {
    let coin = f.fund(100_000);
    let tx = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    assert_eq!(tx.vsize(), 142);
    (f.broadcast(tx.clone()), tx)
}

#[test]
fn increase_fee_takes_the_fee_from_change_and_pays_the_recipient_the_same() {
    let mut f = Fixture::new();
    let (txid, original) = pending_send(&mut f);
    assert_eq!(f.options(txid).increase_fee, Ok(()));

    let plan = f.increase_fee(txid, 5.0).unwrap();
    assert_eq!(plan.vsize(), 142);
    assert_eq!(plan.fee(), 710, "5 sat/vB over 142 vB");
    assert_eq!(plan.change_value(), Some(49_290));
    assert_eq!(
        plan.before(),
        FeeAndSize {
            fee: 284,
            vsize: 142
        }
    );
    assert_eq!(plan.added_input_count(), 0);

    let template = f.commit(&plan).unwrap();
    let replacement = signed(&template);
    assert_eq!(replacement.vsize(), 142);
    assert_eq!(template.fee(), Some(710));
    assert_eq!(
        replacement.input[0].previous_output,
        original.input[0].previous_output
    );
    assert!(replacement.is_explicitly_rbf(), "so it can be bumped again");
    assert_eq!(
        replacement.output,
        vec![
            Fixture::txout(49_290, f.change_spk(0)),
            Fixture::payment(50_000)
        ],
        "same recipient and amount, and change back to the same address"
    );
}

#[test]
fn a_small_bump_still_pays_the_incremental_relay_fee_on_top_of_the_old_fee() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);

    // 2.5 sat/vB alone would be 355 sat, less than the 284 already paid plus 1 sat/vB for the
    // replacement's own 142 vB.
    let plan = f.increase_fee(txid, 2.5).unwrap();
    assert_eq!(plan.fee(), 284 + 142);
    assert_eq!(plan.change_value(), Some(100_000 - 50_000 - 426));
    assert_eq!(plan.feerate(), 3.0);
}

#[test]
fn a_rate_no_higher_than_the_original_is_refused() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);

    let err = f.increase_fee(txid, 2.0).unwrap_err();
    assert_eq!(refusal(&err), FeeBumpError::FeerateTooLow { paying: 2.0 });
    assert!(refusal(&err).rate_dependent());
}

#[test]
fn a_transaction_that_does_not_signal_replaceability_is_not_replaceable() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let mut tx = Fixture::spend(&[coin], vec![Fixture::payment(99_000)]);
    tx.input[0].sequence = Sequence::MAX;
    let txid = f.broadcast(tx);

    assert_eq!(
        f.options(txid).increase_fee,
        Err(BumpRefusal::DoesNotSignal)
    );
    let err = f.increase_fee(txid, 5.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::Refused(BumpRefusal::DoesNotSignal)
    );
}

#[test]
fn version_three_is_replaceable_without_signalling() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    f.fund(50_000);
    let mut tx = Fixture::spend(&[coin], vec![Fixture::payment(99_000)]);
    tx.input[0].sequence = Sequence::MAX;
    tx.version = Version(3);
    let txid = f.broadcast(tx);

    assert_eq!(f.options(txid).increase_fee, Ok(()));
    let plan = f.increase_fee(txid, 30.0).unwrap();
    let template = f.commit(&plan).unwrap();
    assert_eq!(template.to_rust_bitcoin_tx().version, Version(3));
}

#[test]
fn a_transaction_with_a_foreign_input_is_not_replaceable() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let theirs = OutPoint::new(Txid::from_byte_array([0xee; 32]), 1);
    f.know_txout(theirs, Fixture::payment(70_000));
    let tx = Fixture::spend(&[coin, theirs], vec![Fixture::payment(169_000)]);
    let txid = f.broadcast(tx);

    assert_eq!(f.options(txid).increase_fee, Err(BumpRefusal::ForeignInput));
}

#[test]
fn a_confirmed_transaction_is_not_replaceable() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    f.confirm(txid);

    assert_eq!(f.options(txid).increase_fee, Err(BumpRefusal::Confirmed));
}

#[test]
fn a_transaction_the_wallet_never_saw_is_not_found() {
    let mut f = Fixture::new();
    let txid = Txid::from_byte_array([0x42; 32]);

    assert_eq!(f.options(txid).increase_fee, Err(BumpRefusal::NotFound));
}

#[test]
fn a_transaction_a_later_one_spends_is_not_replaceable() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let child = Fixture::spend(&[OutPoint::new(txid, 0)], vec![Fixture::payment(49_000)]);
    f.broadcast(child);

    assert_eq!(
        f.options(txid).increase_fee,
        Err(BumpRefusal::HasDescendants)
    );
}

#[test]
fn a_bump_the_change_cannot_cover_adds_the_largest_confirmed_coin() {
    let mut f = Fixture::new();
    let coin = f.fund(20_000);
    let big = f.fund(50_000);
    f.fund(30_000);
    // Bigger than any, but unconfirmed, which BIP125 bars a replacement from adding.
    f.incoming(1_000_000);
    // 142 vB at 1 sat/vB, leaving 358 sat of change.
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(358, f.change_spk(0)),
            Fixture::payment(19_500),
        ],
    );
    let txid = f.broadcast(original);

    let plan = f.increase_fee(txid, 10.0).unwrap();
    assert_eq!(plan.added_input_count(), 1);
    assert_eq!(plan.vsize(), 200);
    assert_eq!(plan.fee(), 2_000, "10 sat/vB over 200 vB");
    assert_eq!(plan.change_value(), Some(20_000 + 50_000 - 19_500 - 2_000));

    let replacement = signed(&f.commit(&plan).unwrap());
    let spent = replacement
        .input
        .iter()
        .map(|txin| txin.previous_output)
        .collect::<Vec<_>>();
    assert_eq!(spent, vec![coin, big]);
    assert_eq!(replacement.vsize(), 200);
    assert_eq!(replacement.output[1], Fixture::payment(19_500));
}

#[test]
fn change_that_would_be_dust_goes_to_the_fee() {
    let mut f = Fixture::new();
    let coin = f.fund(10_000);
    // A coin the bump has no need for.
    f.fund(50_000);
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(858, f.change_spk(0)),
            Fixture::payment(9_000),
        ],
    );
    let txid = f.broadcast(original);

    // At 5 sat/vB the change would be 858 - 568 = 290 sat, under the 330 sat dust limit.
    let plan = f.increase_fee(txid, 5.0).unwrap();
    assert_eq!(plan.change_value(), None);
    assert_eq!(plan.added_input_count(), 0);
    assert_eq!(plan.vsize(), 99);
    assert_eq!(plan.fee(), 1_000, "everything but the payment");

    let replacement = signed(&f.commit(&plan).unwrap());
    assert_eq!(replacement.output, vec![Fixture::payment(9_000)]);
    assert_eq!(replacement.vsize(), 99);
}

#[test]
fn a_bump_nothing_can_pay_for_says_what_is_missing_and_lowers_no_payment() {
    let mut f = Fixture::new();
    let coin = f.fund(10_000);
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(858, f.change_spk(0)),
            Fixture::payment(9_000),
        ],
    );
    let txid = f.broadcast(original);

    // A coin worth less than the 1,160 sat it would add to the fee at 20 sat/vB doesn't help.
    f.fund(1_100);
    // Without change the replacement is 99 vB, and 20 sat/vB of that is 1,980 sat, 980 more
    // than the 1,000 the payment leaves.
    let err = f.increase_fee(txid, 20.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::InsufficientFunds { missing: 980 }
    );
    assert!(refusal(&err).rate_dependent());
}

#[test]
fn the_input_cap_bounds_a_replacement() {
    let mut f = Fixture::new();
    let a = f.fund(20_000);
    let b = f.fund(20_000);
    let txid = f.broadcast(Fixture::spend(&[a, b], vec![Fixture::payment(39_000)]));

    let err = f
        .wallet
        .plan_increase_fee(f.key, txid, 10.0, Some(1), TxSource::Send)
        .unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::TooManyInputs {
            inputs: 2,
            max_inputs: 1
        }
    );
    assert!(!refusal(&err).rate_dependent());

    // At the cap, no coin can join, and the error says the cap is why.
    f.fund(50_000);
    let err = f
        .wallet
        .plan_increase_fee(f.key, txid, 20.0, Some(2), TxSource::Send)
        .unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::NeedsMoreInputs { max_inputs: 2 }
    );
    // A feerate too low is no reason to offer another one when the cap refuses at any rate.
    let err = f
        .wallet
        .plan_increase_fee(f.key, txid, 1.0, Some(1), TxSource::Send)
        .unwrap_err();
    assert!(matches!(refusal(&err), FeeBumpError::TooManyInputs { .. }));
    assert!(f
        .wallet
        .plan_increase_fee(f.key, txid, 20.0, Some(3), TxSource::Send)
        .is_ok());
}

#[test]
fn commit_refuses_a_plan_whose_original_confirmed() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let plan = f.increase_fee(txid, 5.0).unwrap();
    f.confirm(txid);

    let err = f.commit(&plan).unwrap_err();
    assert_eq!(refusal(&err), FeeBumpError::Refused(BumpRefusal::Confirmed));
}

#[test]
fn commit_refuses_a_plan_whose_added_coin_was_spent() {
    let mut f = Fixture::new();
    let coin = f.fund(20_000);
    let big = f.fund(50_000);
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(358, f.change_spk(0)),
            Fixture::payment(19_500),
        ],
    );
    let txid = f.broadcast(original);
    let plan = f.increase_fee(txid, 10.0).unwrap();
    f.broadcast(Fixture::spend(&[big], vec![Fixture::payment(49_000)]));

    assert!(f.commit(&plan).is_err());
}

#[test]
fn a_broadcast_replacement_takes_the_originals_place() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let plan = f.increase_fee(txid, 5.0).unwrap();
    let replacement = signed(&f.commit(&plan).unwrap());
    let replacement_txid = replacement.compute_txid();
    f.wallet.broadcast_success(replacement);

    assert_eq!(f.options(txid).increase_fee, Err(BumpRefusal::NotFound));
    assert_eq!(f.options(replacement_txid).increase_fee, Ok(()));
    let again = f.increase_fee(replacement_txid, 10.0).unwrap();
    assert_eq!(
        again.before(),
        FeeAndSize {
            fee: 710,
            vsize: 142
        }
    );
    assert_eq!(again.fee(), 1_420);
}

#[test]
fn a_bump_keeping_every_output_finds_the_import_and_another_spend_of_its_coin_does_not() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let import = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    let import_txid = f.broadcast(import);
    f.fund(10_000);
    let plan = f
        .wallet
        .plan_increase_fee(f.key, import_txid, 5.0, None, TxSource::ImportedPsbt)
        .unwrap();
    let bump = signed(&f.commit(&plan).unwrap());
    let bump = f.broadcast(bump);
    // The import evicted, and its coin spent again by a send paying somebody else.
    let send = f.broadcast(Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(39_716, f.change_spk(1)),
            Fixture::payment(60_000),
        ],
    ));

    assert_eq!(f.wallet.txids_replaced_keeping_outputs(bump), [import_txid]);
    assert_eq!(f.wallet.txids_replaced_keeping_outputs(send), []);

    // An import of two coins paying one payment with no change, evicted, and one of its coins
    // spent elsewhere. A send of the other beside a third coin pays the same payment and change,
    // and is no bump of the import, which spent a coin it doesn't.
    let (a, b, c) = (f.fund(60_000), f.fund(50_000), f.fund(70_000));
    f.broadcast(Fixture::spend(&[a, b], vec![Fixture::payment(100_000)]));
    f.broadcast(Fixture::spend(
        &[b],
        vec![Fixture::txout(49_000, f.receive_spk(9))],
    ));
    let same_payment = f.broadcast(Fixture::spend(
        &[a, c],
        vec![
            Fixture::payment(100_000),
            Fixture::txout(29_000, f.change_spk(2)),
        ],
    ));
    assert_eq!(f.wallet.txids_replaced_keeping_outputs(same_payment), []);
    assert_eq!(
        f.wallet.txids_replaced_keeping_outputs(Txid::all_zeros()),
        []
    );
}

#[test]
fn an_absurd_feerate_is_refused_rather_than_overflowing() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);

    let err = f.increase_fee(txid, f64::MAX).unwrap_err();
    assert!(matches!(
        refusal(&err),
        FeeBumpError::InsufficientFunds { .. }
    ));
}

#[test]
fn a_change_only_transaction_keeps_its_output_when_bumped() {
    let mut f = Fixture::new();
    let coin = f.fund(2_000);
    // A consolidation, or a send max to one of our change addresses: 111 sat for 111 vB. Nothing
    // says the output isn't the payment, so a bump keeps it to the sat.
    let only_change = Fixture::spend(&[coin], vec![Fixture::txout(1_889, f.change_spk(0))]);
    let kept = only_change.output.clone();
    let txid = f.broadcast(only_change);

    // At 16 sat/vB the fee is 1,776 sat, and only 111 sat is left over the payment.
    let err = f.increase_fee(txid, 16.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::InsufficientFunds { missing: 1_665 }
    );

    // A confirmed coin to add pays for it, with new change after the payment: 212 vB at 16 sat/vB.
    f.fund(10_000);
    let plan = f.increase_fee(txid, 16.0).unwrap();
    assert_eq!(plan.added_input_count(), 1);
    assert_eq!(plan.vsize(), 212);
    assert_eq!(plan.fee(), 3_392);
    assert_eq!(plan.change_value(), Some(12_000 - 1_889 - 3_392));
    let replacement = signed(&f.commit(&plan).unwrap());
    assert_eq!(replacement.output[..1], kept[..]);
}

#[test]
fn a_typed_rate_rounds_up_to_whole_sats_per_kvb() {
    assert_eq!(SatPerKvb::from_sat_per_vb(1.1), SatPerKvb(1_100));
    assert_eq!(SatPerKvb::from_sat_per_vb(2.0), SatPerKvb(2_000));
    assert_eq!(SatPerKvb::from_sat_per_vb(5.0004), SatPerKvb(5_001));
    // The fee picker hands rates over as f32, so 5.3 arrives as 5.300000190734863.
    assert_eq!(
        SatPerKvb::from_sat_per_vb(f64::from(5.3f32)),
        SatPerKvb(5_300)
    );
    assert_eq!(
        SatPerKvb::from_sat_per_vb(f64::from(1234.5f32)),
        SatPerKvb(1_234_500)
    );
    assert_eq!(SatPerKvb::from_sat_per_vb(f64::NAN), SatPerKvb(0));

    // Just above the original's 2 sat/vB is above it, not equal.
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    assert!(f.increase_fee(txid, 2.0004).is_ok());
}

#[test]
fn with_two_change_outputs_neither_pays_the_fee() {
    let mut f = Fixture::new();
    let coin = f.fund(10_154);
    // 9,000 sent to a change address of ours, beside 1,000 of real change. Nothing says which
    // one is the payment.
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(9_000, f.change_spk(1)),
            Fixture::txout(1_000, f.change_spk(0)),
        ],
    );
    let kept = original.output.clone();
    let txid = f.broadcast(original);

    let err = f.increase_fee(txid, 5.0).unwrap_err();
    assert!(matches!(
        refusal(&err),
        FeeBumpError::InsufficientFunds { .. }
    ));
    f.fund(50_000);
    let plan = f.increase_fee(txid, 5.0).unwrap();
    let replacement = signed(&f.commit(&plan).unwrap());
    assert_eq!(replacement.output[..2], kept[..], "both kept as they were");
    assert_eq!(replacement.output.len(), 3, "and new change after them");
}

#[test]
fn a_send_to_our_own_receive_address_takes_the_fee_from_change() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    // A send never puts change on the receive keychain, so the receive output is the payment.
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_858, f.change_spk(0)),
            Fixture::txout(50_000, f.receive_spk(5)),
        ],
    );
    let payment = original.output[1].clone();
    let txid = f.broadcast(original);

    let plan = f.increase_fee(txid, 2.0).unwrap();
    assert_eq!(plan.added_input_count(), 0);
    assert_eq!(plan.change_value(), Some(50_000 - plan.fee()));
    let replacement = signed(&f.commit(&plan).unwrap());
    assert!(replacement.output.contains(&payment));
}

#[test]
fn an_imported_psbt_keeps_its_payment_to_our_change_address() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    // Another program's PSBT paying one of our change addresses on purpose, beside somebody
    // else, with no change. It looks exactly like a send with change.
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    let kept = original.output.clone();
    let txid = f.broadcast(original);
    f.fund(10_000);
    let mut plan = |source| f.wallet.plan_increase_fee(f.key, txid, 5.0, None, source);

    // Planned as a send, the change-keychain output is change, and the fee comes out of it: 5
    // sat/vB over 142 vB is 710 sat, 426 more than the original paid.
    let as_send = plan(TxSource::Send).unwrap();
    assert_eq!(as_send.added_input_count(), 0);
    assert_eq!(as_send.change_value(), Some(49_716 - (710 - 284)));

    // Planned as the import it is, both outputs stay to the sat, and an added coin pays the fee
    // with new change after them.
    let as_import = plan(TxSource::ImportedPsbt).unwrap();
    assert_eq!(as_import.added_input_count(), 1);
    let replacement = signed(&f.commit(&as_import).unwrap());
    assert_eq!(replacement.output[..2], kept[..], "both kept as they were");
    assert_eq!(replacement.output.len(), 3, "and new change after them");
    assert_eq!(
        Some(replacement.output[2].value.to_sat()),
        as_import.change_value()
    );
    assert_eq!(
        as_import.change_value(),
        Some(110_000 - 99_716 - as_import.fee())
    );
}

#[test]
fn an_immature_coinbase_is_not_added() {
    let mut f = Fixture::new();
    let coin = f.fund(20_000);
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(358, f.change_spk(0)),
            Fixture::payment(19_500),
        ],
    );
    let txid = f.broadcast(original);
    let mined = f.mine_to_us(5_000_000);

    let err = f.increase_fee(txid, 10.0).unwrap_err();
    assert!(matches!(
        refusal(&err),
        FeeBumpError::InsufficientFunds { .. }
    ));
    let mature = f.fund(50_000);
    let plan = f.increase_fee(txid, 10.0).unwrap();
    let spent = signed(&f.commit(&plan).unwrap())
        .input
        .iter()
        .map(|txin| txin.previous_output)
        .collect::<Vec<_>>();
    assert_eq!(spent, vec![coin, mature]);
    assert!(!spent.contains(&mined));
}

#[test]
fn a_replacement_keeps_a_locktime_only_where_the_original_enforced_one() {
    let lock_time_of = |final_inputs: bool| {
        let mut f = Fixture::new();
        let coin = f.fund(100_000);
        f.fund(50_000);
        let mut original = Fixture::spend(&[coin], vec![Fixture::payment(99_000)]);
        original.lock_time = LockTime::from_height(900_000).unwrap();
        if final_inputs {
            original.input[0].sequence = Sequence::MAX;
            original.version = Version(3);
        }
        let txid = f.broadcast(original);
        let plan = f.increase_fee(txid, 30.0).unwrap();
        f.commit(&plan).unwrap().to_rust_bitcoin_tx().lock_time
    };

    assert_eq!(lock_time_of(true), LockTime::ZERO);
    assert_eq!(lock_time_of(false), LockTime::from_height(900_000).unwrap());
}

#[test]
fn a_version_three_replacement_stays_within_its_size_limit() {
    let mut f = Fixture::new();
    // A pending version 3 payment to us makes the original a version 3 child, which nodes cap
    // at 1,000 vB.
    let theirs = OutPoint::new(Txid::from_byte_array([0xee; 32]), 0);
    f.know_txout(theirs, Fixture::payment(20_000));
    let mut parent = Fixture::spend(&[theirs], vec![Fixture::txout(10_000, f.receive_spk(0))]);
    parent.version = Version(3);
    let parent = f.broadcast(parent);
    f.next_receive = 1;
    let mut coins = vec![OutPoint::new(parent, 0)];
    coins.extend((0..14).map(|_| f.fund(10_000)));
    let mut original = Fixture::spend(&coins, vec![Fixture::payment(148_000)]);
    original.version = Version(3);
    assert_eq!(original.vsize(), 904);
    let txid = f.broadcast(original);
    f.fund(50_000);

    // No change to take from, so a coin and a change output join, which takes it past 1,000 vB.
    let err = f.increase_fee(txid, 10.0).unwrap_err();
    assert!(matches!(
        refusal(&err),
        FeeBumpError::TooLarge {
            max_vsize: 1_000,
            ..
        }
    ));
}

#[test]
fn cancel_pays_everything_back_to_a_fresh_change_address() {
    let mut f = Fixture::new();
    let (txid, original) = pending_send(&mut f);
    assert_eq!(f.options(txid).cancel, Ok(()));

    let plan = f.cancel(txid, 5.0).unwrap();
    assert_eq!(plan.kind(), FeeBumpKind::Cancel);
    assert_eq!(plan.vsize(), 111);
    assert_eq!(plan.fee(), 555, "5 sat/vB over 111 vB");
    assert_eq!(plan.change_value(), Some(100_000 - 555));

    let replacement = signed(&f.commit(&plan).unwrap());
    assert_eq!(replacement.vsize(), 111);
    assert_eq!(
        replacement.input[0].previous_output,
        original.input[0].previous_output
    );
    assert_eq!(
        replacement.output,
        vec![Fixture::txout(99_445, f.change_spk(1))],
        "change #0 is the original's, so the coins go to #1"
    );
}

#[test]
fn a_small_cancel_still_pays_the_incremental_relay_fee_on_top_of_the_old_fee() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);

    // 2.5 sat/vB over 111 vB is 278 sat, less than 284 plus 1 sat/vB of 111 vB.
    let plan = f.cancel(txid, 2.5).unwrap();
    assert_eq!(plan.fee(), 284 + 111);
    assert_eq!(plan.change_value(), Some(100_000 - 395));
}

#[test]
fn cancel_skips_a_change_address_a_signing_session_holds() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let plan = f.cancel(txid, 5.0).unwrap();
    let to = |template: TransactionTemplate| signed(&template).output[0].script_pubkey.clone();

    // Committing reveals #1, and with nothing holding it a second commit takes it again.
    assert_eq!(to(f.commit(&plan).unwrap()), f.change_spk(1));
    assert_eq!(to(f.commit(&plan).unwrap()), f.change_spk(1));
    // A session signing the first commit holds #1.
    let held = f.wallet.commit_fee_bump(&plan, [1]).unwrap();
    assert_eq!(to(held), f.change_spk(2));
}

#[test]
fn a_transaction_that_pays_only_this_wallet_has_nothing_to_cancel() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let consolidation = Fixture::spend(&[coin], vec![Fixture::txout(99_800, f.change_spk(0))]);
    let txid = f.broadcast(consolidation);

    let options = f.options(txid);
    assert_eq!(options.increase_fee, Ok(()));
    assert_eq!(options.cancel, Err(BumpRefusal::NothingToCancel));
    let err = f.cancel(txid, 5.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::Refused(BumpRefusal::NothingToCancel)
    );
}

#[test]
fn cancel_is_refused_wherever_a_replacement_is() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let mut quiet = Fixture::spend(&[coin], vec![Fixture::payment(99_000)]);
    quiet.input[0].sequence = Sequence::MAX;
    let quiet = f.broadcast(quiet);
    let (confirmed, _) = pending_send(&mut f);
    f.confirm(confirmed);

    assert_eq!(f.options(quiet).cancel, Err(BumpRefusal::DoesNotSignal));
    assert_eq!(f.options(confirmed).cancel, Err(BumpRefusal::Confirmed));
}

#[test]
fn a_cancel_whose_remainder_would_be_dust_is_refused() {
    let mut f = Fixture::new();
    let coin = f.fund(1_000);
    let txid = f.broadcast(Fixture::spend(&[coin], vec![Fixture::payment(800)]));

    // 7 sat/vB over 111 vB is 777 sat, which leaves 223 sat, under the 330 sat dust limit.
    let err = f.cancel(txid, 7.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::CannotPayFee {
            value: 1_000,
            fee: 777
        }
    );
    assert!(f
        .wallet
        .plan_cancel(f.key, txid, 1.0, Some(0))
        .is_err_and(|err| matches!(refusal(&err), FeeBumpError::TooManyInputs { .. })));
}

#[test]
fn a_cancel_that_cannot_leave_a_usable_output_is_refused() {
    let mut f = Fixture::new();
    let coin = f.fund(1_000);
    // 200 sat over 99 vB.
    let txid = f.broadcast(Fixture::spend(&[coin], vec![Fixture::payment(800)]));

    let err = f.cancel(txid, 10.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::CannotPayFee {
            value: 1_000,
            fee: 1_110
        }
    );
    assert!(refusal(&err).rate_dependent());
}

#[test]
fn commit_holds_a_version_three_replacement_to_the_limit_that_applies_now() {
    let mut f = Fixture::new();
    let theirs = OutPoint::new(Txid::from_byte_array([0xee; 32]), 0);
    f.know_txout(theirs, Fixture::payment(20_000));
    let mut parent = Fixture::spend(&[theirs], vec![Fixture::txout(10_000, f.receive_spk(0))]);
    parent.version = Version(3);
    let parent = f.broadcast(parent);
    f.next_receive = 1;
    let mut original = Fixture::spend(
        &[OutPoint::new(parent, 0)],
        vec![
            Fixture::txout(5_000, f.change_spk(0)),
            Fixture::payment(4_000),
        ],
    );
    original.version = Version(3);
    let txid = f.broadcast(original);
    let mut plan = f.increase_fee(txid, 20.0).unwrap();
    assert!(f.commit(&plan).is_ok());

    // A plan sized past the 1,000 vB limit of a version 3 child, as one planned while the
    // parent was confirmed would be after a reorg left it pending again.
    plan.vsize = 1_005;
    let err = f.commit(&plan).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::TooLarge {
            vsize: 1_005,
            max_vsize: 1_000
        }
    );
}

#[test]
fn below_the_incremental_relay_rate_a_coin_is_priced_at_that_rate() {
    let mut f = Fixture::new();
    let coin = f.fund(10_000);
    // 50 sat for 99 vB, half a sat per vB.
    let txid = f.broadcast(Fixture::spend(&[coin], vec![Fixture::payment(9_950)]));
    // At 0.6 sat/vB a 58 vB input costs 35 sat at the rate, but every input raises the
    // replacement's 1 sat/vB floor by 58 sat, so a 40 sat coin only makes the bump dearer.
    f.fund(40);

    // Alone the replacement needs 50 + 99 = 149 sat, 99 more than the payment leaves.
    let err = f.increase_fee(txid, 0.6).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::InsufficientFunds { missing: 99 }
    );
}

#[test]
fn a_replacement_stays_within_the_standard_size() {
    let mut f = Fixture::new();
    let coin = f.fund(4_000_000);
    let payments = vec![Fixture::payment(1_000); 3_223];
    let original = Fixture::spend(&[coin], payments);
    assert_eq!(original.vsize(), 99_983);
    let txid = f.broadcast(original);
    f.fund(2_000_000);

    // A coin and a change output take it past 100,000 vB, the most nodes relay.
    let err = f.increase_fee(txid, 10.0).unwrap_err();
    assert!(matches!(
        refusal(&err),
        FeeBumpError::TooLarge {
            max_vsize: 100_000,
            ..
        }
    ));
}

#[test]
fn a_small_coin_joins_when_the_incremental_relay_fee_is_what_it_must_cover() {
    let mut f = Fixture::new();
    let coin = f.fund(10_000);
    // 284 sat for 142 vB, with 60 sat of change.
    let original = Fixture::spend(
        &[coin],
        vec![Fixture::txout(60, f.change_spk(0)), Fixture::payment(9_656)],
    );
    let txid = f.broadcast(original);
    f.fund(100);

    // At 2.1 sat/vB the replacement must pay the old 284 sat plus 1 sat/vB of its own size.
    // Alone, at 99 vB, that is 383 sat against the 344 the payment leaves. The 100 sat coin
    // adds 58 vB, so 58 sat to the fee, and closes the gap: 441 sat for 157 vB.
    let plan = f.increase_fee(txid, 2.1).unwrap();
    assert_eq!(plan.added_input_count(), 1);
    assert_eq!(plan.vsize(), 157);
    assert_eq!(plan.change_value(), None);
    assert_eq!(plan.fee(), 10_100 - 9_656);
}

#[test]
fn cpfp_on_change_lifts_parent_and_child_to_the_rate() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    assert_eq!(f.options(txid).cpfp, Ok(()));

    // Parent and child together are 142 + 111 = 253 vB, and 10 sat/vB of that is 2,530 sat, of
    // which the parent already pays 284.
    let plan = f.cpfp(txid, 10.0).unwrap();
    assert_eq!(plan.kind(), FeeBumpKind::Cpfp);
    assert_eq!(plan.vsize(), 111);
    assert_eq!(plan.fee(), 2_530 - 284);
    assert_eq!(
        plan.before(),
        FeeAndSize {
            fee: 284,
            vsize: 142
        }
    );
    assert_eq!(plan.feerate(), 10.0);
    assert_eq!(plan.change_value(), Some(49_716 - 2_246));
    assert_eq!(plan.added_input_count(), 0);

    let child = signed(&f.commit(&plan).unwrap());
    assert_eq!(child.vsize(), 111);
    assert_eq!(child.input[0].previous_output, OutPoint::new(txid, 0));
    assert_eq!(
        child.output,
        vec![Fixture::txout(47_470, f.change_spk(1))],
        "change #0 is the parent's, so the child pays to #1"
    );
}

#[test]
fn cpfp_speeds_up_an_incoming_payment() {
    let mut f = Fixture::new();
    let theirs = OutPoint::new(Txid::from_byte_array([0xee; 32]), 0);
    f.know_txout(theirs, Fixture::payment(60_000));
    let mut payment = Fixture::spend(
        &[theirs],
        vec![
            Fixture::txout(50_000, f.receive_spk(0)),
            Fixture::payment(9_000),
        ],
    );
    payment.input[0].sequence = Sequence::MAX;
    let txid = f.broadcast(payment);

    let options = f.options(txid);
    assert_eq!(options.increase_fee, Err(BumpRefusal::ForeignInput));
    assert_eq!(options.cpfp, Ok(()));
    // 20 sat/vB over 142 + 111 vB is 5,060 sat, and the sender paid 1,000.
    let plan = f.cpfp(txid, 20.0).unwrap();
    assert_eq!(plan.fee(), 4_060);
    assert_eq!(plan.change_value(), Some(45_940));
}

#[test]
fn cpfp_pays_for_a_pending_grandparent_too() {
    let mut f = Fixture::new();
    let (grandparent, _) = pending_send(&mut f);
    let parent = Fixture::spend(
        &[OutPoint::new(grandparent, 0)],
        vec![
            Fixture::txout(39_574, f.change_spk(1)),
            Fixture::payment(10_000),
        ],
    );
    let txid = f.broadcast(parent);

    // 284 + 142 sat over 142 + 142 vB, then 10 sat/vB over that and the child's 111 vB.
    let plan = f.cpfp(txid, 10.0).unwrap();
    assert_eq!(
        plan.before(),
        FeeAndSize {
            fee: 426,
            vsize: 284
        }
    );
    assert_eq!(plan.fee(), 3_950 - 426);
    assert_eq!(plan.feerate(), 10.0);
}

#[test]
fn a_child_rate_no_higher_than_the_package_is_refused() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);

    let err = f.cpfp(txid, 2.0).unwrap_err();
    assert_eq!(refusal(&err), FeeBumpError::FeerateTooLow { paying: 2.0 });
}

#[test]
fn cpfp_needs_an_unspent_coin_of_ours_in_the_transaction() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let all_out = f.broadcast(Fixture::spend(&[coin], vec![Fixture::payment(99_000)]));
    let (spent, _) = pending_send(&mut f);
    let child = Fixture::spend(&[OutPoint::new(spent, 0)], vec![Fixture::payment(49_000)]);
    f.broadcast(child);

    assert_eq!(f.options(all_out).cpfp, Err(BumpRefusal::NoCoinToSpend));
    assert_eq!(f.options(spent).cpfp, Err(BumpRefusal::NoCoinToSpend));
}

#[test]
fn cpfp_on_a_confirmed_transaction_is_refused() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    f.confirm(txid);

    assert_eq!(f.options(txid).cpfp, Err(BumpRefusal::Confirmed));
}

#[test]
fn cpfp_on_a_parent_whose_fee_is_unknown_is_refused() {
    let mut f = Fixture::new();
    // The sender's coin is one the wallet never learned the value of.
    let coin = f.incoming(50_000);

    assert_eq!(f.options(coin.txid).cpfp, Err(BumpRefusal::FeeUnknown));
}

#[test]
fn a_child_that_cannot_leave_a_usable_output_is_refused() {
    let mut f = Fixture::new();
    let coin = f.fund(2_000);
    let parent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(858, f.change_spk(0)),
            Fixture::payment(1_000),
        ],
    );
    let txid = f.broadcast(parent);

    // 10 sat/vB over 253 vB, less the 142 the parent pays.
    let err = f.cpfp(txid, 10.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::CannotPayFee {
            value: 858,
            fee: 2_388
        }
    );
}

#[test]
fn a_child_of_a_version_three_parent_is_version_three() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let mut parent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    parent.version = Version(3);
    let txid = f.broadcast(parent);

    let plan = f.cpfp(txid, 10.0).unwrap();
    let child = f.commit(&plan).unwrap().to_rust_bitcoin_tx();
    assert_eq!(child.version, Version(3));
}

#[test]
fn commit_refuses_a_child_whose_coin_was_spent() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let plan = f.cpfp(txid, 10.0).unwrap();
    f.broadcast(Fixture::spend(
        &[OutPoint::new(txid, 0)],
        vec![Fixture::payment(49_000)],
    ));

    assert!(f.commit(&plan).is_err());
    let err = f.wallet.plan_cpfp(f.key, txid, 10.0, Some(0)).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::Refused(BumpRefusal::NoCoinToSpend)
    );
}

#[test]
fn a_child_the_devices_cannot_sign_is_refused() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);

    // At a rate the parent already pays, too, since no rate gets the child signed.
    let err = f.wallet.plan_cpfp(f.key, txid, 1.0, Some(0)).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::TooManyInputs {
            inputs: 1,
            max_inputs: 0
        }
    );
}

#[test]
fn a_version_three_parent_with_a_pending_parent_takes_no_child() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let mut grandparent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    grandparent.version = Version(3);
    let grandparent = f.broadcast(grandparent);
    let mut parent = Fixture::spend(
        &[OutPoint::new(grandparent, 0)],
        vec![
            Fixture::txout(39_574, f.change_spk(1)),
            Fixture::payment(10_000),
        ],
    );
    parent.version = Version(3);
    let txid = f.broadcast(parent);

    assert_eq!(f.options(txid).cpfp, Err(BumpRefusal::VersionThreeLimit));
    assert_eq!(
        BumpRefusal::VersionThreeLimit.to_string(),
        "This is a version 3 transaction that already has another pending transaction linked to \
         it, and the network allows only one linked transaction."
    );
}

#[test]
fn a_version_three_parent_with_a_pending_child_takes_no_second_one() {
    let shaped = |version| {
        let mut f = Fixture::new();
        let coin = f.fund(100_000);
        // Pays a receive address of ours as well as change, so a coin is left once the change
        // is spent.
        let mut parent = Fixture::spend(
            &[coin],
            vec![
                Fixture::txout(49_716, f.change_spk(0)),
                Fixture::txout(50_000, f.receive_spk(5)),
            ],
        );
        parent.version = version;
        let txid = f.broadcast(parent);
        let mut child = Fixture::spend(&[OutPoint::new(txid, 0)], vec![Fixture::payment(49_000)]);
        child.version = version;
        f.broadcast(child);
        f.options(txid).cpfp
    };

    assert_eq!(shaped(Version(3)), Err(BumpRefusal::VersionThreeLimit));
    assert_eq!(shaped(Version::TWO), Ok(()));
}

#[test]
fn commit_refuses_a_child_whose_package_changed() {
    let mut f = Fixture::new();
    let (grandparent, _) = pending_send(&mut f);
    let parent = Fixture::spend(
        &[OutPoint::new(grandparent, 0)],
        vec![
            Fixture::txout(39_574, f.change_spk(1)),
            Fixture::payment(10_000),
        ],
    );
    let txid = f.broadcast(parent);
    let plan = f.cpfp(txid, 10.0).unwrap();
    // Priced for both pending transactions, the child would pay too little for the parent
    // alone once the grandparent confirms.
    f.confirm(grandparent);

    assert!(f.commit(&plan).is_err());
    let replanned = f.cpfp(txid, 10.0).unwrap();
    assert_eq!(
        replanned.before(),
        FeeAndSize {
            fee: 142,
            vsize: 142
        }
    );
    assert!(f.commit(&replanned).is_ok());
}

/// Our send at `grandparent_fee` sat for 142 vB, then a send at `parent_fee` sat for 142 vB that
/// spends its change and leaves change of its own.
fn chained_sends(f: &mut Fixture, grandparent_fee: u64, parent_fee: u64) -> Txid {
    let coin = f.fund(100_000);
    let change = 50_000 - grandparent_fee;
    let grandparent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(change, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    let grandparent = f.broadcast(grandparent);
    let parent = Fixture::spend(
        &[OutPoint::new(grandparent, 0)],
        vec![
            Fixture::txout(change - 10_000 - parent_fee, f.change_spk(1)),
            Fixture::payment(10_000),
        ],
    );
    f.broadcast(parent)
}

#[test]
fn a_child_pays_nothing_for_an_ancestor_that_pays_its_own_way() {
    let mut f = Fixture::new();
    // The grandparent pays 20 sat/vB, the parent 1 sat/vB.
    let txid = chained_sends(&mut f, 2_840, 142);

    // At 12 sat/vB a miner takes the grandparent alone, so the child lifts the parent only:
    // 12 sat/vB over 142 + 111 vB is 3,036 sat, of which the parent pays 142.
    let plan = f.cpfp(txid, 12.0).unwrap();
    assert_eq!(
        plan.before(),
        FeeAndSize {
            fee: 142,
            vsize: 142
        }
    );
    assert_eq!(plan.fee(), 3_036 - 142);
    assert_eq!(plan.feerate(), 12.0);

    // At 25 sat/vB the grandparent needs help too: 25 sat/vB over 395 vB is 9,875 sat.
    let plan = f.cpfp(txid, 25.0).unwrap();
    assert_eq!(
        plan.before(),
        FeeAndSize {
            fee: 2_982,
            vsize: 284
        }
    );
    assert_eq!(plan.fee(), 9_875 - 2_982);
}

#[test]
fn a_parent_its_ancestors_already_lift_to_the_rate_needs_no_child() {
    let mut f = Fixture::new();
    // The grandparent pays 1 sat/vB and the parent 20, so the two pay 10.5 sat/vB together.
    let txid = chained_sends(&mut f, 142, 2_840);

    let err = f.cpfp(txid, 8.0).unwrap_err();
    assert_eq!(refusal(&err), FeeBumpError::FeerateTooLow { paying: 10.5 });
    assert!(f.cpfp(txid, 11.0).is_ok());
}

#[test]
fn a_child_whose_output_would_be_dust_is_refused() {
    let mut f = Fixture::new();
    let coin = f.fund(52_784);
    let parent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(2_500, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    let txid = f.broadcast(parent);

    // 10 sat/vB over 253 vB less the parent's 284 sat is 2,246 sat, leaving 254, under dust.
    let err = f.cpfp(txid, 10.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::CannotPayFee {
            value: 2_500,
            fee: 2_246
        }
    );
}

#[test]
fn a_parent_at_the_end_of_the_longest_pending_chain_takes_no_child() {
    let mut f = Fixture::new();
    let mut coin = f.fund(1_000_000);
    let mut value = 1_000_000;
    let mut chain = vec![];
    for index in 0..25 {
        value -= 1_000 + 200;
        // Each pays a coin to us beside the change the next one spends.
        let next = Fixture::spend(
            &[coin],
            vec![
                Fixture::txout(value, f.change_spk(index)),
                Fixture::txout(1_000, f.receive_spk(10 + index)),
            ],
        );
        let txid = f.broadcast(next);
        chain.push(txid);
        coin = OutPoint::new(txid, 0);
    }

    // A child of the 24th makes 25 pending transactions, which nodes still take. A child of the
    // 25th would make 26.
    assert_eq!(f.options(chain[23]).cpfp, Ok(()));
    assert_eq!(f.options(chain[24]).cpfp, Err(BumpRefusal::ChainTooLong));
}

#[test]
fn commit_refuses_a_child_whose_planned_coin_was_spent_while_another_remains() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    let parent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(30_000, f.change_spk(0)),
            Fixture::txout(19_716, f.receive_spk(5)),
            Fixture::payment(50_000),
        ],
    );
    let txid = f.broadcast(parent);
    let plan = f.cpfp(txid, 10.0).unwrap();
    // The plan spends the larger coin. Spending that one leaves the parent another coin of ours,
    // so the parent can still take a child, only not this one.
    f.broadcast(Fixture::spend(
        &[OutPoint::new(txid, 0)],
        vec![Fixture::payment(29_000)],
    ));
    assert_eq!(f.options(txid).cpfp, Ok(()));

    assert!(f.commit(&plan).is_err());
}

/// Our send of 19,500 from a 20,000 coin at 1 sat/vB, whose 358 sat of change can't pay a bump
/// to 10 sat/vB alone.
fn send_short_of_change(f: &mut Fixture, coin: OutPoint) -> Txid {
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(358, f.change_spk(0)),
            Fixture::payment(19_500),
        ],
    );
    f.broadcast(original)
}

/// A pending send of ours paying the 30,000 sat output 0 to our change and the 19,716 sat output
/// 1 to our own receive address, so a child has two coins of ours to choose from.
fn send_with_two_coins_back(f: &mut Fixture) -> Txid {
    let coin = f.fund(100_000);
    let parent = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(30_000, f.change_spk(0)),
            Fixture::txout(19_716, f.receive_spk(5)),
            Fixture::payment(50_000),
        ],
    );
    f.broadcast(parent)
}

#[test]
fn a_bump_never_adds_a_frozen_coin_however_large() {
    let mut f = Fixture::new();
    let coin = f.fund(20_000);
    let frozen = f.fund(500_000);
    let thawed = f.fund(50_000);
    let txid = send_short_of_change(&mut f, coin);
    f.freeze(frozen);

    let plan = f.increase_fee(txid, 10.0).unwrap();
    let spent = signed(&f.commit(&plan).unwrap())
        .input
        .iter()
        .map(|txin| txin.previous_output)
        .collect::<Vec<_>>();
    assert_eq!(spent, vec![coin, thawed]);

    f.freeze(thawed);
    let err = f.increase_fee(txid, 10.0).unwrap_err();
    assert!(
        matches!(refusal(&err), FeeBumpError::InsufficientFunds { .. }),
        "only frozen coins could pay, so the bump is short"
    );
}

#[test]
fn commit_refuses_a_plan_whose_added_coin_was_frozen() {
    let mut f = Fixture::new();
    let coin = f.fund(20_000);
    let big = f.fund(50_000);
    let txid = send_short_of_change(&mut f, coin);
    let plan = f.increase_fee(txid, 10.0).unwrap();
    f.freeze(big);

    assert!(f.commit(&plan).is_err());
}

#[test]
fn a_transaction_that_spends_a_frozen_coin_is_neither_replaced_nor_canceled() {
    let mut f = Fixture::new();
    let coin = f.fund(100_000);
    // Frozen before the spend, as when a freeze lands while the transaction is being signed.
    f.freeze(coin);
    let original = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(0)),
            Fixture::payment(50_000),
        ],
    );
    let txid = f.broadcast(original);

    let options = f.options(txid);
    assert_eq!(options.increase_fee, Err(BumpRefusal::SpendsFrozenCoin));
    assert_eq!(options.cancel, Err(BumpRefusal::SpendsFrozenCoin));
    assert_eq!(options.cpfp, Ok(()), "a child spends the change");
    for err in [
        f.increase_fee(txid, 5.0).unwrap_err(),
        f.cancel(txid, 5.0).unwrap_err(),
    ] {
        assert_eq!(
            refusal(&err),
            FeeBumpError::Refused(BumpRefusal::SpendsFrozenCoin)
        );
    }
}

#[test]
fn a_transaction_that_pays_a_frozen_coin_is_neither_replaced_nor_canceled() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    f.freeze(OutPoint::new(txid, 0));

    let options = f.options(txid);
    assert_eq!(options.increase_fee, Err(BumpRefusal::PaysFrozenCoin));
    assert_eq!(options.cancel, Err(BumpRefusal::PaysFrozenCoin));
    for err in [
        f.increase_fee(txid, 5.0).unwrap_err(),
        f.cancel(txid, 5.0).unwrap_err(),
    ] {
        assert_eq!(
            refusal(&err),
            FeeBumpError::Refused(BumpRefusal::PaysFrozenCoin)
        );
    }
}

#[test]
fn commit_refuses_a_replacement_whose_change_was_frozen() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let increase_fee = f.increase_fee(txid, 5.0).unwrap();
    let cancel = f.cancel(txid, 5.0).unwrap();
    f.freeze(OutPoint::new(txid, 0));

    assert!(f.commit(&increase_fee).is_err());
    assert!(f.commit(&cancel).is_err());
}

#[test]
fn a_freeze_never_hides_a_refusal_no_unfreeze_lifts() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    // The change is frozen and then spent by a child, as when the freeze lands while the child is
    // being signed.
    f.freeze(OutPoint::new(txid, 0));
    f.broadcast(Fixture::spend(
        &[OutPoint::new(txid, 0)],
        vec![Fixture::payment(49_000)],
    ));
    let coin = f.fund(100_000);
    let mut quiet = Fixture::spend(
        &[coin],
        vec![
            Fixture::txout(49_716, f.change_spk(1)),
            Fixture::payment(50_000),
        ],
    );
    quiet.input[0].sequence = Sequence::MAX;
    let quiet = f.broadcast(quiet);
    f.freeze(OutPoint::new(quiet, 0));
    let coin = f.fund(100_000);
    let consolidation = Fixture::spend(&[coin], vec![Fixture::txout(99_800, f.change_spk(2))]);
    let consolidation = f.broadcast(consolidation);
    f.freeze(OutPoint::new(consolidation, 0));
    // The sender's coin is one the wallet never learned the value of.
    let incoming = f.incoming(50_000);
    f.freeze(incoming);

    assert_eq!(
        f.options(txid).increase_fee,
        Err(BumpRefusal::HasDescendants)
    );
    assert_eq!(
        f.options(quiet).increase_fee,
        Err(BumpRefusal::DoesNotSignal)
    );
    let options = f.options(consolidation);
    assert_eq!(options.cancel, Err(BumpRefusal::NothingToCancel));
    assert_eq!(options.increase_fee, Err(BumpRefusal::PaysFrozenCoin));
    let err = f.cancel(consolidation, 5.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::Refused(BumpRefusal::NothingToCancel)
    );
    assert_eq!(f.options(incoming.txid).cpfp, Err(BumpRefusal::FeeUnknown));
}

#[test]
fn a_child_spends_the_largest_coin_of_ours_that_is_not_frozen() {
    let mut f = Fixture::new();
    let txid = send_with_two_coins_back(&mut f);
    f.freeze(OutPoint::new(txid, 0));

    let plan = f.cpfp(txid, 10.0).unwrap();
    let child = signed(&f.commit(&plan).unwrap());
    assert_eq!(child.input[0].previous_output, OutPoint::new(txid, 1));
}

#[test]
fn a_transaction_whose_coins_of_ours_are_all_frozen_takes_no_child() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    f.freeze(OutPoint::new(txid, 0));

    assert_eq!(f.options(txid).cpfp, Err(BumpRefusal::CoinsFrozen));
    let err = f.cpfp(txid, 10.0).unwrap_err();
    assert_eq!(
        refusal(&err),
        FeeBumpError::Refused(BumpRefusal::CoinsFrozen)
    );
}

#[test]
fn commit_refuses_a_child_whose_planned_coin_was_frozen_while_another_remains() {
    let mut f = Fixture::new();
    let txid = send_with_two_coins_back(&mut f);
    let plan = f.cpfp(txid, 10.0).unwrap();
    f.freeze(OutPoint::new(txid, 0));
    assert_eq!(f.options(txid).cpfp, Ok(()));

    assert!(f.commit(&plan).is_err());
}

#[test]
fn frozen_replaced_coin_catches_direct_and_descendant_freezes_on_canonical_conflicts() {
    let mut f = Fixture::new();
    let (txid, _) = pending_send(&mut f);
    let change = OutPoint::new(txid, 0);
    let plan = f.increase_fee(txid, 5.0).unwrap();
    let replacement = f.commit(&plan).unwrap();
    assert_eq!(f.wallet.frozen_replaced_coin(&replacement), None);

    // Freezing the original's change after commit is caught before signing starts.
    f.freeze(change);
    let found = f
        .wallet
        .frozen_replaced_coin(&replacement)
        .expect("the replacement drops the original's frozen change");
    assert_eq!(found.outpoint, change);
    assert_eq!(found.shown_as.map(|(value, _)| value), Some(49_716));

    // Unfreezing clears the conflict.
    f.wallet.set_coin_frozen(f.key, change, false).unwrap();
    assert_eq!(f.wallet.frozen_replaced_coin(&replacement), None);

    // A pending child spending the original's change whose own output is frozen is also dropped
    // if the original is replaced.
    let child_plan = f.cpfp(txid, 10.0).unwrap();
    let child_tx = signed(&f.commit(&child_plan).unwrap());
    let child_out = OutPoint::new(child_tx.compute_txid(), 0);
    f.broadcast(child_tx);
    f.freeze(child_out);
    let found = f
        .wallet
        .frozen_replaced_coin(&replacement)
        .expect("replacing the original drops the child and its frozen coin");
    assert_eq!(found.outpoint, child_out);
}

#[test]
fn frozen_replaced_coin_ignores_replaced_originals_and_non_conflicting_cpfp_children() {
    let mut f = Fixture::new();
    let (first_txid, _) = pending_send(&mut f);
    let first_change = OutPoint::new(first_txid, 0);
    let first_bump = f.increase_fee(first_txid, 5.0).unwrap();
    let second_tx = signed(&f.commit(&first_bump).unwrap());
    let second_txid = second_tx.compute_txid();
    // Freeze the first transaction's change, then replace it so the first transaction is no
    // longer canonical. Its stale freeze row must not block bumping the live replacement.
    f.freeze(first_change);
    f.broadcast(second_tx);
    let third_bump = f.increase_fee(second_txid, 10.0).unwrap();
    let third_template = f.commit(&third_bump).unwrap();
    assert_eq!(
        f.wallet.frozen_replaced_coin(&third_template),
        None,
        "an already-replaced non-canonical transaction cannot block a new replacement"
    );

    // A CPFP child spends an unfrozen output of a transaction that also pays a frozen coin. The
    // child does not conflict with its parent and keeps the frozen coin intact.
    let parent_txid = send_with_two_coins_back(&mut f);
    f.freeze(OutPoint::new(parent_txid, 0));
    let child_plan = f.cpfp(parent_txid, 10.0).unwrap();
    let child_template = f.commit(&child_plan).unwrap();
    assert_eq!(
        f.wallet.frozen_replaced_coin(&child_template),
        None,
        "a child transaction does not conflict with its parent"
    );
}

#[test]
fn frozen_replaced_coin_ignores_confirmed_conflicts_and_their_descendants() {
    let mut f = Fixture::new();
    let (original_txid, _) = pending_send(&mut f);
    let original_change = OutPoint::new(original_txid, 0);
    let plan = f.increase_fee(original_txid, 5.0).unwrap();
    let replacement = f.commit(&plan).unwrap();

    // Once the original confirms, a stale replacement cannot replace it or end its freeze.
    f.confirm(original_txid);
    f.freeze(original_change);
    assert_eq!(
        f.wallet.frozen_replaced_coin(&replacement),
        None,
        "a confirmed transaction cannot be replaced"
    );

    // An unconfirmed descendant of the confirmed transaction also cannot be dropped by a stale
    // replacement that only conflicts with the confirmed ancestor.
    f.wallet
        .set_coin_frozen(f.key, original_change, false)
        .unwrap();
    let child_txid = f.broadcast(Fixture::spend(
        &[original_change],
        vec![
            Fixture::txout(39_000, f.change_spk(1)),
            Fixture::payment(10_000),
        ],
    ));
    let child_change = OutPoint::new(child_txid, 0);
    f.freeze(child_change);
    assert_eq!(
        f.wallet.frozen_replaced_coin(&replacement),
        None,
        "a stale replacement of a confirmed ancestor cannot drop an unconfirmed descendant"
    );

    f.confirm(child_txid);
    assert_eq!(
        f.wallet.frozen_replaced_coin(&replacement),
        None,
        "a confirmed descendant cannot be replaced either"
    );
}

#[test]
fn frozen_replaced_coin_ignores_spent_outputs_with_stale_freeze_rows() {
    let mut f = Fixture::new();
    let (original_txid, _) = pending_send(&mut f);
    let original_change = OutPoint::new(original_txid, 0);
    let plan = f.increase_fee(original_txid, 5.0).unwrap();
    let replacement = f.commit(&plan).unwrap();

    f.freeze(original_change);
    assert_eq!(
        f.wallet
            .frozen_replaced_coin(&replacement)
            .map(|coin| coin.outpoint),
        Some(original_change),
        "before the output is spent, its freeze blocks the replacement"
    );

    // Spend the frozen change in a canonical pending child whose own outputs are unfrozen.
    // `FrozenCoins` keeps the stale freeze row for the spent output on purpose.
    let extra = f.fund(100_000);
    let child_txid = f.broadcast(Fixture::spend(
        &[original_change, extra],
        vec![
            Fixture::txout(49_000, f.change_spk(1)),
            Fixture::payment(99_000),
        ],
    ));
    let child_change = OutPoint::new(child_txid, 0);
    assert!(
        f.wallet.is_frozen(&original_change),
        "FrozenCoins keeps rows for spent outputs"
    );
    assert!(
        f.wallet
            .list_coins(f.key)
            .iter()
            .all(|coin| coin.outpoint != original_change),
        "a spent output is no longer listed on the Coins page"
    );
    assert_eq!(
        f.wallet.frozen_replaced_coin(&replacement),
        None,
        "a spent output with a stale freeze row is not a live frozen coin"
    );

    // Freezing the child's unspent output still blocks the replacement and names the live coin,
    // not the parent's spent output.
    f.freeze(child_change);
    assert_eq!(
        f.wallet
            .frozen_replaced_coin(&replacement)
            .map(|coin| coin.outpoint),
        Some(child_change),
        "the replacement names the live unspent frozen coin on the descendant"
    );

    // If the child is displaced so it is no longer canonical, the parent's output becomes unspent
    // again in the canonical view and its preserved freeze row blocks the replacement again.
    let displace_child = f.broadcast(Fixture::spend(&[extra], vec![Fixture::payment(99_000)]));
    f.confirm(displace_child);
    assert_eq!(
        f.wallet
            .frozen_replaced_coin(&replacement)
            .map(|coin| coin.outpoint),
        Some(original_change),
        "displacing the child restores the parent's output as an unspent frozen coin"
    );
}
