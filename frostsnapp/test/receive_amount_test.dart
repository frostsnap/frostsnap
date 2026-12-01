import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/rust_lib.dart';

/// BIP86's first receive address, a P2TR output.
const _addressText =
    'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr';

Address _address() =>
    Address.fromString(s: _addressText, network: BitcoinNetwork.bitcoin)!;

/// Pumps the control and returns every value it reports, in order.
Future<List<int?>> _pumpControl(WidgetTester tester) async {
  final reported = <int?>[];
  await tester.pumpWidget(
    MaterialApp(
      home: Scaffold(
        body: ReceiveAmountControl(minNonDust: 330, onChanged: reported.add),
      ),
    ),
  );
  return reported;
}

Future<void> _addAmount(WidgetTester tester, String text) async {
  await tester.tap(find.text('Add amount'));
  await tester.pump();
  await tester.enterText(find.byType(TextField), text);
  await tester.pump();
}

String _fieldText(WidgetTester tester) =>
    tester.widget<TextField>(find.byType(TextField)).controller!.text;

void main() {
  setUpAll(() async {
    GoogleFonts.config.allowRuntimeFetching = false;
    await initRustLibForTests();
  });

  group('share helpers', () {
    test('copy text is the bare address without an amount', () {
      expect(receiveCopyText(_address(), null), _addressText);
    });

    test('copy text is a BIP21 URI with an amount', () {
      expect(
        receiveCopyText(_address(), 25000),
        'bitcoin:$_addressText?amount=0.00025',
      );
    });

    test('QR data carries the amount only when set', () {
      expect(receiveQrData(_address(), null), 'bitcoin:$_addressText');
      expect(
        receiveQrData(_address(), 25000),
        'bitcoin:$_addressText?amount=0.00025',
      );
    });
  });

  group('ReceiveAmountControl', () {
    testWidgets('starts collapsed', (tester) async {
      await _pumpControl(tester);

      expect(find.text('Add amount'), findsOneWidget);
      expect(find.byType(TextField), findsNothing);
    });

    testWidgets('entering an amount reports it', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '25000');

      expect(reported.last, 25000);
    });

    testWidgets('below dust reports null and explains', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '100');

      expect(reported.last, isNull);
      expect(find.text('Minimum amount is 330 sat'), findsOneWidget);
    });

    testWidgets('raising the amount above dust clears the error', (
      tester,
    ) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '100');

      await tester.enterText(find.byType(TextField), '1000');
      await tester.pump();

      expect(reported.last, 1000);
      expect(find.textContaining('Minimum amount'), findsNothing);
    });

    testWidgets('zero means no amount', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '0');

      expect(reported.last, isNull);
      expect(find.textContaining('Minimum amount'), findsNothing);
    });

    // A parse error leaves the last good amount in the controller; the request
    // must not keep carrying it while the field says it is wrong.
    testWidgets('an unparsable amount reports null', (tester) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '25000');

      await tester.enterText(find.byType(TextField), '99999999999999999999');
      await tester.pump();

      expect(reported.last, isNull);
      expect(find.text('Amount is too large.'), findsOneWidget);
    });

    testWidgets('removing the amount collapses and reports null', (
      tester,
    ) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '25000');

      await tester.tap(find.byTooltip('Remove amount'));
      await tester.pump();

      expect(find.byType(TextField), findsNothing);
      expect(reported.last, isNull);
    });

    testWidgets('switching units keeps the amount', (tester) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '25000');

      await tester.tap(find.text('sat'));
      await tester.pump();

      expect(reported.last, 25000);
      expect(_fieldText(tester), '0.00025');
    });
  });
}
