import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/rust_lib.dart';

/// BIP86's first receive address, a P2TR output.
const _addressText =
    'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr';

Address _address() =>
    Address.fromString(s: _addressText, network: BitcoinNetwork.bitcoin)!;

/// Pumps the control and returns every value it reports, in order.
Future<List<AmountRequest>> _pumpControl(WidgetTester tester) async {
  final reported = <AmountRequest>[];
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

      expect(reported.last, RequestedAmount(25000, AmountUnit.satoshi));
    });

    testWidgets('below dust is invalid and explains', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '100');

      expect(reported.last, isA<InvalidAmount>());
      expect(find.text('Minimum amount is 330 sat'), findsOneWidget);
    });

    testWidgets('the dust limit itself can be requested', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '330');

      expect(reported.last, RequestedAmount(330, AmountUnit.satoshi));
    });

    testWidgets('one sat below the dust limit is invalid', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '329');

      expect(reported.last, isA<InvalidAmount>());
    });

    testWidgets('raising the amount above dust clears the error', (
      tester,
    ) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '100');

      await tester.enterText(find.byType(TextField), '1000');
      await tester.pump();

      expect(reported.last, RequestedAmount(1000, AmountUnit.satoshi));
      expect(find.textContaining('Minimum amount'), findsNothing);
    });

    testWidgets('zero means no amount', (tester) async {
      final reported = await _pumpControl(tester);

      await _addAmount(tester, '0');

      expect(reported.last, isA<NoAmount>());
      expect(find.textContaining('Minimum amount'), findsNothing);
    });

    // A parse error leaves the last good amount in the controller; the request
    // must not keep carrying it while the field says it is wrong.
    testWidgets('an unparsable amount is invalid', (tester) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '25000');

      await tester.enterText(find.byType(TextField), '99999999999999999999');
      await tester.pump();

      expect(reported.last, isA<InvalidAmount>());
      expect(find.text('Amount is too large.'), findsOneWidget);
    });

    testWidgets('removing the amount collapses and reports none', (
      tester,
    ) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '25000');

      await tester.tap(find.byTooltip('Remove amount'));
      await tester.pump();

      expect(find.byType(TextField), findsNothing);
      expect(reported.last, isA<NoAmount>());
    });

    testWidgets('switching units keeps the amount and reports the unit', (
      tester,
    ) async {
      final reported = await _pumpControl(tester);
      await _addAmount(tester, '25000');

      await tester.tap(find.text('sat'));
      await tester.pump();

      expect(reported.last, RequestedAmount(25000, AmountUnit.bitcoin));
      expect(_fieldText(tester), '0.00025');
    });
  });

  group('RequestedAmount.text', () {
    for (final (sats, unit, want) in [
      (25000, AmountUnit.satoshi, '25,000 sat'),
      (1234567, AmountUnit.satoshi, '1,234,567 sat'),
      (330, AmountUnit.satoshi, '330 sat'),
      (25000, AmountUnit.bitcoin, '0.00025 ₿'),
      (100000000, AmountUnit.bitcoin, '1 ₿'),
      (2100000000000000, AmountUnit.bitcoin, '21000000 ₿'),
    ]) {
      test('$sats sat in ${unit.name} reads "$want"', () {
        expect(RequestedAmount(sats, unit).text, want);
      });
    }
  });
}
