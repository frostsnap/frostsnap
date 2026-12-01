import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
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
}
