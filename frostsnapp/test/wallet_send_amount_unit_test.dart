import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart' show SatoshiText;
import 'package:frostsnap/wallet_send.dart';
import 'package:frostsnap/wallet_send_controllers.dart';

import 'support/rust_lib.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSettings extends _Stub implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();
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
  @override
  int threshold() => 2;

  @override
  int maxSignableInputs() => 100;
}

class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSignerSelection();
}

/// The bridge's send state, with only what the recipient and amount steps read. Like the
/// bridge's, an edit announces a change only when it changes the amount in sats.
class _FakeBuildTxState extends _Stub implements BuildTxState {
  static const available = 20000;
  static const minNonDust = 330;

  /// The amount typed, in sats.
  int? typed;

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
      available;

  @override
  int? availableAmountIgnoringNonces({required int recipient}) => available;

  @override
  int amount({required int recipient, required int maxInputs}) {
    final typed = this.typed;
    if (typed == null) throw const AmountError.unspecifiedAmount();
    if (typed < minNonDust) {
      throw const AmountError.amountBelowDust(minNonDust: minNonDust);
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
  bool isSendMax({required int recipient}) => false;

  @override
  void dispose() {}
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  _FakeSuperWallet(this.state);

  final _FakeBuildTxState state;

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => state;

  @override
  String? ownedAddressLabel({
    required MasterAppkey masterAppkey,
    required String addressStr,
  }) => null;
}

/// Opens the send page and enters a recipient to reach the amount step.
Future<void> _openAmountStep(WidgetTester tester) async {
  coord = _FakeCoordinator();
  await tester.pumpWidget(
    SettingsContext(
      settings: _FakeSettings(),
      child: MaterialApp(
        home: Scaffold(
          body: WalletSendPage(
            superWallet: _FakeSuperWallet(_FakeBuildTxState()),
            masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
          ),
        ),
      ),
    ),
  );
  await tester.enterText(
    find.byType(AddressInput),
    'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4',
  );
  await tester.tap(find.byIcon(Icons.done));
  await tester.pumpAndSettle();
}

Future<void> _typeAmount(WidgetTester tester, String text) async {
  await tester.enterText(
    find.descendant(
      of: find.byType(AmountInput),
      matching: find.byType(TextField),
    ),
    text,
  );
  await tester.pumpAndSettle();
}

Future<void> _switchUnit(WidgetTester tester) async {
  await tester.tap(find.byIcon(Icons.swap_vert));
  await tester.pumpAndSettle();
}

/// Finds [matching] in the amount field, where its error shows, and nowhere else on the page.
Finder _inField(Finder matching) =>
    find.descendant(of: find.byType(AmountInput), matching: matching);

/// The amount the field's error names, drawn in bitcoin.
Finder _inBitcoin(int sats) => _inField(
  find.byWidgetPredicate((w) => w is SatoshiText && w.value == sats),
);

/// The amount the field's error names, drawn in sats.
Finder _inSats(int sats) => _inField(find.text('$sats sat'));

void main() {
  setUpAll(() async {
    // Typing an amount parses it in Rust.
    await initRustLibForTests();
  });

  // Each case types an amount in sat that shows an error, then switches the field to bitcoin
  // and back. Neither switch changes the amount in sats.
  final cases = {
    'Exceeds max by ': (typed: '25000', sats: 5000),
    'Minimum amount is ': (typed: '100', sats: _FakeBuildTxState.minNonDust),
  };
  for (final MapEntry(key: error, value: (:typed, :sats)) in cases.entries) {
    testWidgets('"$error" follows the field when the unit switches', (
      tester,
    ) async {
      await _openAmountStep(tester);
      await _typeAmount(tester, typed);
      expect(_inField(find.text(error)), findsOneWidget);
      expect(_inSats(sats), findsOneWidget);
      expect(_inBitcoin(sats), findsNothing);

      await _switchUnit(tester);
      expect(_inField(find.text(error)), findsOneWidget);
      expect(_inBitcoin(sats), findsOneWidget);
      expect(_inSats(sats), findsNothing);

      await _switchUnit(tester);
      expect(_inSats(sats), findsOneWidget);
      expect(_inBitcoin(sats), findsNothing);
    });
  }
}
