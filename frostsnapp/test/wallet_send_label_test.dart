import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart' show OutPoint;
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_send.dart';
import 'package:frostsnap/wallet_send_controllers.dart';

import 'support/coin_fakes.dart';
import 'support/rust_lib.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeChanges extends _Stub implements UnitBcast {
  _FakeChanges([this.changed = const Stream.empty()]);

  final Stream<void> changed;

  @override
  Stream<void> watch() => changed;
}

class _FakeAccessStructure extends _Stub implements AccessStructure {
  @override
  AccessStructureId accessStructureId() =>
      AccessStructureId(field0: U8Array32(Uint8List(32)));
}

/// A threshold already met, so the signers step waits on nothing but the label.
class _FakeSignerSelection extends _Stub implements SignerSelection {
  @override
  int threshold() => 1;

  @override
  int remaining() => 0;

  @override
  int maxSignableInputs() => 100;

  @override
  void requireNonces({required int nonces}) {}

  @override
  List<SignerRow> rows() => const [];

  @override
  UnitBcast changes() => _FakeChanges();
}

class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSignerSelection();
}

class _FakePlan extends _Stub implements SendPlan {
  @override
  int fee() => 200;

  @override
  int? changeValue() => 5000;

  @override
  int inputCount() => 1;

  @override
  int inputTotal() => 15200;

  @override
  int? recipientValue({required int index}) => 10000;
}

/// The send form with a recipient and an amount the wallet can pay.
class _FakeBuildTxState extends _Stub implements BuildTxState {
  int? typed;

  /// Like the bridge's, an edit announces itself, which is what rebuilds the page.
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
      20000;

  @override
  int? availableAmountIgnoringNonces({required int recipient}) => 20000;

  @override
  int? availableAmountIfUnfrozen({required int recipient}) => 20000;

  @override
  int amount({required int recipient, required int maxInputs}) {
    final typed = this.typed;
    if (typed == null) throw const AmountError.unspecifiedAmount();
    return typed;
  }

  @override
  void setAmount({required int recipient, required int amount}) {
    typed = amount;
    _changed.add(null);
  }

  @override
  void clearAmount({required int recipient}) {
    typed = null;
    _changed.add(null);
  }

  @override
  bool isSendMax({required int recipient}) => false;

  @override
  List<OutPoint>? selectedCoins() => null;

  @override
  bool selectedCoinsUnavailable() => false;

  @override
  SendPlan tryFinish({required int maxInputs}) => _FakePlan();

  @override
  void dispose() {}
}

/// Records what the send was committed with, then refuses the commit, which ends the flow there
/// the way a coin spent mid-send ends the flow.
class _FakeSuperWallet extends _Stub implements SuperWallet {
  final state = _FakeBuildTxState();
  final committedLabels = <String?>[];

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => state;

  @override
  List<Coin> listCoins({required MasterAppkey masterAppkey}) => [
    fakeCoin('a', value: 20000),
  ];

  @override
  int height() => 105;

  @override
  String? ownedAddressLabel({
    required MasterAppkey masterAppkey,
    required String addressStr,
  }) => null;

  @override
  UnsignedTx commitSend({
    required Coordinator coord,
    required SendPlan plan,
    required String label,
  }) {
    committedLabels.add(label);
    throw StateError('stop here');
  }
}

/// Opens the send page, enters a recipient and confirms the amount, which reaches the signers
/// step.
Future<_FakeSuperWallet> _openSignersStep(
  WidgetTester tester, {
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
  coord = _FakeCoordinator();
  final wallet = _FakeSuperWallet();
  await tester.pumpWidget(
    SettingsContext(
      settings: FakeSettings(),
      child: MaterialApp(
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
  await tester.enterText(
    find.descendant(
      of: find.byType(AmountInput),
      matching: find.byType(TextField),
    ),
    '10000',
  );
  await tester.pumpAndSettle();
  await tester.tap(find.byIcon(Icons.done));
  await tester.pumpAndSettle();
  expect(find.text('Select Signers'), findsOneWidget);
  // The step scrolls itself into view after a delay, and unmounting before the scroll runs
  // trips over its own context.
  await tester.pump(const Duration(seconds: 1));
  await tester.pumpAndSettle();
  return wallet;
}

/// Unmounts the page and lets the timers it started run out.
Future<void> _close(WidgetTester tester) async {
  await tester.pumpWidget(const SizedBox());
  await tester.pump(const Duration(seconds: 2));
}

Finder get _field => find.widgetWithText(TextField, 'Label');

ButtonStyleButton _sign(WidgetTester tester) =>
    tester.widget<ButtonStyleButton>(
      find.ancestor(
        of: find.text('Sign transaction'),
        matching: find.byWidgetPredicate((w) => w is ButtonStyleButton),
      ),
    );

void main() {
  setUpAll(() async {
    // Typing an amount parses it in Rust.
    await initRustLibForTests();
  });

  testWidgets('the signers step asks for a label', (tester) async {
    await _openSignersStep(tester);
    expect(_field, findsOneWidget);
    await _close(tester);
  });

  testWidgets('Sign waits for a label', (tester) async {
    await _openSignersStep(tester);
    expect(_sign(tester).enabled, isFalse);

    await tester.enterText(_field, '   ');
    await tester.pump();
    expect(_sign(tester).enabled, isFalse, reason: 'blank is not a label');

    await tester.enterText(_field, 'Rent');
    await tester.pump();
    expect(_sign(tester).enabled, isTrue);
    await _close(tester);
  });

  testWidgets('the label goes into the commit', (tester) async {
    final wallet = await _openSignersStep(tester);
    await tester.enterText(_field, '  Rent for March ');
    await tester.pump();
    await tester.tap(find.text('Sign transaction'));
    await tester.pump();

    expect(wallet.committedLabels, ['Rent for March']);
    await _close(tester);
  });

  testWidgets('a label with nothing visible keeps Sign off', (tester) async {
    await _openSignersStep(tester);
    for (final invisible in ['\u200b', '\u0001', '\t']) {
      await tester.enterText(_field, invisible);
      await tester.pump();
      expect(_sign(tester).enabled, isFalse, reason: jsonEncode(invisible));
    }
    await _close(tester);
  });

  // The send page's own Fee row already overflows at 2x text below 412 px, and at 3.2x in any
  // bottom sheet, before the label field is drawn. Phones keep their layout in this change, so
  // the larger sizes are drawn at the narrowest window the existing page takes.
  for (final (width, textScale) in [
    (320.0, 1.0),
    (320.0, 1.3),
    (412.0, 2.0),
    (1280.0, 3.2),
  ]) {
    testWidgets(
      'the field fits ${width.round()} px at ${textScale}x text with the longest label',
      (tester) async {
        await _openSignersStep(
          tester,
          window: Size(width, 1400),
          textScale: textScale,
        );
        await tester.enterText(_field, 'مرحبا 🧡 ${'Rent for March ' * 18}');
        await tester.pump();

        expect(tester.takeException(), isNull, reason: 'nothing overflows');
        final field = tester.getRect(_field);
        final card = tester.getRect(
          find.ancestor(of: _field, matching: find.byType(Card)).first,
        );
        expect(field.left, greaterThanOrEqualTo(card.left));
        expect(field.right, lessThanOrEqualTo(card.right));
        await _close(tester);
      },
    );
  }
}
