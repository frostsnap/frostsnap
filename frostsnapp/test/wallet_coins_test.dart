import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart' show RenderParagraph;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart' show SatoshiText;
import 'package:frostsnap/wallet_coins.dart';
import 'package:google_fonts/google_fonts.dart';

/// Stands in for the bridge's opaque outpoint, which only Rust can make. The app keys coins by
/// `toString`, so that is all a fake needs.
class _FakeOutPoint implements OutPoint {
  _FakeOutPoint(this.key);

  final String key;

  @override
  String toString() => key;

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

Coin _coin(
  String key, {
  int value = 10000,
  bool isChange = false,
  int index = 0,
  int? height,
  bool frozen = false,
}) => Coin(
  outpoint: _FakeOutPoint(key),
  value: value,
  address: 'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4',
  isChange: isChange,
  derivationIndex: index,
  confirmationHeight: height,
  confirmationTime: height == null ? null : 1700000000,
  frozen: frozen,
);

Widget _app(Widget child) => SettingsContext(
  settings: _FakeSettings(),
  child: MaterialApp(home: Scaffold(body: child)),
);

/// Opens a picker over `coins` and returns a getter for what it popped with.
Future<List<Coin>? Function()> _openPicker(
  WidgetTester tester,
  List<Coin> coins, {
  Set<String> initiallySelected = const {},
}) async {
  List<Coin>? result;
  await tester.pumpWidget(
    _app(
      Builder(
        builder: (context) => TextButton(
          onPressed: () async {
            result = await showDialog<List<Coin>>(
              context: context,
              builder: (_) => Dialog(
                child: CoinPicker(
                  coins: coins,
                  initiallySelected: initiallySelected,
                  tipHeight: 105,
                ),
              ),
            );
          },
          child: const Text('open'),
        ),
      ),
    ),
  );
  await tester.tap(find.text('open'));
  await tester.pumpAndSettle();
  return () => result;
}

Finder _rowOf(String key) =>
    find.byWidgetPredicate((w) => w is CoinTile && coinKey(w.coin) == key);

Finder _checkboxOf(String key) =>
    find.descendant(of: _rowOf(key), matching: find.byType(Checkbox));

void main() {
  setUpAll(() {
    // The fonts the app ships, from its own assets, so widths are the ones a phone lays out.
    GoogleFonts.config.allowRuntimeFetching = false;
  });

  group('CoinTile', () {
    testWidgets('names the keychain and how settled the coin is', (
      tester,
    ) async {
      await tester.pumpWidget(
        _app(
          Column(
            children: [
              CoinTile(coin: _coin('a', index: 3, height: 100), tipHeight: 105),
              CoinTile(
                coin: _coin('b', isChange: true, index: 4),
                tipHeight: 105,
              ),
            ],
          ),
        ),
      );

      expect(find.text('Receive #3'), findsOneWidget);
      expect(find.text('6 confirmations'), findsOneWidget);
      expect(find.text('Change #4'), findsOneWidget);
      expect(find.text('Unconfirmed'), findsOneWidget);
      expect(find.text('Frozen'), findsNothing);
    });

    testWidgets('says a coin is frozen with a word and an icon', (
      tester,
    ) async {
      await tester.pumpWidget(
        _app(CoinTile(coin: _coin('a', frozen: true), tipHeight: 105)),
      );

      expect(find.text('Frozen'), findsOneWidget);
      expect(find.byIcon(Icons.lock_rounded), findsOneWidget);
    });
  });

  test('a short address keeps both ends of the address', () {
    expect(
      shortAddress('bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4'),
      'bc1q w508 … 7kv8 f3t4',
    );
  });

  group('CoinPicker', () {
    testWidgets(
      'starts from the current choice and returns the checked coins',
      (tester) async {
        final coins = [_coin('a'), _coin('b'), _coin('c')];
        final result = await _openPicker(
          tester,
          coins,
          initiallySelected: {'a'},
        );

        expect(tester.widget<Checkbox>(_checkboxOf('a')).value, isTrue);
        expect(tester.widget<Checkbox>(_checkboxOf('b')).value, isFalse);

        await tester.tap(_rowOf('b'));
        await tester.pump();
        expect(find.text('Use 2 coins'), findsOneWidget);

        await tester.tap(find.text('Use 2 coins'));
        await tester.pumpAndSettle();
        expect(result()?.map(coinKey), ['a', 'b']);
      },
    );

    testWidgets('a frozen coin is shown but cannot be chosen', (tester) async {
      final coins = [_coin('a'), _coin('frozen', frozen: true)];
      final result = await _openPicker(
        tester,
        coins,
        initiallySelected: {'a', 'frozen'},
      );

      expect(
        find.text('To spend this coin, unfreeze it on the Coins page.'),
        findsOneWidget,
      );
      final frozenBox = tester.widget<Checkbox>(_checkboxOf('frozen'));
      expect(frozenBox.value, isFalse, reason: 'dropped from the old choice');
      expect(frozenBox.onChanged, isNull);

      await tester.tap(_rowOf('frozen'));
      await tester.pump();
      await tester.tap(find.text('Use 1 coin'));
      await tester.pumpAndSettle();
      expect(result()?.map(coinKey), ['a']);
    });

    testWidgets('Automatic hands the choice back to the wallet', (
      tester,
    ) async {
      final result = await _openPicker(
        tester,
        [_coin('a'), _coin('b')],
        initiallySelected: {'a'},
      );

      await tester.tap(find.text('Automatic'));
      await tester.pumpAndSettle();
      expect(result(), isEmpty);
    });

    for (final textScale in [1.0, 2.0, 3.2]) {
      testWidgets(
        'its footer fits a 320-wide phone with ten coins chosen at ${textScale}x text',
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
          final coins = [
            for (var i = 0; i < 10; i++) _coin('c$i', value: 123456789),
          ];

          // Opened the way the send flow opens it: a bottom sheet at this width.
          await tester.pumpWidget(
            SettingsContext(
              settings: _FakeSettings(),
              child: MaterialApp(
                theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
                home: Scaffold(
                  body: Builder(
                    builder: (context) => TextButton(
                      onPressed: () => showBottomSheetOrDialog<List<Coin>>(
                        context,
                        title: const Text('Choose coins'),
                        builder: (context, scrollController) => CoinPicker(
                          coins: coins,
                          initiallySelected: coins.map(coinKey).toSet(),
                          tipHeight: 105,
                          scrollController: scrollController,
                        ),
                      ),
                      child: const Text('open'),
                    ),
                  ),
                ),
              ),
            ),
          );
          await tester.tap(find.text('open'));
          await tester.pumpAndSettle();

          expect(find.text('Use 10 coins'), findsOneWidget);
          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          // Ten coins of 123,456,789 sats.
          final totalText = find.descendant(
            of: find.byWidgetPredicate(
              (w) => w is SatoshiText && w.value == 1234567890,
            ),
            matching: find.byType(RichText),
          );
          final total = tester.renderObject<RenderParagraph>(totalText);
          expect(total.text.toPlainText(), contains('12.34 567 890'));
          expect(
            total.debugHasOverflowShader,
            isFalse,
            reason: 'the whole total shows, not faded at the edge',
          );
          // A FittedBox that let the total keep its width would paint it past the picker's
          // edges without any overflow error or fade.
          final totalAt = tester.getRect(totalText);
          final pickerAt = tester.getRect(find.byType(CoinPicker));
          expect(totalAt.left, greaterThanOrEqualTo(pickerAt.left));
          expect(totalAt.right, lessThanOrEqualTo(pickerAt.right));
        },
      );
    }

    for (final textScale in [1.0, 2.0, 3.2]) {
      testWidgets(
        'a confirmed coin\'s row fits a 320-wide phone at ${textScale}x text',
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

          // Full width, as the Coins page lists coins, with the longest tag a row carries.
          await tester.pumpWidget(
            SettingsContext(
              settings: _FakeSettings(),
              child: MaterialApp(
                theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
                home: Scaffold(
                  body: ListView(
                    children: [
                      CoinTile(
                        coin: _coin('a', value: 123456789, height: 100),
                        tipHeight: 105,
                        leading: Checkbox(value: true, onChanged: (_) {}),
                      ),
                    ],
                  ),
                ),
              ),
            ),
          );

          expect(find.text('6 confirmations'), findsOneWidget);
          expect(tester.takeException(), isNull, reason: 'nothing overflows');
        },
      );
    }

    testWidgets('with nothing checked there is nothing to use', (tester) async {
      await _openPicker(tester, [_coin('a')]);

      expect(find.text('None selected'), findsOneWidget);
      final use = tester.widget<FilledButton>(
        find.widgetWithText(FilledButton, 'Use 0 coins'),
      );
      expect(use.onPressed, isNull);
    });
  });
}
