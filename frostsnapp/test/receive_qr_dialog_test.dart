import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/receive_qr_dialog.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:google_fonts/google_fonts.dart';
import 'package:pretty_qr_code/pretty_qr_code.dart';

import 'support/display_settings.dart';
import 'support/rust_lib.dart';

const _request =
    'bitcoin:bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr'
    '?amount=0.00025';

/// Dan's macOS window: 1600x1256 physical pixels.
const _shortDesktop = Size(800, 628);
const _phone = Size(390, 844);

/// Opens the dialog the way the receive page does, in a window of [size]
/// logical pixels. The returned list receives what the dialog closes with.
Future<List<bool?>> _openDialog(
  WidgetTester tester, {
  Size size = _shortDesktop,
  double pixelRatio = 2,
  RequestedAmount? amount,
  bool hideBalance = false,
  double textScale = 1,
}) async {
  tester.view.devicePixelRatio = pixelRatio;
  tester.view.physicalSize = size * pixelRatio;
  addTearDown(tester.view.reset);
  tester.platformDispatcher.textScaleFactorTestValue = textScale;
  addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
  final results = <bool?>[];
  await tester.pumpWidget(
    SettingsContext(
      settings: DisplaySettingsOnly(hideBalance: hideBalance),
      child: MaterialApp(
        home: Builder(
          builder: (context) => Scaffold(
            body: Center(
              child: TextButton(
                onPressed: () => showDialog<bool>(
                  context: context,
                  builder: (_) =>
                      ReceiveQrDialog(data: _request, amount: amount),
                ).then(results.add),
                child: const Text('Open'),
              ),
            ),
          ),
        ),
      ),
    ),
  );
  await tester.tap(find.text('Open'));
  await tester.pumpAndSettle();
  return results;
}

/// The dialog's own surface, the first Material under it.
Rect _dialogRect(WidgetTester tester) => tester.getRect(
  find
      .descendant(of: find.byType(Dialog), matching: find.byType(Material))
      .first,
);

bool _contains(Rect outer, Rect inner) =>
    outer.inflate(0.01).contains(inner.topLeft) &&
    outer.inflate(0.01).contains(inner.bottomRight);

/// The code, the amount and Done all sit inside the dialog, uncut, and the
/// dialog inside the window.
void _expectFits(WidgetTester tester, Size window) {
  expect(tester.takeException(), isNull);
  final dialog = _dialogRect(tester);
  final qr = tester.getRect(find.byType(PrettyQrView));
  final done = tester.getRect(find.widgetWithText(FilledButton, 'Done'));

  expect(_contains(Offset.zero & window, dialog), isTrue, reason: '$dialog');
  for (final part in [qr, done]) {
    expect(_contains(dialog, part), isTrue, reason: '$part in $dialog');
  }
  expect(qr.width, moreOrLessEquals(qr.height));
  expect(qr.width, greaterThanOrEqualTo(160));
}

void main() {
  setUpAll(() async {
    GoogleFonts.config.allowRuntimeFetching = false;
    await initRustLibForTests();
  });

  testWidgets('fits a short desktop window with an amount', (tester) async {
    await _openDialog(
      tester,
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
    );

    _expectFits(tester, _shortDesktop);
    expect(
      _contains(_dialogRect(tester), tester.getRect(find.text('25,000 sat'))),
      isTrue,
    );
  });

  testWidgets('fits a short desktop window without an amount', (tester) async {
    await _openDialog(tester);

    _expectFits(tester, _shortDesktop);
  });

  testWidgets('fits a phone with an amount', (tester) async {
    await _openDialog(
      tester,
      size: _phone,
      pixelRatio: 3,
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
    );

    _expectFits(tester, _phone);
  });

  testWidgets('a very short window scrolls rather than shrink the code', (
    tester,
  ) async {
    await _openDialog(
      tester,
      size: const Size(800, 300),
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
    );

    expect(tester.takeException(), isNull);
    final qr = tester.getRect(find.byType(PrettyQrView));
    expect(qr.width, 160);
    expect(_contains(_dialogRect(tester), qr), isTrue);
  });

  // Large text must not squeeze the code below a scannable size, and Done
  // must stay reachable: the dialog cannot be dismissed any other way.
  for (final textScale in [2.0, 3.0]) {
    testWidgets('keeps the code scannable and Done reachable at '
        '${textScale}x text', (tester) async {
      final closed = await _openDialog(
        tester,
        size: const Size(390, 410),
        pixelRatio: 3,
        textScale: textScale,
        amount: const RequestedAmount(123456789, AmountUnit.satoshi),
      );

      expect(tester.takeException(), isNull);
      expect(
        tester.getSize(find.byType(PrettyQrView)).width,
        greaterThanOrEqualTo(160),
      );
      await tester.ensureVisible(find.text('Done'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Done'));
      await tester.pumpAndSettle();
      expect(closed, [true]);
    });
  }

  testWidgets('a window narrower than the smallest code fits it to the width', (
    tester,
  ) async {
    final closed = await _openDialog(
      tester,
      size: const Size(220, 300),
      pixelRatio: 1,
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
    );

    expect(tester.takeException(), isNull);
    final dialog = _dialogRect(tester);
    final qr = tester.getRect(find.byType(PrettyQrView));
    expect(qr.width, moreOrLessEquals(qr.height));
    expect(qr.left, greaterThanOrEqualTo(dialog.left));
    expect(qr.right, lessThanOrEqualTo(dialog.right));
    await tester.ensureVisible(find.text('Done'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Done'));
    await tester.pumpAndSettle();
    expect(closed, [true]);
  });

  // A scanner needs all three finder patterns in one frame, so the code must
  // fit the visible height even below the usual minimum.
  testWidgets('a window shorter than the smallest code shows it whole', (
    tester,
  ) async {
    final closed = await _openDialog(
      tester,
      size: const Size(400, 200),
      pixelRatio: 1,
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
    );

    expect(tester.takeException(), isNull);
    final dialog = _dialogRect(tester);
    final qr = tester.getRect(find.byType(PrettyQrView));
    expect(qr.height, lessThanOrEqualTo(dialog.height - 2 * 16));
    expect(_contains(dialog, qr), isTrue, reason: '$qr in $dialog');
    await tester.ensureVisible(find.text('Done'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Done'));
    await tester.pumpAndSettle();
    expect(closed, [true]);
  });

  testWidgets('shows the amount in sat as it was typed', (tester) async {
    await _openDialog(
      tester,
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
    );

    expect(find.text('25,000 sat'), findsOneWidget);
  });

  testWidgets('shows the amount in BTC as it was typed', (tester) async {
    await _openDialog(
      tester,
      amount: const RequestedAmount(25000, AmountUnit.bitcoin),
    );

    expect(find.text('0.00025 ₿'), findsOneWidget);
  });

  // The amount is what the payer is asked for, not the wallet's balance, and
  // the code carries it in the clear anyway.
  testWidgets('shows the amount even when Hide balance is on', (tester) async {
    await _openDialog(
      tester,
      amount: const RequestedAmount(25000, AmountUnit.satoshi),
      hideBalance: true,
    );

    expect(find.text('25,000 sat'), findsOneWidget);
  });

  // Without a quiet zone the finder patterns touch the edge; without a
  // background the dialog's tinted surface shows through.
  testWidgets('the code sits on a white quiet zone', (tester) async {
    await _openDialog(tester);
    final boundary = tester.renderObject<RenderRepaintBoundary>(
      find
          .ancestor(
            of: find.byType(PrettyQrView),
            matching: find.byType(RepaintBoundary),
          )
          .first,
    );

    final pixels = await tester.runAsync(() async {
      final image = await boundary.toImage();
      final bytes = await image.toByteData();
      return (image.width, bytes!);
    });

    final (side, bytes) = pixels!;
    // 2% in from an edge and 10% along it, beside a finder pattern: white in
    // a four-module quiet zone, the finder's black outer ring without one.
    final edge = (side * 0.02).round();
    final along = (side * 0.10).round();
    for (final (x, y) in [
      (edge, along),
      (along, edge),
      (side - 1 - edge, along),
      (edge, side - 1 - along),
    ]) {
      expect(
        bytes.getUint32((y * side + x) * 4),
        0xFFFFFFFF,
        reason: 'pixel ($x, $y)',
      );
    }
  });

  testWidgets('Done closes the dialog as done', (tester) async {
    final results = await _openDialog(tester);

    await tester.tap(find.text('Done'));
    await tester.pumpAndSettle();

    expect(results, [true]);
  });
}
