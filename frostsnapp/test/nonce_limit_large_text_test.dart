import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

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

class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  List<ActiveSignSession> activeSigningSessions({required KeyId keyId}) =>
      const [];
}

class _FakeSuperWallet extends _Stub implements SuperWallet {}

/// Taps the warning beside a limited figure, which opens its explanation.
Future<void> _openExplanation(
  WidgetTester tester,
  NonceLimitedAction action,
) async {
  coord = _FakeCoordinator();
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
            child: Center(
              child: NonceLimitWarning(
                action: action,
                maxInputs: 2,
                spendable: 1234567,
                total: 98765432,
              ),
            ),
          ),
        ),
      ),
    ),
  );
  await tester.tap(find.byType(NonceLimitWarning));
  await tester.pumpAndSettle();
}

/// The figures each explanation compares, by their label.
const _figures = {
  NonceLimitedAction.send: {
    'Spendable now': '0.01 234 567',
    'Owned': '0.98 765 432',
  },
  NonceLimitedAction.consolidate: {
    'Merging now': '0.01 234 567',
    'Selected': '0.98 765 432',
  },
};

void main() {
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  for (final MapEntry(key: action, value: figures) in _figures.entries) {
    for (final width in [...phoneWidths, 412.0]) {
      for (final textScale in [1.0, ...largeTextScales]) {
        testWidgets('the ${action.name} limit shows its figures whole at '
            '${width.round()} px and ${textScale}x text', (tester) async {
          setScreen(tester, width: width, textScale: textScale);
          await loadAppFonts(tester);
          await _openExplanation(tester, action);

          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          for (final MapEntry(key: label, value: amount) in figures.entries) {
            // The box that holds both figures. The dialog scrolls at large text, so the
            // figures can sit outside the dialog's own bounds.
            final box = find
                .ancestor(
                  of: paragraphOf(label),
                  matching: find.byType(Container),
                )
                .first;
            if (textScale == 1 && width >= 412) {
              expectBeside(tester, paragraphOf(label), amountOf(amount));
            }
            expectWholeText(
              tester,
              paragraphOf(label),
              within: box,
              wholeWords: wordsFitAt(textScale),
              textScale: textScale,
            );
            expectWholeText(
              tester,
              amountOf(amount),
              within: box,
              wholeWords: wordsFitAt(textScale),
              textScale: textScale,
            );
          }
          if (textScale == 1 && width >= 412) {
            expectSameRightEdge(tester, [
              for (final amount in figures.values) amountOf(amount),
            ]);
          }
        });
      }
    }
  }
}
