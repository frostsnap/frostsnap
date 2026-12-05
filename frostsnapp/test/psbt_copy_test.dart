import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/wallet_tx_details.dart';

import 'support/rust_lib.dart';

/// A real PSBT from Bitcoin Core's `walletcreatefundedpsbt`, the one the Rust tests read.
final _corePsbt = File(
  '../frostsnap_coordinator/tests/fixtures/core_selfsend.psbt',
).readAsBytesSync();

void main() {
  setUpAll(initRustLibForTests);

  testWidgets('Copy PSBT puts the Base64 form on the clipboard', (
    tester,
  ) async {
    final copied = <String>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') {
          copied.add((call.arguments as Map)['text'] as String);
        }
        return null;
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    final psbt = parseImportedPsbt(bytes: _corePsbt);

    await tester.pumpWidget(
      MaterialApp(
        navigatorKey: rootNavKey,
        home: Scaffold(
          body: Builder(
            builder: (context) => TextButton(
              onPressed: () => showExportPsbtDialog(context, psbt),
              child: const Text('export'),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.text('export'));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));

    // The QR fills the dialog's width, so the buttons start below a short test window.
    await tester.ensureVisible(find.text('Copy PSBT'));
    await tester.pump();
    await tester.tap(find.text('Copy PSBT'));
    await tester.pump();

    expect(copied, [base64Encode(_corePsbt)]);
    // The "Copied" chip leaves on a timer.
    await tester.pump(const Duration(seconds: 2));
  });
}
