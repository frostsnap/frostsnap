import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/fee_bump.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_fee_bump.dart';
import 'package:frostsnap/wallet_fee_bump_summary.dart';
import 'package:frostsnap/wallet_tx_details.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakeApi implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeTxid implements Txid {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A send that is out on the network and not yet confirmed.
class _PendingTx implements Transaction {
  @override
  int get confirmations => 0;

  @override
  String get txid => 'ab' * 32;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  int? timestamp() => DateTime.now().millisecondsSinceEpoch ~/ 1000;

  @override
  int? balanceDelta() => -10000;

  @override
  int? fee() => 284;

  @override
  double? get feerate => 2.0;

  @override
  List<TxOutInfo> recipients() => const [];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakePsbtManager implements PsbtManager {
  @override
  Psbt? withTxid({required Txid txid}) => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSettings implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A wallet that answers which bumps a transaction allows with `options`, and records who asked.
class _FakeSuperWallet implements SuperWallet {
  FeeBumpOptions options;
  final asked = <String>[];

  _FakeSuperWallet(this.options);

  @override
  Future<FeeBumpOptions> feeBumpOptions({
    required MasterAppkey masterAppkey,
    required String txid,
  }) async {
    asked.add(txid);
    return options;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A wallet whose answers arrive only when the test completes them.
class _SlowSuperWallet extends _FakeSuperWallet {
  final answers = <Completer<FeeBumpOptions>>[];

  _SlowSuperWallet() : super(_none);

  @override
  Future<FeeBumpOptions> feeBumpOptions({
    required MasterAppkey masterAppkey,
    required String txid,
  }) {
    final answer = Completer<FeeBumpOptions>();
    answers.add(answer);
    return answer.future;
  }
}

class _FakePlan implements FeeBumpPlan {
  final int? change;
  final int added;

  _FakePlan({this.change = 49290, this.added = 0});

  @override
  int previousFee() => 284;

  @override
  double previousFeerate() => 2.0;

  @override
  int fee() => 710;

  @override
  double feerate() => 5.0;

  @override
  int? changeValue() => change;

  @override
  int addedInputCount() => added;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

const _phone = Size(390, 844);
const _desktop = Size(1280, 800);

void _setSize(WidgetTester tester, Size size) {
  tester.view.physicalSize = size;
  tester.view.devicePixelRatio = 1.0;
  addTearDown(tester.view.reset);
}

Widget _harness({required Widget child, SuperWallet? superWallet}) {
  final masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));
  return MaterialApp(
    home: Scaffold(
      body: SettingsContext(
        settings: _FakeSettings(),
        child: WalletContext(
          wallet: Wallet(
            superWallet: superWallet ?? _FakeSuperWallet(_none),
            masterAppkey: masterAppkey,
          ),
          txStream: const Stream.empty(),
          backupStream: const Stream.empty(),
          signingSessionSignals: const Stream.empty(),
          child: SingleChildScrollView(child: child),
        ),
      ),
    ),
  );
}

const _none = FeeBumpOptions(increaseFee: false, cancel: false, cpfp: false);

Future<StreamController<TxState>> _pumpDetails(
  WidgetTester tester,
  _FakeSuperWallet wallet,
) async {
  final txStates = StreamController<TxState>.broadcast();
  addTearDown(txStates.close);
  await tester.pumpWidget(
    _harness(
      superWallet: wallet,
      child: TxDetailsPage(
        txStates: txStates.stream,
        txDetails: TxDetailsModel(tx: _PendingTx(), now: DateTime.now()),
        psbtMan: _FakePsbtManager(),
      ),
    ),
  );
  await tester.pumpAndSettle();
  return txStates;
}

void main() {
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  for (final (name, size) in [('phone', _phone), ('desktop', _desktop)]) {
    testWidgets('on a $name, details offer the bumps the wallet allows', (
      tester,
    ) async {
      _setSize(tester, size);
      final wallet = _FakeSuperWallet(
        const FeeBumpOptions(increaseFee: true, cancel: true, cpfp: true),
      );
      await _pumpDetails(tester, wallet);

      expect(wallet.asked, contains('ab' * 32));
      expect(find.text('Increase fee').hitTestable(), findsOneWidget);
      expect(find.text('Cancel transaction').hitTestable(), findsOneWidget);
      expect(find.text('Speed up').hitTestable(), findsOneWidget);
      expect(find.text('Rebroadcast').hitTestable(), findsOneWidget);
      expect(tester.takeException(), isNull);
    });

    testWidgets('on a $name, details offer no bump the wallet refuses', (
      tester,
    ) async {
      _setSize(tester, size);
      await _pumpDetails(tester, _FakeSuperWallet(_none));

      expect(find.text('Increase fee'), findsNothing);
      expect(find.text('Cancel transaction'), findsNothing);
      expect(find.text('Speed up'), findsNothing);
      expect(find.text('View in Explorer').hitTestable(), findsOneWidget);
    });
  }

  testWidgets('each bump follows its own answer', (tester) async {
    _setSize(tester, _phone);
    await _pumpDetails(
      tester,
      _FakeSuperWallet(
        const FeeBumpOptions(increaseFee: true, cancel: false, cpfp: false),
      ),
    );

    expect(find.text('Increase fee'), findsOneWidget);
    expect(find.text('Cancel transaction'), findsNothing);
    expect(find.text('Speed up'), findsNothing);
  });

  testWidgets('a wallet update asks the wallet again', (tester) async {
    _setSize(tester, _phone);
    final wallet = _FakeSuperWallet(
      const FeeBumpOptions(increaseFee: true, cancel: true, cpfp: true),
    );
    final txStates = await _pumpDetails(tester, wallet);
    expect(find.text('Increase fee'), findsOneWidget);

    // The transaction confirmed or was replaced elsewhere, and the wallet now refuses.
    wallet.options = _none;
    txStates.add(
      TxState(txs: const [], balance: 0, untrustedPendingBalance: 0),
    );
    await tester.pumpAndSettle();

    expect(find.text('Increase fee'), findsNothing);
  });

  testWidgets('a late answer to an older question is ignored', (tester) async {
    _setSize(tester, _phone);
    final wallet = _SlowSuperWallet();
    final txStates = await _pumpDetails(tester, wallet);
    txStates.add(
      TxState(txs: const [], balance: 0, untrustedPendingBalance: 0),
    );
    await tester.pump();
    expect(wallet.answers, hasLength(2));

    // The second question is answered first, then the first one arrives late.
    wallet.answers[1].complete(_none);
    await tester.pump();
    wallet.answers[0].complete(
      const FeeBumpOptions(increaseFee: true, cancel: true, cpfp: true),
    );
    await tester.pumpAndSettle();

    expect(find.text('Increase fee'), findsNothing);
  });

  group('FeeBumpSummary', () {
    Future<void> pumpSummary(
      WidgetTester tester, {
      FeeBump bump = FeeBump.increaseFee,
      FeeBumpPlan? plan,
      FeeBumpPlanError? error,
    }) async {
      _setSize(tester, _phone);
      await tester.pumpWidget(
        _harness(
          child: FeeBumpSummary(
            bump: bump,
            plan: plan,
            error: error,
            onRepick: () {},
          ),
        ),
      );
    }

    Finder sats(int value) => find.byWidgetPredicate(
      (widget) => widget is SatoshiText && widget.value == value,
    );

    testWidgets('shows the fee before and after, and the change', (
      tester,
    ) async {
      await pumpSummary(tester, plan: _FakePlan());

      expect(find.text('Fee now'), findsOneWidget);
      expect(find.text('2.0 sat/vB'), findsOneWidget);
      expect(sats(284), findsOneWidget);
      expect(find.text('New fee'), findsOneWidget);
      expect(find.text('5.0 sat/vB'), findsOneWidget);
      expect(sats(710), findsOneWidget);
      expect(find.text('Change'), findsOneWidget);
      expect(sats(49290), findsOneWidget);
      expect(find.text('Coins added'), findsNothing);
      expect(tester.takeException(), isNull);
    });

    testWidgets('a cancel says what returns to this wallet', (tester) async {
      await pumpSummary(
        tester,
        bump: FeeBump.cancel,
        plan: _FakePlan(change: 99445),
      );

      expect(find.textContaining('sends its coins back'), findsOneWidget);
      expect(find.text('Returning to this wallet'), findsOneWidget);
      expect(sats(99445), findsOneWidget);
      expect(find.text('Change'), findsNothing);
    });

    testWidgets('a child says what it adds and the rate of the two', (
      tester,
    ) async {
      await pumpSummary(tester, bump: FeeBump.cpfp, plan: _FakePlan());

      expect(find.textContaining('pay for both'), findsOneWidget);
      expect(find.text('Added fee'), findsOneWidget);
      expect(find.text('5.0 sat/vB'), findsOneWidget);
      expect(find.text('Returning to this wallet'), findsOneWidget);
    });

    testWidgets('says when coins join and the change goes', (tester) async {
      await pumpSummary(tester, plan: _FakePlan(change: null, added: 1));

      expect(find.text('Coins added'), findsOneWidget);
      expect(find.text('1'), findsOneWidget);
      expect(find.text('None'), findsOneWidget);
    });

    testWidgets('shows the wallet\'s refusal and a way out when a rate helps', (
      tester,
    ) async {
      const message = 'This transaction already pays 2.0 sat/vB.';
      await pumpSummary(
        tester,
        error: const FeeBumpPlanError(message: message, rateDependent: true),
      );

      expect(find.text(message), findsOneWidget);
      expect(find.text('Try a different feerate'), findsOneWidget);
      expect(find.text('Fee now'), findsNothing);
    });

    testWidgets('offers no other feerate when none would help', (tester) async {
      const message = 'This transaction is already confirmed.';
      await pumpSummary(
        tester,
        error: const FeeBumpPlanError(message: message, rateDependent: false),
      );

      expect(find.text(message), findsOneWidget);
      expect(find.text('Try a different feerate'), findsNothing);
    });
  });
}
