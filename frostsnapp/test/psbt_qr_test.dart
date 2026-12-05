import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/camera/camera.dart';
import 'package:frostsnap/psbt.dart';
import 'package:frostsnap/src/rust/api/qr.dart';

import 'support/rust_lib.dart';

void main() {
  setUpAll(initRustLibForTests);

  test('notices show with the progress of the code being scanned', () {
    final reporter = PsbtScanReporter();
    expect(
      reporter.report(const QrDecoderStatus.progress(progress: 0.25)).progress,
      0.25,
    );

    final tooLarge = reporter.report(
      const QrDecoderStatus.tooLarge(progress: 0.3),
    );
    expect(tooLarge.error, psbtTooLargeToScan);
    expect(tooLarge.progress, 0.3);

    final unreadable = reporter.report(
      const QrDecoderStatus.unreadable(progress: 0.4),
    );
    expect(unreadable.error, psbtUnreadable);
    expect(unreadable.progress, 0.4);
    // a frame dropped while busy shows the progress the notice carried
    expect(reporter.progress, 0.4);

    final later = reporter.report(
      const QrDecoderStatus.progress(progress: 0.5),
    );
    expect(later.error, isNull);
    expect(later.progress, 0.5);

    final psbt = Uint8List.fromList([0x70, 0x73, 0x62, 0x74, 0xff]);
    expect(reporter.report(QrDecoderStatus.decoded(psbt)).result, psbt);
  });

  testWidgets('a PSBT too large for a QR code says so instead', (tester) async {
    // its CBOR wrapping takes it just over the 1 MiB the scanner accepts
    final tooLarge = Uint8List((1 << 20) - 4);
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: AnimatedQr(input: tooLarge)),
      ),
    );
    expect(
      find.textContaining('too large to show as a QR code'),
      findsOneWidget,
    );
  });
}
