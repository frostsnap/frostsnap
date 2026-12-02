import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart' show RenderParagraph;
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/labels.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_coins.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/coin_fakes.dart';

/// As long as a label gets, in scripts and symbols a row has to lay out side by side.
final _longest = 'مرحبا 🧡 ${'Acme payroll ' * 19}'.substring(0, 255);

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

/// A wallet of one coin, and every label written to it, in order.
/// A wallet of coins, each with its own label or none, and an inherited label to show when it
/// has none of its own. Like the bridge, a label change sends a fresh state down the wallet's
/// stream, which is what redraws the Coins page.
class _FakeSuperWallet extends _Stub implements SuperWallet {
  _FakeSuperWallet(List<Coin> coins, {this.inherited = const {}})
    : coins = [...coins];

  final List<Coin> coins;

  /// What each coin inherits, by coin.
  final Map<String, String> inherited;

  /// Each coin's own label, by coin.
  final own = <String, String>{};
  final writes = <(String, String)>[];
  final txStates = StreamController<TxState>.broadcast();

  @override
  List<Coin> listCoins({required MasterAppkey masterAppkey}) => [
    for (final coin in coins)
      fakeCoin(
        coinKey(coin),
        label: own[coinKey(coin)] ?? inherited[coinKey(coin)] ?? coin.label,
      ),
  ];

  @override
  int height() => 105;

  @override
  String? label({required MasterAppkey masterAppkey, required LabelRefFfi r}) =>
      own[(r as LabelRefFfi_Output).field0];

  @override
  void setLabel({
    required MasterAppkey masterAppkey,
    required LabelRefFfi r,
    required String label,
  }) {
    final coin = (r as LabelRefFfi_Output).field0;
    writes.add((coin, label));
    if (label.trim().isEmpty) {
      own.remove(coin);
    } else {
      own[coin] = label.trim();
    }
    txStates.add(
      const TxState(txs: [], balance: 0, untrustedPendingBalance: 0),
    );
  }
}

Widget _app(Widget child) => SettingsContext(
  settings: FakeSettings(),
  child: MaterialApp(
    theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
    home: Scaffold(body: child),
  ),
);

Future<_FakeSuperWallet> _openCoinsPage(
  WidgetTester tester,
  List<Coin> coins, {
  Map<String, String> inherited = const {},
  Size? window,
}) async {
  if (window != null) {
    tester.view.physicalSize = window;
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);
  }
  final superWallet = _FakeSuperWallet(coins, inherited: inherited);
  addTearDown(superWallet.txStates.close);
  final wallet = Wallet(
    superWallet: superWallet,
    masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
  );
  await tester.pumpWidget(
    _app(
      WalletContext(
        wallet: wallet,
        txStream: superWallet.txStates.stream,
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: const CoinsPage(),
      ),
    ),
  );
  await tester.pumpAndSettle();
  return superWallet;
}

Future<void> _loadFonts(WidgetTester tester) => tester.runAsync(
  () => GoogleFonts.pendingFonts([
    GoogleFonts.notoSansMono(),
    GoogleFonts.notoSansTextTheme(),
  ]),
);

void main() {
  setUpAll(() {
    GoogleFonts.config.allowRuntimeFetching = false;
    RustLib.initMock(api: _FakeApi());
  });

  testWidgets('a coin row shows the coin\'s label', (tester) async {
    await tester.pumpWidget(
      _app(
        CoinTile(coin: fakeCoin('a', label: 'Acme payroll'), tipHeight: 105),
      ),
    );
    expect(find.text('Acme payroll'), findsOneWidget);
  });

  testWidgets('a picker row shows the coin\'s label', (tester) async {
    await tester.pumpWidget(
      _app(
        CoinPicker(
          coins: [fakeCoin('a', label: 'Acme payroll')],
          initiallySelected: const {},
          tipHeight: 105,
        ),
      ),
    );
    expect(find.text('Acme payroll'), findsOneWidget);
  });

  for (final textScale in [1.0, 2.0, 3.2]) {
    testWidgets(
      'a row with the longest label fits a 320-wide phone at ${textScale}x text',
      (tester) async {
        tester.view.physicalSize = const Size(320, 640);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.reset);
        tester.platformDispatcher.textScaleFactorTestValue = textScale;
        addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
        await _loadFonts(tester);

        Widget row(String? label) => CoinTile(
          coin: fakeCoin(
            label ?? 'plain',
            value: 123456789,
            height: 100,
            frozen: true,
            label: label,
          ),
          tipHeight: 105,
          leading: Checkbox(value: true, onChanged: (_) {}),
        );

        // The same row twice in one frame, without its label and with the longest one.
        await tester.pumpWidget(
          _app(ListView(children: [row(null), row(_longest)])),
        );
        final amounts = tester
            .renderObjectList<RenderParagraph>(
              find.descendant(
                of: find.byWidgetPredicate(
                  (w) => w is SatoshiText && w.value == 123456789,
                ),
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
          reason: 'the label fades the amount no more than the row without it',
        );
        if (textScale == 1.0) {
          expect(
            labelled.debugHasOverflowShader,
            isFalse,
            reason: 'the whole amount shows, not faded at the edge',
          );
        }
        final label = tester.renderObject<RenderParagraph>(find.text(_longest));
        expect(
          label.size.height,
          lessThan(label.text.style!.fontSize! * textScale * 2),
          reason: 'the label keeps to one line',
        );
      },
    );
  }

  testWidgets('the Coins page edits a coin\'s label from its row', (
    tester,
  ) async {
    final wallet = await _openCoinsPage(tester, [fakeCoin('a')]);
    wallet.own['a'] = 'Acme payroll';
    wallet.txStates.add(
      const TxState(txs: [], balance: 0, untrustedPendingBalance: 0),
    );
    await tester.pumpAndSettle();

    await tester.tap(find.text('Acme payroll'));
    await tester.pumpAndSettle();
    final field = find.widgetWithText(TextField, 'Label');
    expect(tester.widget<TextField>(field).controller!.text, 'Acme payroll');

    await tester.enterText(field, 'Kept apart');
    await tester.tap(find.text('Save'));
    await tester.pumpAndSettle();
    expect(wallet.writes, [('a', 'Kept apart')]);
    expect(
      find.text('Kept apart'),
      findsOneWidget,
      reason: 'the row shows the new label',
    );
    expect(find.text('Acme payroll'), findsNothing);
  });

  /// A coin that only inherits its label starts the editor empty, with the inherited label as
  /// the hint. Saving it empty then leaves the coin with the label it shows, so clearing does
  /// what the user sees.
  testWidgets('an inherited label is the hint, not the text', (tester) async {
    await _openCoinsPage(
      tester,
      [fakeCoin('a')],
      inherited: {'a': 'Acme payroll'},
    );

    await tester.tap(find.text('Acme payroll'));
    await tester.pumpAndSettle();
    final field = tester.widget<TextField>(
      find.widgetWithText(TextField, 'Label'),
    );
    expect(field.controller!.text, isEmpty);
    expect(field.decoration!.hintText, 'Acme payroll');
  });

  /// The editor keeps one width while the user types, so it doesn't widen with every
  /// keystroke on a desktop, and still fits a narrow phone.
  for (final window in [const Size(1280, 800), const Size(320, 640)]) {
    testWidgets(
      'the editor keeps its width as text grows at ${window.width.round()} px',
      (tester) async {
        await _openCoinsPage(tester, [fakeCoin('a')], window: window);
        await tester.tap(find.text('Receive #0'));
        await tester.pumpAndSettle();
        final field = find.widgetWithText(TextField, 'Label');
        final before = tester.getSize(field).width;

        await tester.enterText(field, 'Rent for March ' * 8);
        await tester.pump();
        expect(tester.getSize(field).width, before);
        expect(tester.takeException(), isNull, reason: 'nothing overflows');
        expect(
          tester.getRect(find.byType(AlertDialog)).right,
          lessThanOrEqualTo(window.width),
        );
      },
    );
  }

  testWidgets('a cancelled edit writes nothing', (tester) async {
    final wallet = await _openCoinsPage(tester, [fakeCoin('a')]);

    await tester.tap(find.text('Receive #0'));
    await tester.pumpAndSettle();
    await tester.enterText(find.widgetWithText(TextField, 'Label'), 'Rent');
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(wallet.writes, isEmpty);
  });

  testWidgets('a row says it can be tapped to edit its label', (tester) async {
    await _openCoinsPage(tester, [fakeCoin('a')]);
    final handle = tester.ensureSemantics();
    expect(
      tester.getSemantics(find.byType(CoinTile)),
      containsSemantics(onTapHint: 'Edit label', hasTapAction: true),
    );
    handle.dispose();
  });
}
