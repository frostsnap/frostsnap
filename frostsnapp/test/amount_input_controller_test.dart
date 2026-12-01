import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/wallet_send_controllers.dart';

import 'support/rust_lib.dart';

void main() {
  setUpAll(initRustLibForTests);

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

    // A parse error keeps the last good amount; it must not be reported as
    // what the user asked for.
    test('reports nothing while the field shows an error', () {
      c.textEditingController.text = '5000';
      c.nextUnit();
      c.textEditingController.text = '0.000200001';
      calls.clear();

      c.reportAmount();

      expect(c.error, isNotNull);
      expect(calls, isEmpty);
    });
  });
}
