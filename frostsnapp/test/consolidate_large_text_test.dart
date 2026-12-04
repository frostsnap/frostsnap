import 'dart:math';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_stranded_coins.dart';

import 'support/large_text.dart';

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
  _FakeSelection(this.maxInputs);

  final int maxInputs;

  @override
  int threshold() => 1;

  @override
  int remaining() => 0;

  @override
  int maxSignableInputs() => maxInputs;

  @override
  void requireNonces({required int nonces}) {}

  @override
  List<SignerRow> rows() => const [];

  @override
  UnitBcast changes() => _FakeChanges();
}

class _FakeCoordinator extends _Stub implements Coordinator {
  _FakeCoordinator(this.maxInputs);

  final int maxInputs;

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSelection(maxInputs);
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

/// A merge of [count] coins.
class _FakePlan extends _Stub implements SendPlan {
  _FakePlan(this.count);

  final int count;

  @override
  int inputCount() => count;

  @override
  int inputTotal() => 1234567;

  @override
  int fee() => 400;

  @override
  int? changeValue() => 1234167;
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => _FakeState();
}

/// Opens a consolidation of the wallet's five coins the way the wallet's More menu does, with
/// devices that can sign [maxInputs] coins at once.
Future<void> _openConsolidate(
  WidgetTester tester, {
  required int maxInputs,
}) async {
  coord = _FakeCoordinator(maxInputs);
  await tester.pumpWidget(
    SettingsContext(
      settings: StillSettings(),
      child: MaterialApp(
        theme: appTheme(),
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
                  builder: (_, scrollController) =>
                      WalletContext.of(context)!.wrap(
                        ConsolidatePage(
                          scrollController: scrollController,
                          planner: (_, cap) =>
                              _FakePlan(min(cap ?? _coins, _coins)),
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
  );
  await tester.tap(find.text('open'));
  await tester.pumpAndSettle();
}

const _coins = 5;

/// The summary rows the devices' limit leads to, each a label and the amount beside it, if any.
const _summaries = {
  'a capped merge': (
    maxInputs: 2,
    rows: {
      'Merging 2 of 5 coins': '0.01 234 567',
      'Fee': '0.00 000 400',
      'Returning to this wallet': '0.01 234 167',
    },
  ),
  'a whole merge': (
    maxInputs: 100,
    rows: {'Consolidating 5 coins': '0.01 234 567'},
  ),
  'no merge': (maxInputs: 0, rows: {'No coins can be merged': null}),
};

void main() {
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  for (final MapEntry(key: summary, value: (:maxInputs, :rows))
      in _summaries.entries) {
    for (final width in [...phoneWidths, 412.0]) {
      for (final textScale in [1.0, ...largeTextScales]) {
        testWidgets(
          'the summary of $summary shows whole at ${width.round()} px and '
          '${textScale}x text',
          (tester) async {
            setScreen(tester, width: width, textScale: textScale);
            await loadAppFonts(tester);
            await _openConsolidate(tester, maxInputs: maxInputs);

            expect(tester.takeException(), isNull, reason: 'nothing overflows');
            for (final MapEntry(key: label, value: amount) in rows.entries) {
              final row = find
                  .ancestor(
                    of: paragraphOf(label),
                    matching: find.byType(ListTile),
                  )
                  .first;
              expectWholeText(
                tester,
                paragraphOf(label),
                within: row,
                wholeWords: wordsFitAt(textScale),
                textScale: textScale,
              );
              if (amount != null && textScale == 1 && width >= 412) {
                expectBeside(tester, paragraphOf(label), amountOf(amount));
              }
              if (amount != null) {
                expectWholeText(
                  tester,
                  amountOf(amount),
                  within: row,
                  wholeWords: wordsFitAt(textScale),
                  textScale: textScale,
                );
              }
            }
            if (rows.containsKey('Fee')) {
              final feeRow = find
                  .ancestor(
                    of: paragraphOf('Fee'),
                    matching: find.byType(ListTile),
                  )
                  .first;
              expectWholeText(
                tester,
                find.descendant(
                  of: feeRow,
                  matching: paragraphOf('3.0 sat/vB'),
                ),
                within: feeRow,
                wholeWords: wordsFitAt(textScale),
                textScale: textScale,
              );
              if (textScale == 1 && width >= 412) {
                expectSameRightEdge(tester, [
                  amountOf(rows['Fee']!),
                  amountOf(rows['Returning to this wallet']!),
                ]);
              }
            }
          },
        );
      }
    }
  }
}
