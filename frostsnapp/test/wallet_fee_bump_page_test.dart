import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/fee_bump.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_fee_bump.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakeApi implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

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

class _FakeBcast implements UnitBcast {
  @override
  Stream<void> watch() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAccessStructure implements AccessStructure {
  @override
  AccessStructureId accessStructureId() =>
      AccessStructureId(field0: U8Array32(Uint8List(32)));

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// The fee picker's state, which refuses every question once disposed, as the Rust handle does.
class _FakeBuildTxState implements BuildTxState {
  double? rate;
  bool disposed = false;

  T _live<T>(T answer) {
    if (disposed) throw StateError('asked a disposed BuildTxState');
    return answer;
  }

  @override
  List<AccessStructure> accessStructures() => _live([_FakeAccessStructure()]);

  @override
  void setAccessId({required AccessStructureId accessId}) => _live(null);

  @override
  ConfirmationEstimates? confirmationEstimates() => _live(null);

  @override
  Future<ConfirmationEstimates?> refreshConfirmationEstimates() async =>
      _live(null);

  @override
  bool isRefreshingConfirmationEstimates() => _live(false);

  @override
  ConfirmationTarget confirmationTarget() =>
      _live(const ConfirmationTarget.medium());

  @override
  UnitBcast changes() => _live(_FakeBcast());

  @override
  double? feerate() => _live(rate);

  @override
  void dispose() => disposed = true;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSelection implements SignerSelection {
  @override
  int maxSignableInputs() => 8;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSelection();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  final state = _FakeBuildTxState();
  int plans = 0;

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => state;

  @override
  FeeBumpPlan planIncreaseFee({
    required MasterAppkey masterAppkey,
    required String txid,
    required double feerate,
    int? maxInputs,
    required PsbtManager psbtManager,
  }) {
    plans += 1;
    throw const FeeBumpPlanError(message: 'not planned', rateDependent: true);
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A screen with a button that opens the bump page as its own route.
Widget _harness(_FakeSuperWallet superWallet) {
  final masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));
  Widget wrap(Widget child) => SettingsContext(
    settings: _FakeSettings(),
    child: WalletContext(
      wallet: Wallet(superWallet: superWallet, masterAppkey: masterAppkey),
      txStream: const Stream.empty(),
      backupStream: const Stream.empty(),
      signingSessionSignals: const Stream.empty(),
      child: child,
    ),
  );
  return MaterialApp(
    home: Builder(
      builder: (context) => Scaffold(
        body: TextButton(
          onPressed: () => Navigator.of(context).push(
            MaterialPageRoute(
              builder: (_) => wrap(
                Scaffold(
                  body: FeeBumpPage(txid: 'ab' * 32, bump: FeeBump.increaseFee),
                ),
              ),
            ),
          ),
          child: const Text('open'),
        ),
      ),
    ),
  );
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
  });

  testWidgets('dismissing the first feerate pick leaves the bump', (
    tester,
  ) async {
    final wallet = _FakeSuperWallet();
    await tester.pumpWidget(_harness(wallet));
    await tester.tap(find.text('open'));
    // The page spins until it has a plan, so it never settles. A second is plenty for the
    // route, the first frame's callback and the picker to open.
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Feerate'), findsOneWidget);

    // Estimates arrive while the picker is up, which sets a rate nobody chose.
    wallet.state.rate = 5.0;
    await tester.tapAt(const Offset(5, 5));
    await tester.pumpAndSettle();

    expect(find.byType(FeeBumpPage), findsNothing);
    expect(wallet.plans, 0);
  });

  testWidgets('a page closed under its picker leaves the picker working', (
    tester,
  ) async {
    final wallet = _FakeSuperWallet();
    await tester.pumpWidget(_harness(wallet));
    await tester.tap(find.text('open'));
    // The page spins until it has a plan, so it never settles. A second is plenty for the
    // route, the first frame's callback and the picker to open.
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    final page = ModalRoute.of(tester.element(find.byType(FeeBumpPage)))!;

    Navigator.of(tester.element(find.text('Feerate'))).removeRoute(page);
    await tester.pump(const Duration(seconds: 1));
    // The picker outlives the page and still works.
    await tester.tap(find.text('Custom'));
    await tester.pump(const Duration(seconds: 1));
    expect(tester.takeException(), isNull);
    expect(wallet.state.disposed, isFalse);

    await tester.tapAt(const Offset(5, 5));
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    expect(
      wallet.state.disposed,
      isTrue,
      reason: 'disposed once the picker closes',
    );
    expect(wallet.plans, 0);
  });
}
