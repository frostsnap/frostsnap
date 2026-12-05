import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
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
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:google_fonts/google_fonts.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));
final _txid = 'ab' * 32;

class _FakeApi implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAddress implements Address {
  @override
  String toString() => 'tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx';

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeOutput implements TxOutInfo {
  _FakeOutput({required this.isMine, this.derivationIndex});

  @override
  bool isMine;

  @override
  int? derivationIndex;

  @override
  int get amount => 10000;

  @override
  int get vout => 0;

  @override
  Address? address({required BitcoinNetwork network}) => _FakeAddress();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeTxid implements Txid {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakePsbtManager implements PsbtManager {
  @override
  Psbt? withTxid({required Txid txid}) => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeTx implements Transaction {
  _FakeTx({
    required this.isSend,
    this.feerate,
    this.confirmations = 12,
    this.feeKnown = true,
  });

  /// False for a send with an input whose coin the wallet has never seen.
  final bool feeKnown;

  final bool isSend;

  @override
  final double? feerate;

  @override
  int confirmations;

  @override
  String get txid => _txid;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  int? timestamp() => confirmations > 0 ? 1700000000 : null;

  @override
  int? balanceDelta() => isSend ? -10200 : 10000;

  @override
  int? fee() => isSend && feeKnown ? 200 : null;

  @override
  List<TxOutInfo> recipients() => [
    isSend
        ? _FakeOutput(isMine: false)
        : _FakeOutput(isMine: true, derivationIndex: 4),
  ];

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

class _FakeSuperWallet implements SuperWallet {
  @override
  BitcoinNetwork get network => BitcoinNetwork.signet;

  /// These tests aren't about fee bumps, so the answer never comes and no bump is offered.
  @override
  Future<FeeBumpOptions> feeBumpOptions({
    required MasterAppkey masterAppkey,
    required String txid,
  }) => Completer<FeeBumpOptions>().future;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Widget _inWallet(Widget child) => MaterialApp(
  home: Scaffold(
    body: SettingsContext(
      settings: _FakeSettings(),
      child: WalletContext(
        wallet: Wallet(
          superWallet: _FakeSuperWallet(),
          masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
        ),
        txStream: const Stream.empty(),
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: child,
      ),
    ),
  ),
);

/// The details rows above `below`, in a list that drops what scrolls far out of view.
Future<void> _showRows(
  WidgetTester tester,
  Transaction tx, {
  bool showConfirmations = true,
  double below = 0,
}) async {
  await tester.pumpWidget(
    _inWallet(
      ListView(
        children: [
          Builder(
            builder: (context) => buildDetailsColumn(
              context,
              txDetails: TxDetailsModel(tx: tx, now: DateTime.now()),
              showConfirmations: showConfirmations,
            ),
          ),
          SizedBox(height: below),
        ],
      ),
    ),
  );
  await tester.pumpAndSettle();
}

Future<void> _openDetails(WidgetTester tester) async {
  await tester.tap(find.text('Details'));
  await tester.pumpAndSettle();
}

/// The rows Details folds away, by the label each one leads with.
const _folded = ['Fee rate', 'Confirmations', 'Txid'];

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    GoogleFonts.config.allowRuntimeFetching = false;
  });

  testWidgets('a send shows recipient, amount and fee, and folds the rest', (
    tester,
  ) async {
    await _showRows(tester, _FakeTx(isSend: true, feerate: 1.2));

    expect(find.text('Recipient #0'), findsOneWidget);
    expect(find.text('╰ Amount'), findsOneWidget);
    expect(find.text('Fee'), findsOneWidget);
    for (final label in _folded) {
      expect(find.text(label), findsNothing, reason: label);
    }

    await _openDetails(tester);

    for (final label in _folded) {
      expect(find.text(label).hitTestable(), findsOneWidget, reason: label);
    }
    expect(find.text('1.2 sat/vB'), findsOneWidget);
    expect(find.text('12 Block(s)'), findsOneWidget);
  });

  testWidgets('the txid and fee rate rows copy their bare values', (
    tester,
  ) async {
    final copied = <String>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') {
          copied.add((call.arguments as Map)['text'] as String);
        }
        return null;
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    await _showRows(tester, _FakeTx(isSend: true, feerate: 1.2));
    await _openDetails(tester);

    await tester.tap(find.text('Txid'));
    await tester.pump();
    await tester.tap(find.text('Fee rate'));
    await tester.pump();

    expect(copied, [_txid, '1.2']);
    // The "Copied" chip and the check mark leave on timers.
    await tester.pump(const Duration(seconds: 2));
  });

  testWidgets('a receive folds confirmations and txid, with no fee rows', (
    tester,
  ) async {
    await _showRows(tester, _FakeTx(isSend: false));

    expect(find.text('Received at #4'), findsOneWidget);
    expect(find.text('Confirmations'), findsNothing);

    await _openDetails(tester);

    expect(find.text('Confirmations'), findsOneWidget);
    expect(find.text('Txid'), findsOneWidget);
    expect(find.text('Fee'), findsNothing);
    expect(find.text('Fee rate'), findsNothing);
  });

  testWidgets('an unknown fee copies nothing', (tester) async {
    final copied = <String>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') {
          copied.add((call.arguments as Map)['text'] as String);
        }
        return null;
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    await _showRows(tester, _FakeTx(isSend: true, feeKnown: false));

    expect(find.text('Unknown'), findsOneWidget);
    await tester.tap(find.text('Fee'));
    await tester.pump();

    expect(copied, isEmpty);
  });

  testWidgets('an unknowable fee rate leaves its row out', (tester) async {
    await _showRows(tester, _FakeTx(isSend: true));
    await _openDetails(tester);

    expect(find.text('Fee'), findsOneWidget);
    expect(find.text('Fee rate'), findsNothing);
    expect(find.textContaining('sat/vB'), findsNothing);
  });

  testWidgets('with confirmations hidden, Details opens without them', (
    tester,
  ) async {
    await _showRows(
      tester,
      _FakeTx(isSend: true, feerate: 1.2, confirmations: 0),
      showConfirmations: false,
    );
    await _openDetails(tester);

    expect(find.text('Fee rate'), findsOneWidget);
    expect(find.text('Txid'), findsOneWidget);
    expect(find.text('Confirmations'), findsNothing);
  });

  testWidgets('Details stays open after scrolling far out of view and back', (
    tester,
  ) async {
    await _showRows(tester, _FakeTx(isSend: true, feerate: 1.2), below: 5000);
    await _openDetails(tester);

    await tester.drag(find.byType(ListView), const Offset(0, -5000));
    await tester.pumpAndSettle();
    expect(find.text('Details'), findsNothing, reason: 'dropped from the list');
    await tester.drag(find.byType(ListView), const Offset(0, 5000));
    await tester.pumpAndSettle();

    expect(find.text('Txid'), findsOneWidget);
  });

  testWidgets('Details stays open when the transaction updates', (
    tester,
  ) async {
    final txStates = StreamController<TxState>.broadcast();
    addTearDown(txStates.close);
    await tester.pumpWidget(
      _inWallet(
        TxDetailsPage(
          txStates: txStates.stream,
          txDetails: TxDetailsModel(
            tx: _FakeTx(isSend: true, feerate: 1.2, confirmations: 0),
            now: DateTime.now(),
          ),
          psbtMan: _FakePsbtManager(),
        ),
      ),
    );
    await tester.pumpAndSettle();
    await _openDetails(tester);
    expect(find.text('None'), findsOneWidget);

    txStates.add(
      TxState(
        txs: [_FakeTx(isSend: true, feerate: 1.2, confirmations: 1)],
        balance: 0,
        untrustedPendingBalance: 0,
      ),
    );
    await tester.pumpAndSettle();

    expect(find.text('1 Block(s)'), findsOneWidget);
  });
}
