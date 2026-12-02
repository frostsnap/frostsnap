import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart' show RenderParagraph;
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/labels.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:google_fonts/google_fonts.dart';
import 'package:rxdart/rxdart.dart';

import 'support/coin_fakes.dart';

final _txid = 'ab' * 32;
final _longest = 'مرحبا 🧡 ${'Rent for March ' * 18}'.substring(0, 255);

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

class _FakeTxid extends _Stub implements Txid {}

/// A confirmed send of 123,456,789 sats, seen two hours before [_now], or with `delta` a
/// payment of another size, positive for a payment received.
class _FakeTx extends _Stub implements Transaction {
  _FakeTx({String? txid, this.delta = -123456789, bool? spends})
    : txid = txid ?? _txid,
      spends = spends ?? delta < 0;

  final int delta;

  /// Whether the transaction spends one of the wallet's coins.
  final bool spends;

  @override
  bool spendsOurs() => spends;

  @override
  final String txid;

  @override
  int get confirmations => 1;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  int? timestamp() =>
      _now.subtract(const Duration(hours: 2)).millisecondsSinceEpoch ~/ 1000;

  @override
  int? balanceDelta() => delta;

  @override
  int? fee() => 200;

  @override
  double? get feerate => null;

  @override
  List<TxOutInfo> recipients() => const [];
}

final _now = DateTime(2026, 12, 2, 12);

class _FakePsbtManager extends _Stub implements PsbtManager {
  @override
  Psbt? withTxid({required Txid txid}) => null;
}

/// The wallet's labels, by txid, and every label written, in order.
class _FakeSuperWallet extends _Stub implements SuperWallet {
  /// Each transaction's own label, by txid.
  final labels = <String, String>{};

  /// What a transaction without its own label is called, by txid: a received payment's address
  /// label.
  final inherited = <String, String>{};
  final writes = <(String, String)>[];

  @override
  String? txLabel({required MasterAppkey masterAppkey, required String txid}) =>
      labels[txid] ?? inherited[txid];

  @override
  BitcoinNetwork get network => BitcoinNetwork.bitcoin;

  @override
  Future<(int, int)> gapStrandedValue({
    required MasterAppkey masterAppkey,
    required double feerate,
  }) async => (0, 0);

  @override
  String? label({required MasterAppkey masterAppkey, required LabelRefFfi r}) =>
      labels[(r as LabelRefFfi_Tx).field0];

  @override
  void setTxLabel({
    required MasterAppkey masterAppkey,
    required Transaction tx,
    required String label,
  }) {
    final txid = tx.txid;
    writes.add((txid, label));
    if (label.isEmpty) {
      labels.remove(txid);
    } else {
      labels[txid] = label;
    }
  }
}

TxDetailsModel get _details => TxDetailsModel(tx: _FakeTx(), now: _now);

class _FakeSettings extends _Stub implements Settings {
  @override
  Stream<ChainStatus> subscribeChainStatus({required BitcoinNetwork network}) =>
      const Stream.empty();

  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();
}

class _FakeUnbroadcast extends _Stub implements UnbroadcastedTx {
  _FakeUnbroadcast(this.tx);

  @override
  final Transaction tx;

  @override
  ActiveSignSession? get activeSession => null;
}

/// A coordinator holding one signed send that has not gone to the network.
class _FakeCoordinator extends _Stub implements Coordinator {
  _FakeCoordinator(this.unbroadcast);

  final Transaction unbroadcast;

  @override
  FrostKey? getFrostKey({required KeyId keyId}) => null;

  @override
  List<UnbroadcastedTx> unbroadcastedTxs({
    required SuperWallet sWallet,
    required MasterAppkey masterAppkey,
  }) => [_FakeUnbroadcast(unbroadcast)];
}

Widget _app(Widget child) => SettingsContext(
  settings: FakeSettings(),
  child: MaterialApp(
    theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
    home: Scaffold(body: child),
  ),
);

Future<_FakeSuperWallet> _openDetails(
  WidgetTester tester, {
  String? label,
  String? inherited,
  bool received = false,
  _FakeTx? tx,
  Size? window,
  double? textScale,
}) async {
  if (window != null) {
    tester.view.physicalSize = window;
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);
  }
  if (textScale != null) {
    tester.platformDispatcher.textScaleFactorTestValue = textScale;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
  }
  final superWallet = _FakeSuperWallet();
  if (label != null) superWallet.labels[_txid] = label;
  if (inherited != null) superWallet.inherited[_txid] = inherited;
  final wallet = Wallet(
    superWallet: superWallet,
    masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
  );
  await tester.pumpWidget(
    _app(
      WalletContext(
        wallet: wallet,
        txStream: const Stream.empty(),
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: TxDetailsPage(
          txStates: const Stream.empty(),
          txDetails: tx != null
              ? TxDetailsModel(tx: tx, now: _now)
              : received
              ? TxDetailsModel(tx: _FakeTx(delta: 50000), now: _now)
              : _details,
          psbtMan: _FakePsbtManager(),
        ),
      ),
    ),
  );
  await tester.pumpAndSettle();
  return superWallet;
}

/// The row that shows the transaction's label in its details.
Finder get _labelRow =>
    find.ancestor(of: find.text('Label'), matching: find.byType(ListTile));

void main() {
  setUpAll(() {
    GoogleFonts.config.allowRuntimeFetching = false;
    RustLib.initMock(api: _FakeApi());
  });

  group('a transaction row', () {
    testWidgets('shows its label first, then the type and time', (
      tester,
    ) async {
      await tester.pumpWidget(
        _app(TxSentOrReceivedTile(txDetails: _details, label: 'Rent')),
      );
      expect(find.text('Rent'), findsOneWidget);
      expect(find.text('Sent · 2 hours ago'), findsOneWidget);
      expect(
        tester.getTopLeft(find.text('Rent')).dy,
        lessThan(tester.getTopLeft(find.text('Sent · 2 hours ago')).dy),
      );
    });

    testWidgets('without a label is drawn as before', (tester) async {
      await tester.pumpWidget(_app(TxSentOrReceivedTile(txDetails: _details)));
      expect(find.text('Sent'), findsOneWidget);
      expect(find.text('2 hours ago'), findsOneWidget);
    });

    for (final textScale in [1.0, 2.0, 3.2]) {
      testWidgets(
        'with the longest label fits a 320-wide phone at ${textScale}x text',
        (tester) async {
          tester.view.physicalSize = const Size(320, 640);
          tester.view.devicePixelRatio = 1.0;
          addTearDown(tester.view.reset);
          tester.platformDispatcher.textScaleFactorTestValue = textScale;
          addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
          await tester.runAsync(
            () => GoogleFonts.pendingFonts([
              GoogleFonts.notoSansMono(),
              GoogleFonts.notoSansTextTheme(),
            ]),
          );

          // The same row twice in one frame, without its label and with the longest one.
          await tester.pumpWidget(
            _app(
              ListView(
                children: [
                  TxSentOrReceivedTile(txDetails: _details),
                  TxSentOrReceivedTile(txDetails: _details, label: _longest),
                ],
              ),
            ),
          );
          final amounts = tester
              .renderObjectList<RenderParagraph>(
                find.descendant(
                  of: find.byType(SatoshiText),
                  matching: find.byType(RichText),
                ),
              )
              .toList();
          expect(amounts, hasLength(2));
          final [unlabelled, labelled] = amounts;

          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          expect(
            labelled.size,
            unlabelled.size,
            reason: 'the label takes no width from the amount',
          );
          expect(
            labelled.debugHasOverflowShader,
            unlabelled.debugHasOverflowShader,
            reason:
                'the label fades the amount no more than the row without it',
          );
          if (textScale == 1.0) {
            expect(
              labelled.debugHasOverflowShader,
              isFalse,
              reason: 'the whole amount shows, not faded at the edge',
            );
          }
          final label = tester.renderObject<RenderParagraph>(
            find.text(_longest),
          );
          expect(
            label.size.height,
            lessThan(label.text.style!.fontSize! * textScale * 2),
            reason: 'the label keeps to one line',
          );
        },
      );
    }
  });

  group('transaction details', () {
    testWidgets('show the label', (tester) async {
      await _openDetails(tester, label: 'Rent');
      expect(
        find.descendant(of: _labelRow, matching: find.text('Rent')),
        findsOneWidget,
      );
    });

    testWidgets('say when there is no label', (tester) async {
      await _openDetails(tester);
      expect(
        find.descendant(of: _labelRow, matching: find.text('None')),
        findsOneWidget,
      );
    });

    testWidgets('edit the label', (tester) async {
      final wallet = await _openDetails(tester, label: 'Rent');

      await tester.tap(_labelRow);
      await tester.pumpAndSettle();
      final field = find.widgetWithText(TextField, 'Label');
      expect(tester.widget<TextField>(field).controller!.text, 'Rent');
      await tester.enterText(field, '  Rent for March ');
      await tester.tap(find.text('Save'));
      await tester.pumpAndSettle();

      expect(wallet.writes, [(_txid, 'Rent for March')]);
      expect(
        find.descendant(of: _labelRow, matching: find.text('Rent for March')),
        findsOneWidget,
        reason: 'the row shows the new label at once',
      );
      expect(
        find.descendant(
          of: find.byType(TxSentOrReceivedTile),
          matching: find.text('Rent for March'),
        ),
        findsOneWidget,
        reason: 'so does the header, though no sync has seen the send',
      );
    });

    /// A transaction that spends one of the wallet's coins is a send, even when the wallet's
    /// balance grows, as in a payjoin. Its label can't be cleared either.
    testWidgets('a payjoin\'s label can\'t be cleared either', (tester) async {
      await _openDetails(
        tester,
        label: 'Payjoin with Alice',
        tx: _FakeTx(delta: 5000, spends: true),
      );
      await tester.tap(_labelRow);
      await tester.pumpAndSettle();
      await tester.enterText(find.widgetWithText(TextField, 'Label'), '');
      await tester.pump();
      expect(
        tester
            .widget<TextButton>(find.widgetWithText(TextButton, 'Save'))
            .onPressed,
        isNull,
      );
    });

    /// A send's label is replace-only, like an address label: signing required one, so the
    /// editor saves a new label but never clears the old one, even while devices sign.
    testWidgets('a send\'s label can be replaced but not cleared', (
      tester,
    ) async {
      final wallet = await _openDetails(tester, label: 'Rent');
      await tester.tap(_labelRow);
      await tester.pumpAndSettle();
      final field = find.widgetWithText(TextField, 'Label');
      final save = find.widgetWithText(TextButton, 'Save');

      await tester.enterText(field, ' \u200b ');
      await tester.pump();
      expect(tester.widget<TextButton>(save).onPressed, isNull);

      await tester.enterText(field, 'Rent for April');
      await tester.pump();
      await tester.tap(save);
      await tester.pumpAndSettle();
      expect(wallet.writes, [(_txid, 'Rent for April')]);
    });

    /// A received payment without its own label shows its address's label. Editing starts from
    /// an empty field with that label as the hint, and what the user saves becomes the
    /// transaction's own label.
    testWidgets('show an inherited label and edit the transaction\'s own', (
      tester,
    ) async {
      final wallet = await _openDetails(
        tester,
        inherited: 'Acme payroll',
        received: true,
      );
      expect(
        find.descendant(of: _labelRow, matching: find.text('Acme payroll')),
        findsOneWidget,
      );

      await tester.tap(_labelRow);
      await tester.pumpAndSettle();
      final field = find.widgetWithText(TextField, 'Label');
      expect(tester.widget<TextField>(field).controller!.text, isEmpty);
      expect(
        tester.widget<TextField>(field).decoration!.hintText,
        'Acme payroll',
      );
      await tester.enterText(field, 'March salary');
      await tester.tap(find.text('Save'));
      await tester.pumpAndSettle();
      expect(wallet.writes, [(_txid, 'March salary')]);
    });

    testWidgets('show the label in the header, with the type kept', (
      tester,
    ) async {
      await _openDetails(tester, label: 'Rent');
      final header = find.byType(TxSentOrReceivedTile);
      expect(
        find.descendant(of: header, matching: find.text('Rent')),
        findsOneWidget,
      );
      expect(
        find.descendant(of: header, matching: find.text('Sent')),
        findsOneWidget,
      );
    });

    for (final (width, textScale) in [
      (320.0, 1.0),
      (320.0, 1.3),
      (320.0, 2.0),
      (320.0, 3.2),
    ]) {
      testWidgets(
        'keep the longest label to two lines at ${width.round()} px and ${textScale}x text',
        (tester) async {
          await _openDetails(
            tester,
            label: _longest,
            window: Size(width, 1400),
            textScale: textScale,
          );
          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          final label = tester.renderObject<RenderParagraph>(
            find.descendant(of: _labelRow, matching: find.text(_longest)),
          );
          expect(
            label.size.height,
            // Two lines of this font are under four times its size, three are over.
            lessThan(label.text.style!.fontSize! * textScale * 4),
            reason: 'at most two lines',
          );
          expect(
            label.didExceedMaxLines,
            isTrue,
            reason: 'cut with an ellipsis',
          );
        },
      );
    }
  });

  /// Both kinds of row on the wallet's main screen read their label: a transaction the chain has
  /// seen, and a send signed and waiting to go to the network.
  testWidgets('the transaction list shows each transaction\'s label', (
    tester,
  ) async {
    final seen = _FakeTx(txid: 'ab' * 32);
    final received = _FakeTx(txid: 'ef' * 32);
    final waiting = _FakeTx(txid: 'cd' * 32);
    coord = _FakeCoordinator(waiting);
    final superWallet = _FakeSuperWallet()
      ..labels['ab' * 32] = 'Rent'
      ..labels['cd' * 32] = 'Birthday gift'
      ..inherited['ef' * 32] = 'Acme payroll';
    final wallet = Wallet(
      superWallet: superWallet,
      masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
    );
    final txStates = BehaviorSubject.seeded(
      TxState(txs: [seen, received], balance: 0, untrustedPendingBalance: 0),
    );
    addTearDown(txStates.close);
    final settings = _FakeSettings();

    await tester.pumpWidget(
      FrostsnapContext(
        logStream: const Stream.empty(),
        appCtx: AppCtx(settings: settings, psbtManager: _FakePsbtManager()),
        child: SettingsContext(
          settings: settings,
          child: MaterialApp(
            home: Scaffold(
              body: WalletContext(
                wallet: wallet,
                txStream: txStates.stream,
                backupStream: const Stream.empty(),
                signingSessionSignals: const Stream.empty(),
                child: const TxList(),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    expect(find.text('Rent'), findsOneWidget);
    expect(find.text('Birthday gift'), findsOneWidget);
    expect(
      find.text('Acme payroll'),
      findsOneWidget,
      reason: 'a received payment shows its address label',
    );
  });
}
