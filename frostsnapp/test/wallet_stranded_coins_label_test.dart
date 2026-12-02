import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_stranded_coins.dart';

import 'support/coin_fakes.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

class _FakeChanges extends _Stub implements UnitBcast {
  @override
  Stream<void> watch() => const Stream.empty();
}

class _FakeAccessStructure extends _Stub implements AccessStructure {
  @override
  AccessStructureId accessStructureId() =>
      AccessStructureId(field0: U8Array32(Uint8List(32)));
}

class _FakeSelection extends _Stub implements SignerSelection {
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
      _FakeSelection();
}

class _FakeState extends _Stub implements BuildTxState {
  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  void setAccessId({required AccessStructureId accessId}) {}

  @override
  ConfirmationEstimates? confirmationEstimates() =>
      const ConfirmationEstimates(lastRefresh: 0, low: 1, medium: 2, high: 5);

  @override
  UnitBcast changes() => _FakeChanges();

  @override
  double? feerate() => 3.0;

  @override
  int? confirmationBlocksOfFeerate() => 2;

  @override
  void dispose() {}
}

class _FakePsbtManager extends _Stub implements PsbtManager {}

class _FakePlan extends _Stub implements SendPlan {
  @override
  int inputCount() => 2;

  @override
  int inputTotal() => 30000;

  @override
  int fee() => 400;

  @override
  int? changeValue() => 29600;
}

/// Records what the consolidation committed with, then refuses the commit, which ends the flow
/// there.
class _FakeSuperWallet extends _Stub implements SuperWallet {
  final committed = <String>[];

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => _FakeState();

  @override
  UnsignedTx commitSend({
    required Coordinator coord,
    required SendPlan plan,
    required String label,
  }) {
    committed.add(label);
    throw StateError('stop here');
  }
}

Future<_FakeSuperWallet> _openConsolidate(WidgetTester tester) async {
  coord = _FakeCoordinator();
  final superWallet = _FakeSuperWallet();
  await tester.pumpWidget(
    FrostsnapContext(
      logStream: const Stream.empty(),
      appCtx: AppCtx(settings: FakeSettings(), psbtManager: _FakePsbtManager()),
      child: SettingsContext(
        settings: FakeSettings(),
        child: MaterialApp(
          home: Scaffold(
            body: WalletContext(
              wallet: Wallet(
                superWallet: superWallet,
                masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
              ),
              txStream: const Stream.empty(),
              backupStream: const Stream.empty(),
              signingSessionSignals: const Stream.empty(),
              child: SingleChildScrollView(
                child: ConsolidatePage(planner: (_, _) => _FakePlan()),
              ),
            ),
          ),
        ),
      ),
    ),
  );
  await tester.pumpAndSettle();
  return superWallet;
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
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  /// A consolidation is a send, so it asks for a label before signing, like any other send.
  testWidgets('a consolidation asks for a label before Sign', (tester) async {
    await _openConsolidate(tester);
    expect(_field, findsOneWidget);
    expect(_sign(tester).enabled, isFalse);

    await tester.enterText(_field, '​');
    await tester.pump();
    expect(_sign(tester).enabled, isFalse, reason: 'nothing visible');

    await tester.enterText(_field, 'Tidy up');
    await tester.pump();
    expect(_sign(tester).enabled, isTrue);
  });

  testWidgets('the label goes into the commit', (tester) async {
    final wallet = await _openConsolidate(tester);
    await tester.enterText(_field, '  Tidy up ');
    await tester.pump();
    await tester.tap(find.text('Sign transaction'));
    await tester.pumpAndSettle();

    expect(wallet.committed.first, 'Tidy up');
  });

  /// On a phone the page is a bottom sheet, and the keyboard opens over the bottom of the
  /// screen. The Label field and Sign stay above the keyboard.
  testWidgets('the keyboard leaves the Label field and Sign in sight', (
    tester,
  ) async {
    const screen = Size(412, 640);
    const keyboard = 300.0;
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = screen;
    addTearDown(tester.view.reset);
    coord = _FakeCoordinator();
    await tester.pumpWidget(
      FrostsnapContext(
        logStream: const Stream.empty(),
        appCtx: AppCtx(
          settings: FakeSettings(),
          psbtManager: _FakePsbtManager(),
        ),
        child: SettingsContext(
          settings: FakeSettings(),
          child: MaterialApp(
            home: Scaffold(
              body: WalletContext(
                wallet: Wallet(
                  superWallet: _FakeSuperWallet(),
                  masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
                ),
                txStream: const Stream.empty(),
                backupStream: const Stream.empty(),
                signingSessionSignals: const Stream.empty(),
                child: Builder(
                  builder: (context) => TextButton(
                    onPressed: () => showBottomSheetOrDialog(
                      context,
                      title: const Text('Consolidate'),
                      builder: (sheet, scrollController) =>
                          WalletContext.of(context)!.wrap(
                            ConsolidatePage(
                              scrollController: scrollController,
                              planner: (_, _) => _FakePlan(),
                            ),
                          ),
                    ),
                    child: const Text('open'),
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.text('open'));
    await tester.pumpAndSettle();
    await tester.tap(_field);
    tester.view.viewInsets = const FakeViewPadding(bottom: keyboard);
    await tester.pumpAndSettle();

    for (final shown in [_field, find.text('Sign transaction')]) {
      final rect = tester.getRect(shown);
      expect(rect.top, greaterThanOrEqualTo(0), reason: '$shown is on screen');
      expect(
        rect.bottom,
        lessThanOrEqualTo(screen.height - keyboard),
        reason: '$shown sits above the keyboard',
      );
      expect(
        shown.hitTestable(),
        findsOneWidget,
        reason: '$shown can be tapped',
      );
    }
  });
}
