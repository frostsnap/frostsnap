import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_coins.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/coin_fakes.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakeApi implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Lists `coins` and records each freeze, without touching a database.
class _FakeSuperWallet implements SuperWallet {
  _FakeSuperWallet(this.coins);

  List<Coin> coins;
  final froze = <({String coin, bool frozen})>[];

  @override
  List<Coin> listCoins({required MasterAppkey masterAppkey}) => coins;

  @override
  int height() => 105;

  @override
  void setCoinFrozen({
    required MasterAppkey masterAppkey,
    required OutPoint outpoint,
    required bool frozen,
  }) {
    final key = outpoint.toString();
    froze.add((coin: key, frozen: frozen));
    coins = [
      for (final coin in coins)
        coinKey(coin) == key
            ? fakeCoin(key, value: coin.value, frozen: frozen)
            : coin,
    ];
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Widget _app(Widget child) => SettingsContext(
  settings: FakeSettings(),
  child: MaterialApp(home: Scaffold(body: child)),
);

Future<void> _showCoinsPage(
  WidgetTester tester,
  _FakeSuperWallet superWallet, {
  Stream<TxState> txStream = const Stream.empty(),
}) async {
  await tester.pumpWidget(
    _app(
      WalletContext(
        wallet: Wallet(
          superWallet: superWallet,
          masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
        ),
        txStream: txStream,
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: const CoinsPage(),
      ),
    ),
  );
  await tester.pumpAndSettle();
}

const _explanation =
    'Someone may have sent this tiny coin to trace your wallet. '
    'Freeze it to keep it out of your payments.';

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    GoogleFonts.config.allowRuntimeFetching = false;
  });

  testWidgets('a flagged coin says so with a word and an icon in any list', (
    tester,
  ) async {
    await tester.pumpWidget(
      _app(
        CoinTile(
          coin: fakeCoin('dust', value: 546, possibleDustAttack: true),
          tipHeight: 105,
        ),
      ),
    );

    expect(find.text('Possible dust attack'), findsOneWidget);
    expect(find.byIcon(Icons.warning_amber_rounded), findsOneWidget);
    // Only a list that can freeze the coin offers to.
    expect(find.text(_explanation), findsNothing);
    expect(find.text('Freeze'), findsNothing);
  });

  testWidgets('Freeze on the Coins page freezes the flagged coin', (
    tester,
  ) async {
    final superWallet = _FakeSuperWallet([
      fakeCoin('plain', value: 100000),
      fakeCoin('dust', value: 546, possibleDustAttack: true),
    ]);
    await _showCoinsPage(tester, superWallet);

    expect(find.text(_explanation), findsOneWidget);
    await tester.tap(find.text('Freeze'));
    await tester.pump();

    expect(superWallet.froze, [(coin: 'dust', frozen: true)]);
  });

  testWidgets('a frozen flagged coin keeps the tag and offers no Freeze', (
    tester,
  ) async {
    await _showCoinsPage(
      tester,
      _FakeSuperWallet([
        fakeCoin('dust', value: 546, frozen: true, possibleDustAttack: true),
      ]),
    );

    // The page's summary says "Frozen" too, so only the coin's own row counts.
    final row = find.byType(CoinTile);
    expect(
      find.descendant(of: row, matching: find.text('Possible dust attack')),
      findsOneWidget,
    );
    expect(
      find.descendant(of: row, matching: find.text('Frozen')),
      findsOneWidget,
    );
    expect(find.text(_explanation), findsNothing);
    expect(find.text('Freeze'), findsNothing);
  });

  testWidgets('the lock button still freezes and unfreezes a coin', (
    tester,
  ) async {
    final superWallet = _FakeSuperWallet([fakeCoin('coin', value: 100000)]);
    final txStream = StreamController<TxState>.broadcast();
    addTearDown(txStream.close);
    await _showCoinsPage(tester, superWallet, txStream: txStream.stream);

    await tester.tap(find.byTooltip('Freeze coin'));
    // A freeze pushes to the wallet's tx stream, which redraws the list.
    txStream.add(
      const TxState(txs: [], balance: 0, untrustedPendingBalance: 0),
    );
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Unfreeze coin'));
    await tester.pump();

    expect(superWallet.froze, [
      (coin: 'coin', frozen: true),
      (coin: 'coin', frozen: false),
    ]);
  });

  for (final textScale in [1.0, 2.0, 3.2]) {
    testWidgets(
      'a flagged coin\'s row fits a 320-wide phone at ${textScale}x text',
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

        // As the Coins page draws it: the lock button beside it, the warning and Freeze below.
        await tester.pumpWidget(
          SettingsContext(
            settings: FakeSettings(),
            child: MaterialApp(
              theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
              home: Scaffold(
                body: ListView(
                  children: [
                    CoinTile(
                      coin: fakeCoin(
                        'dust',
                        value: 546,
                        height: 100,
                        possibleDustAttack: true,
                      ),
                      tipHeight: 105,
                      trailing: IconButton(
                        icon: const Icon(Icons.lock_open_rounded),
                        onPressed: () {},
                      ),
                      onFreeze: () {},
                    ),
                  ],
                ),
              ),
            ),
          ),
        );

        expect(find.text('Freeze'), findsOneWidget);
        expect(tester.takeException(), isNull, reason: 'nothing overflows');
      },
    );
  }

  group('the More menu line under Coins', () {
    Future<void> show(WidgetTester tester, List<Coin> coins) =>
        tester.pumpWidget(_app(CoinsMenuSubtitle(coins: coins)));

    testWidgets('counts the flagged coins still unfrozen', (tester) async {
      await show(tester, [
        fakeCoin('a', value: 546, possibleDustAttack: true),
        fakeCoin('b', value: 600, possibleDustAttack: true),
        fakeCoin('c', value: 700, frozen: true, possibleDustAttack: true),
        fakeCoin('d'),
      ]);
      expect(find.text('2 coins may be part of a dust attack'), findsOneWidget);

      await show(tester, [fakeCoin('a', value: 546, possibleDustAttack: true)]);
      expect(find.text('1 coin may be part of a dust attack'), findsOneWidget);
    });

    testWidgets('says what the page is for once nothing is flagged', (
      tester,
    ) async {
      await show(tester, [
        fakeCoin('a'),
        fakeCoin('c', value: 700, frozen: true, possibleDustAttack: true),
      ]);
      expect(
        find.text('View coins and freeze any you want kept apart'),
        findsOneWidget,
      );
    });
  });
}
