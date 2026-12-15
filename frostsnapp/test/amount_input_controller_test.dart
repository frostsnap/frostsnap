import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/rust_lib.dart';

void main() {
  setUpAll(() async {
    GoogleFonts.config.allowRuntimeFetching = false;
    await initRustLibForTests();
  });

  late List<int?> calls;
  late AmountInputController c;

  setUp(() {
    calls = [];
    c = AmountInputController(onAmountChanged: calls.add);
  });

  tearDown(() => c.dispose());

  test('typing sats reports the amount', () {
    c.textEditingController.text = '25000';

    expect(calls.last, 25000);
  });

  test('clearing the text reports null', () {
    c.textEditingController.text = '25000';
    c.textEditingController.text = '';

    expect(calls.last, isNull);
  });

  test('setting amount fills the field in the current unit', () {
    c.amount = 10000;

    expect(c.textEditingController.text, '10000');
    expect(calls.last, 10000);

    c.nextUnit();

    expect(c.textEditingController.text, '0.0001');
    expect(c.amount, 10000);
    expect(calls.last, 10000);
  });

  // Focusing the field moves the selection, which notifies the same listener
  // as an edit; that must not read as "the amount was cleared".
  test('a selection-only change keeps the amount', () {
    c.amount = 10000;
    calls.clear();

    c.textEditingController.selection = TextSelection.collapsed(offset: 0);

    expect(calls, isNot(contains(null)));
    expect(calls.last, 10000);
  });

  group('BIP21 requests', () {
    const requestA = 'bitcoin:a?amount=0.0001';
    const requestB = 'bitcoin:b?amount=0.0002';

    test('a request amount fills the field', () {
      c.fillFromRequest(requestA, 10000);

      expect(c.textEditingController.text, '10000');
      expect(calls.last, 10000);
      expect(c.isFromRequest, isTrue);
    });

    test('a request amount shows in BTC when the unit is BTC', () {
      c.nextUnit();

      c.fillFromRequest(requestA, 10000);

      expect(c.textEditingController.text, '0.0001');
    });

    test('switching units keeps the amount the request\'s', () {
      c.fillFromRequest(requestA, 10000);

      c.nextUnit();

      expect(c.isFromRequest, isTrue);
    });

    test('editing the field makes the amount the user\'s', () {
      c.fillFromRequest(requestA, 10000);

      c.textEditingController.text = '5000';

      expect(c.isFromRequest, isFalse);
    });

    test('moving the cursor is not an edit', () {
      c.fillFromRequest(requestA, 10000);

      c.textEditingController.selection = TextSelection.collapsed(offset: 0);

      expect(c.isFromRequest, isTrue);
    });

    test('the request that filled the field is remembered', () {
      c.fillFromRequest(requestA, 10000);

      expect(c.isSameRequest(requestA), isTrue);
      expect(c.isSameRequest(requestB), isFalse);
    });

    test('clearing empties the field and forgets the request', () {
      c.fillFromRequest(requestA, 10000);

      c.clear();

      expect(c.textEditingController.text, '');
      expect(calls.last, isNull);
      expect(c.isFromRequest, isFalse);
      expect(c.isSameRequest(requestA), isFalse);
    });

    // The text listener only fires on a change, so these must not rely on it.
    test('clearing an empty field still reports no amount', () {
      c.clear();

      expect(calls, [null]);
    });

    test('filling in the amount already shown still reports it', () {
      c.amount = 10000;
      calls.clear();

      c.fillFromRequest(requestA, 10000);

      expect(calls, isNotEmpty);
      expect(calls.last, 10000);
    });

    test('a payment request round-trips into the field', () {
      final address = Address.fromString(
        s: 'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr',
        network: BitcoinNetwork.bitcoin,
      )!;
      final request = address.bip21Uri(amount: 10000);
      final recipient = BitcoinNetwork.bitcoin.validateDestinationAddress(
        uri: request,
      );

      c.fillFromRequest(request, recipient.amount!);

      expect(c.textEditingController.text, '10000');
    });
  });

  group('reportAmount', () {
    test('reports the amount the field shows', () {
      c.textEditingController.text = '5000';
      calls.clear();

      c.reportAmount();

      expect(calls, [5000]);
    });

    test('reports no amount for an empty field', () {
      c.reportAmount();

      expect(calls, [null]);
    });

    // A parse error keeps the last good amount, which must not be reported
    // as what the user asked for. The owner hears "no amount" instead.
    test('reports no amount while the field shows an error', () {
      c.textEditingController.text = '5000';
      c.nextUnit();
      c.textEditingController.text = '0.000200001';
      calls.clear();

      c.reportAmount();

      expect(c.error, isNotNull);
      expect(calls, [null]);
    });
  });

  group('AmountInput', () {
    late List<String> submitted;

    Future<void> pumpInput(WidgetTester tester) async {
      submitted = [];
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: AmountInput(model: c, onSubmitted: submitted.add),
          ),
        ),
      );
    }

    // After a parse error the field keeps the last good amount, so the form
    // still holds an amount the field no longer shows.
    testWidgets('submitting while the field shows an error does nothing', (
      tester,
    ) async {
      await pumpInput(tester);
      await tester.enterText(find.byType(TextField), '10000');
      c.nextUnit();
      await tester.enterText(find.byType(TextField), '0.000200001');
      await tester.pump();

      await tester.testTextInput.receiveAction(TextInputAction.done);

      expect(find.text('Too many decimal places.'), findsOneWidget);
      expect(submitted, isEmpty);
    });

    testWidgets('submitting a valid amount goes ahead', (tester) async {
      await pumpInput(tester);
      await tester.enterText(find.byType(TextField), '25000');

      await tester.testTextInput.receiveAction(TextInputAction.done);

      expect(submitted, ['25000']);
    });
  });

  group('canConfirmAmount', () {
    for (final (name, formAmount, isSendMax, fieldError, want) in [
      ('no amount in the form', null, false, null, false),
      ('a valid amount', 10000, false, null, true),
      (
        'the field shows an error',
        10000,
        false,
        'Too many decimal places.',
        false,
      ),
      (
        'Send Max hides the field',
        10000,
        true,
        'Too many decimal places.',
        true,
      ),
    ]) {
      test(name, () {
        expect(
          canConfirmAmount(
            formAmount: formAmount,
            isSendMax: isSendMax,
            fieldError: fieldError,
          ),
          want,
        );
      });
    }
  });

  // The field keeps the last good amount through a parse error, but the
  // owner must not: its form would hold an amount the field no longer shows.
  group('a parse error', () {
    setUp(() {
      c.amount = 10000;
      c.nextUnit();
      c.textEditingController.text = '0.000100001';
    });

    test('reports no amount', () {
      expect(c.error, isNotNull);
      expect(calls.last, isNull);
    });

    // Here the text in the new unit is exactly what was typed, so setting it
    // changes nothing the text listener would see.
    test('a unit switch that shows the kept amount reports it', () {
      c.nextUnit();
      c.textEditingController.text = '25000';
      c.textEditingController.text = '0.00025';
      expect(c.error, isNotNull);

      c.nextUnit();

      expect(c.textEditingController.text, '0.00025');
      expect(c.error, isNull);
      expect(calls.last, 25000);
    });

    test('still reports no amount after a cursor move', () {
      calls.clear();

      c.textEditingController.selection = TextSelection.collapsed(offset: 0);

      expect(calls, isNotEmpty);
      expect(calls, everyElement(isNull));
    });
  });
}
