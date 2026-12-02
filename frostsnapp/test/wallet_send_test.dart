import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart' show RenderParagraph;
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart' show OutPoint;
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart' show SatoshiText;
import 'package:frostsnap/wallet_coins.dart';
import 'package:frostsnap/wallet_send.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/coin_fakes.dart';
import 'support/rust_lib.dart';

const _cantCoverFee = 'The selected coins can\'t cover the fee.';

/// Builds the line as the amount step does, and returns what it built.
Future<Widget?> _buildLine(
  WidgetTester tester, {
  required bool isSendMax,
  required Widget? amountErr,
}) async {
  Widget? line;
  await tester.pumpWidget(
    MaterialApp(
      home: Scaffold(
        body: Builder(
          builder: (context) {
            line = sendMaxErrorLine(
              context,
              isSendMax: isSendMax,
              amountErr: amountErr,
            );
            return line ?? const SizedBox.shrink();
          },
        ),
      ),
    ),
  );
  return line;
}

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeChanges extends _Stub implements UnitBcast {
  _FakeChanges(this.changed);

  final Stream<void> changed;

  @override
  Stream<void> watch() => changed;
}

class _FakeAccessStructure extends _Stub implements AccessStructure {
  @override
  AccessStructureId accessStructureId() =>
      AccessStructureId(field0: U8Array32(Uint8List(32)));
}

class _FakeSignerSelection extends _Stub implements SignerSelection {
  _FakeSignerSelection(this.maxInputs);

  final int maxInputs;

  @override
  int threshold() => 2;

  @override
  int maxSignableInputs() => maxInputs;
}

class _FakeCoordinator extends _Stub implements Coordinator {
  _FakeCoordinator(this.maxInputs);

  /// How many inputs the signers' nonces allow at once.
  final int maxInputs;

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSignerSelection(maxInputs);
}

/// The bridge's send state, with only what the recipient and amount steps read, and the coin
/// choice the picker writes. Like the bridge's, an edit announces a change only when it changes
/// something.
class _FakeBuildTxState extends _Stub implements BuildTxState {
  List<OutPoint>? selected;

  /// What the chosen coins, or the wallet, could send with nonces to spare.
  int available = 20000;

  /// What they can send within the signers' input cap, when the cap is what limits it.
  int? cappedAvailable;

  /// What frozen coins would add to an automatic send if they were unfrozen.
  int frozen = 0;

  /// Whether a chosen coin has been spent or frozen since it was chosen.
  bool selectionGone = false;

  /// A manual choice is spent whole, as the bridge spends it, so one over the cap sends nothing.
  bool _overCap(int maxInputs) => (selected?.length ?? 0) > maxInputs;

  /// The amount typed, in sats.
  int? typed;

  bool sendMax = false;

  final _changed = StreamController<void>.broadcast();

  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  void setAccessId({required AccessStructureId accessId}) {}

  @override
  ConfirmationEstimates? confirmationEstimates() =>
      const ConfirmationEstimates(lastRefresh: 0, low: 1, medium: 2, high: 5);

  @override
  UnitBcast changes() => _FakeChanges(_changed.stream);

  @override
  int? confirmationBlocksOfFeerate() => 2;

  @override
  double? feerate() => 3.0;

  @override
  void setRecipientWithUri({required int recipient, required String uri}) {}

  @override
  Recipient? recipient({required int recipient}) => null;

  @override
  int? availableAmount({required int recipient, required int maxInputs}) =>
      _overCap(maxInputs) ? 0 : cappedAvailable ?? available;

  @override
  int? availableAmountIgnoringNonces({required int recipient}) => available;

  @override
  int? availableAmountIfUnfrozen({required int recipient}) =>
      available + frozen;

  @override
  int amount({required int recipient, required int maxInputs}) {
    final chosen = selected?.length;
    if (chosen != null && chosen > maxInputs) {
      throw AmountError.tooManyCoinsChosen(
        chosen: chosen,
        maxInputs: maxInputs,
      );
    }
    final typed = this.typed;
    if (typed == null) throw const AmountError.unspecifiedAmount();
    final available = availableAmount(
      recipient: recipient,
      maxInputs: maxInputs,
    )!;
    // As the bridge names it: an amount only the frozen coins would cover.
    if (selected == null &&
        typed > this.available &&
        typed <= this.available + frozen) {
      throw const AmountError.needsFrozenCoins();
    }
    if (typed > available) {
      throw AmountError.targetExceedsAvailable(
        target: typed,
        available: available,
      );
    }
    return typed;
  }

  @override
  void setAmount({required int recipient, required int amount}) {
    if (typed == amount) return;
    typed = amount;
    _changed.add(null);
  }

  @override
  void clearAmount({required int recipient}) {
    if (typed == null) return;
    typed = null;
    _changed.add(null);
  }

  @override
  bool isSendMax({required int recipient}) => sendMax;

  @override
  bool toggleSendMax({required int recipient, int? fallbackAmount}) {
    final was = sendMax;
    sendMax = !sendMax;
    _changed.add(null);
    return was;
  }

  @override
  List<OutPoint>? selectedCoins() => selected;

  @override
  bool selectedCoinsUnavailable() => selectionGone;

  @override
  void setSelectedCoins({required List<OutPoint> outpoints}) {
    selected = outpoints;
    _changed.add(null);
  }

  @override
  void useAutomaticCoins() {
    if (selected == null) return;
    selected = null;
    _changed.add(null);
  }

  @override
  void dispose() {}
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  _FakeSuperWallet(this.state, this.coins);

  final _FakeBuildTxState state;
  final List<Coin> coins;

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => state;

  @override
  List<Coin> listCoins({required MasterAppkey masterAppkey}) => coins;

  @override
  int height() => 105;

  @override
  String? ownedAddressLabel({
    required MasterAppkey masterAppkey,
    required String addressStr,
  }) => null;
}

const _automaticHint = 'The wallet chooses which coins to spend.';
const _selectedHint = 'This payment spends exactly the selected coins.';

/// The sizes the send page is drawn at: a bottom sheet on a phone, a dialog on a desktop.
const _windows = {
  'on a phone': Size(360, 780),
  'on a desktop': Size(1280, 800),
};

/// Opens the send page the way the wallet does, then enters a recipient to reach the amount
/// step. Returns the send state, which holds the coin choice.
Future<_FakeBuildTxState> _openAmountStep(
  WidgetTester tester,
  Size window, {
  void Function(_FakeBuildTxState state)? before,
  int maxInputs = 100,
  List<OutPoint>? initialCoins,
}) async {
  tester.view.physicalSize = window;
  tester.view.devicePixelRatio = 1.0;
  addTearDown(tester.view.reset);
  await tester.runAsync(
    () => GoogleFonts.pendingFonts([
      GoogleFonts.notoSansMono(),
      GoogleFonts.notoSansTextTheme(),
    ]),
  );
  coord = _FakeCoordinator(maxInputs);
  final state = _FakeBuildTxState();
  before?.call(state);
  final wallet = _FakeSuperWallet(state, [
    fakeCoin('a', value: 12000),
    fakeCoin('b', value: 8000),
  ]);

  await tester.pumpWidget(
    SettingsContext(
      settings: FakeSettings(),
      child: MaterialApp(
        theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
        home: Scaffold(
          body: Builder(
            builder: (context) => TextButton(
              onPressed: () => showBottomSheetOrDialog(
                context,
                title: const Text('Send'),
                builder: (context, scrollController) => WalletSendPage(
                  scrollController: scrollController,
                  superWallet: wallet,
                  masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
                  txStream: const Stream.empty(),
                  initialCoins: initialCoins,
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

  await tester.enterText(
    find.byType(AddressInput),
    'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4',
  );
  await tester.tap(find.byIcon(Icons.done));
  await tester.pumpAndSettle();
  return state;
}

/// The Coins row, found the way a screen reader finds it.
Finder get _coinsRow => find.bySemanticsLabel('Coins');

/// The text that draws `text`, whether a plain Text or a SatoshiText's spans.
Finder _drawing(String text) => find.byWidgetPredicate(
  (w) => w is RichText && w.text.toPlainText().contains(text),
);

/// Expects `text` to be painted inside the Wrap that lays it out. A FittedBox that let it keep
/// its width would paint it past the Wrap's edges without any overflow error or fade.
void _expectInsideItsWrap(WidgetTester tester, Finder text) {
  final textAt = tester.getRect(text);
  final wrapAt = tester.getRect(
    find.ancestor(of: text, matching: find.byType(Wrap)).first,
  );
  expect(textAt.left, greaterThanOrEqualTo(wrapAt.left - 0.5));
  expect(textAt.right, lessThanOrEqualTo(wrapAt.right + 0.5));
}

/// The Send Max button, which is a TextButton.
ButtonStyleButton _sendMaxButton(WidgetTester tester) =>
    tester.widget<ButtonStyleButton>(
      find.ancestor(
        of: find.text('Send Max'),
        matching: find.byWidgetPredicate((w) => w is TextButton),
      ),
    );

/// Whether keyboard focus is on `finder` or inside it.
bool _hasFocus(WidgetTester tester, Finder finder) {
  final focused = FocusManager.instance.primaryFocus?.context;
  if (focused is! Element) return false;
  final target = tester.element(finder);
  var inside = focused == target;
  focused.visitAncestorElements((element) {
    inside = inside || element == target;
    return !inside;
  });
  return inside;
}

TextStyle? _styleOf(WidgetTester tester, Finder text) => tester
    .widget<RichText>(
      find.descendant(of: text, matching: find.byType(RichText)),
    )
    .text
    .style;

void main() {
  setUpAll(() async {
    // The fonts the app ships, from its own assets, so widths are the ones a phone lays out.
    GoogleFonts.config.allowRuntimeFetching = false;
    // Typing an amount parses it in Rust.
    await initRustLibForTests();
  });

  group('the Coins row on the amount step', () {
    for (final MapEntry(key: where, value: window) in _windows.entries) {
      testWidgets('is a button named Coins that opens the picker $where', (
        tester,
      ) async {
        await _openAmountStep(tester, window);

        expect(_coinsRow, findsOneWidget);
        expect(
          tester.getSemantics(_coinsRow),
          containsSemantics(
            label: 'Coins',
            value: 'Automatic',
            hint: _automaticHint,
            isButton: true,
            hasTapAction: true,
          ),
        );
        expect(find.text(_automaticHint), findsOneWidget);

        await tester.tap(_coinsRow);
        await tester.pumpAndSettle();
        expect(find.byType(CoinPicker), findsOneWidget);
        expect(find.text('Choose coins'), findsOneWidget);
      });

      testWidgets('shows the choice the picker returns $where', (tester) async {
        final state = await _openAmountStep(tester, window);

        await tester.tap(_coinsRow);
        await tester.pumpAndSettle();
        await tester.tap(find.text('Receive #0').first);
        await tester.pump();
        await tester.tap(find.text('Use 1 coin'));
        await tester.pumpAndSettle();

        expect(state.selected?.map((op) => op.toString()), ['a']);
        expect(
          tester.getSemantics(_coinsRow),
          containsSemantics(
            label: 'Coins',
            value: '1 selected',
            hint: _selectedHint,
          ),
        );
        expect(find.text(_selectedHint), findsOneWidget);

        // This time the way a screen reader opens it, through the node's tap action.
        tester.semantics.tap(find.semantics.byLabel('Coins'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Automatic'));
        await tester.pumpAndSettle();

        expect(state.selected, isNull);
        expect(
          tester.getSemantics(_coinsRow),
          containsSemantics(label: 'Coins', value: 'Automatic'),
        );
      });

      testWidgets('is reached with Tab and opened with Enter $where', (
        tester,
      ) async {
        await _openAmountStep(tester, window);

        for (var i = 0; i < 10 && !_hasFocus(tester, _coinsRow); i++) {
          await tester.sendKeyEvent(LogicalKeyboardKey.tab);
          await tester.pump();
        }
        expect(_hasFocus(tester, _coinsRow), isTrue);
        expect(
          tester.getSemantics(_coinsRow),
          containsSemantics(label: 'Coins', isFocused: true),
        );

        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();
        expect(find.byType(CoinPicker), findsOneWidget);
      });
    }
  });

  group('the Send Max row', () {
    for (final textScale in [1.0, 2.0]) {
      testWidgets('fits a 320-wide phone at ${textScale}x text', (
        tester,
      ) async {
        tester.platformDispatcher.textScaleFactorTestValue = textScale;
        addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
        await _openAmountStep(tester, const Size(320, 780));

        expect(find.text('Send Max'), findsOneWidget);
        expect(tester.takeException(), isNull, reason: 'nothing overflows');
        final balance = find.descendant(
          of: find.byType(SatoshiText),
          matching: find.byType(RichText),
        );
        expect(
          tester.renderObject<RenderParagraph>(balance).debugHasOverflowShader,
          isFalse,
          reason: 'the whole balance shows, not faded at the edge',
        );
        _expectInsideItsWrap(tester, balance);
      });
    }
  });

  group('the shortfall under a manual choice', () {
    // 1,234,567,890 sats short, which is wide in either unit.
    const typedInUnit = {'sat': '1234587890', '₿': '12.3458789'};
    const shownInUnit = {'sat': '1234567890 sat', '₿': '12.34 567 890'};
    for (final textScale in [1.0, 3.2]) {
      for (final unit in ['sat', '₿']) {
        testWidgets(
          'shows whole in $unit on a 320-wide phone at ${textScale}x text',
          (tester) async {
            tester.platformDispatcher.textScaleFactorTestValue = textScale;
            addTearDown(
              tester.platformDispatcher.clearTextScaleFactorTestValue,
            );
            await _openAmountStep(
              tester,
              const Size(320, 780),
              before: (state) => state.selected = [FakeOutPoint('a')],
            );
            // The unit is chosen before typing. The page draws the error in the unit of its
            // last build, and only an edit rebuilds it.
            if (unit == '₿') {
              await tester.tap(find.byIcon(Icons.swap_vert));
              await tester.pumpAndSettle();
            }
            await tester.enterText(
              find.descendant(
                of: find.byType(AmountInput),
                matching: find.byType(TextField),
              ),
              typedInUnit[unit]!,
            );
            await tester.pumpAndSettle();

            expect(tester.takeException(), isNull, reason: 'nothing overflows');
            expect(find.text('Exceeds the selected coins by '), findsOneWidget);
            final shortfall = _drawing(shownInUnit[unit]!);
            expect(shortfall, findsOneWidget);
            expect(
              tester
                  .renderObject<RenderParagraph>(shortfall)
                  .debugHasOverflowShader,
              isFalse,
              reason: 'the whole shortfall shows, not faded at the edge',
            );
            _expectInsideItsWrap(tester, shortfall);
          },
        );
      }
    }
  });

  group('the Send Max button', () {
    testWidgets('turns off when the chosen coins leave nothing to send', (
      tester,
    ) async {
      final state = await _openAmountStep(
        tester,
        _windows['on a phone']!,
        before: (state) {
          state.sendMax = true;
          state.available = 0;
        },
      );

      expect(_sendMaxButton(tester).onPressed, isNotNull);
      await tester.tap(find.text('Send Max'));
      await tester.pumpAndSettle();
      expect(state.sendMax, isFalse);
      expect(find.byType(AmountInput), findsOneWidget);
    });

    testWidgets('does not turn on with nothing to send', (tester) async {
      await _openAmountStep(
        tester,
        _windows['on a phone']!,
        before: (state) => state.available = 0,
      );

      expect(_sendMaxButton(tester).onPressed, isNull);
    });
  });

  group('the amount step under an input cap', () {
    for (final textScale in [1.0, 2.0, 3.2]) {
      testWidgets(
        'fits the Coins row and the limit button on a 320-wide phone at ${textScale}x text',
        (tester) async {
          tester.platformDispatcher.textScaleFactorTestValue = textScale;
          addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
          await _openAmountStep(
            tester,
            const Size(320, 780),
            maxInputs: 2,
            before: (state) => state.cappedAvailable = 15000,
          );

          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          final limit = find.byTooltip('Why is this limited?');
          expect(limit, findsOneWidget);
          final cardAt = tester.getRect(
            find.ancestor(of: _coinsRow, matching: find.byType(Card)).first,
          );
          for (final shown in [limit, _coinsRow]) {
            final at = tester.getRect(shown);
            expect(at.left, greaterThanOrEqualTo(cardAt.left));
            expect(at.right, lessThanOrEqualTo(cardAt.right));
          }
          final balance = find.descendant(
            of: find.byType(SatoshiText),
            matching: find.byType(RichText),
          );
          expect(
            tester
                .renderObject<RenderParagraph>(balance)
                .debugHasOverflowShader,
            isFalse,
            reason: 'the whole balance shows beside the limit button',
          );
          _expectInsideItsWrap(tester, balance);
        },
      );
    }

    testWidgets(
      'names both numbers when more coins are chosen than can be signed',
      (tester) async {
        await _openAmountStep(
          tester,
          _windows['on a phone']!,
          maxInputs: 2,
          before: (state) => state.selected = [
            FakeOutPoint('a'),
            FakeOutPoint('b'),
            FakeOutPoint('c'),
          ],
        );

        expect(
          find.text(
            'You chose 3 coins, and your devices can sign 2 coins at a time right now.',
          ),
          findsOneWidget,
        );
        expect(find.byTooltip('Why is this limited?'), findsOneWidget);
        expect(
          _sendMaxButton(tester).onPressed,
          isNull,
          reason:
              'a choice spent whole leaves nothing to send until it changes',
        );
      },
    );
  });

  group('long amount errors', () {
    // Each error at its full length, in the field, on a 320-wide phone.
    final cases = <String, (String, void Function(_FakeBuildTxState), String?)>{
      'too many coins chosen': (
        'You chose 3 coins, and your devices can sign 2 coins at a time right now.',
        (state) => state.selected = [
          FakeOutPoint('a'),
          FakeOutPoint('b'),
          FakeOutPoint('c'),
        ],
        null,
      ),
      'frozen coins needed': (
        'This amount needs your frozen coins. To send it, unfreeze them on '
            'the Coins page.',
        (state) => state.frozen = 1000000,
        '500000',
      ),
    };
    for (final MapEntry(key: name, value: (message, before, typed))
        in cases.entries) {
      for (final textScale in [1.0, 2.0, 3.2]) {
        testWidgets('show $name in full at ${textScale}x text', (tester) async {
          tester.platformDispatcher.textScaleFactorTestValue = textScale;
          addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
          await _openAmountStep(
            tester,
            const Size(320, 780),
            maxInputs: 2,
            before: before,
          );
          if (typed != null) {
            await tester.enterText(
              find.descendant(
                of: find.byType(AmountInput),
                matching: find.byType(TextField),
              ),
              typed,
            );
            await tester.pumpAndSettle();
          }

          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          final shown = find.text(message);
          expect(shown, findsOneWidget);
          final paragraph = tester.renderObject<RenderParagraph>(
            find.descendant(of: shown, matching: find.byType(RichText)),
          );
          expect(paragraph.didExceedMaxLines, isFalse, reason: 'not cut off');
          final at = tester.getRect(shown);
          final cardAt = tester.getRect(
            find.ancestor(of: _coinsRow, matching: find.byType(Card)).first,
          );
          expect(at.left, greaterThanOrEqualTo(cardAt.left));
          expect(at.right, lessThanOrEqualTo(cardAt.right));
          expect(at.bottom, lessThanOrEqualTo(cardAt.bottom));
        });
      }
    }
  });

  testWidgets('a choice with a coin gone since hides the limit button', (
    tester,
  ) async {
    await _openAmountStep(
      tester,
      _windows['on a phone']!,
      maxInputs: 2,
      before: (state) {
        state.selected = [
          FakeOutPoint('a'),
          FakeOutPoint('b'),
          FakeOutPoint('c'),
        ];
        state.selectionGone = true;
      },
    );

    expect(
      find.text('A selected coin was spent or frozen. Choose coins again.'),
      findsOneWidget,
    );
    expect(find.byTooltip('Why is this limited?'), findsNothing);
  });

  group('the line under the Coins row', () {
    testWidgets('under send max, says why ✓ is disabled, as the field would', (
      tester,
    ) async {
      await _buildLine(
        tester,
        isSendMax: true,
        amountErr: const Text(_cantCoverFee),
      );

      final text = find.text(_cantCoverFee);
      expect(text, findsOneWidget);
      final theme = Theme.of(tester.element(text));
      final style = _styleOf(tester, text);
      expect(style?.color, theme.colorScheme.error);
      expect(style?.fontSize, theme.textTheme.bodySmall?.fontSize);
    });

    testWidgets('under send max, carries an error of any cause', (
      tester,
    ) async {
      await _buildLine(
        tester,
        isSendMax: true,
        amountErr: Row(
          mainAxisSize: MainAxisSize.min,
          children: const [Text('Minimum amount is '), Text('546 sat')],
        ),
      );

      expect(find.text('Minimum amount is '), findsOneWidget);
      expect(find.text('546 sat'), findsOneWidget);
    });

    testWidgets('without send max, is not there: the amount field says it', (
      tester,
    ) async {
      final line = await _buildLine(
        tester,
        isSendMax: false,
        amountErr: const Text(_cantCoverFee),
      );

      expect(line, isNull);
    });

    testWidgets('under send max with nothing wrong, is not there', (
      tester,
    ) async {
      final line = await _buildLine(tester, isSendMax: true, amountErr: null);

      expect(line, isNull);
    });
  });

  group('the signers step', () {
    test('goes back when a chosen coin went, though the amount still holds', () {
      // Two coins chosen and one spent: the amount counts only the one left, so it is still
      // valid, while the plan on screen spends the coin that went.
      expect(
        signersStepMustGoBack(amountValid: true, selectedCoinsGone: true),
        isTrue,
      );
    });

    test('goes back when the amount is no longer valid', () {
      expect(
        signersStepMustGoBack(amountValid: false, selectedCoinsGone: false),
        isTrue,
      );
    });

    test('stays while the amount holds and every chosen coin is there', () {
      expect(
        signersStepMustGoBack(amountValid: true, selectedCoinsGone: false),
        isFalse,
      );
    });
  });

  group('Send opened with coins chosen, as the desktop Coins tab opens it', () {
    final desktop = _windows['on a desktop']!;

    testWidgets('spends exactly those coins', (tester) async {
      final state = await _openAmountStep(
        tester,
        desktop,
        initialCoins: [FakeOutPoint('a'), FakeOutPoint('c')],
      );
      expect([for (final coin in state.selected!) '$coin'], ['a', 'c']);
    });

    testWidgets('leaves the choice to the wallet when none were chosen', (
      tester,
    ) async {
      expect((await _openAmountStep(tester, desktop)).selected, isNull);
    });

    testWidgets('leaves the choice to the wallet for an empty choice', (
      tester,
    ) async {
      final state = await _openAmountStep(
        tester,
        desktop,
        initialCoins: const [],
      );
      expect(state.selected, isNull);
    });

    testWidgets('says so when the devices can\'t sign that many at once', (
      tester,
    ) async {
      await _openAmountStep(
        tester,
        desktop,
        maxInputs: 2,
        initialCoins: [FakeOutPoint('a'), FakeOutPoint('b'), FakeOutPoint('c')],
      );
      expect(
        find.text(
          'You chose 3 coins, and your devices can sign 2 coins at a time right now.',
        ),
        findsOneWidget,
      );
      expect(find.byTooltip('Why is this limited?'), findsOneWidget);
    });
  });
}
