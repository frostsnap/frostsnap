import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/wallet_send_controllers.dart';

import 'support/rust_lib.dart';

class FakeBuildTxState implements BuildTxState {
  final Map<String, int?> uriAmounts;
  AmountType? recipientAmount;
  var uriApplies = 0;

  FakeBuildTxState([this.uriAmounts = const {}]);

  @override
  int? setRecipientWithUri({required int recipient, required String uri}) {
    if (!uriAmounts.containsKey(uri)) throw 'Invalid address';
    uriApplies++;
    return uriAmounts[uri];
  }

  @override
  void setAmount({required int recipient, required int amount}) =>
      recipientAmount = AmountType.value(amount);

  @override
  void clearAmount({required int recipient}) => recipientAmount = null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

const uriA = 'bitcoin:addrA?amount=0.0001';
const uriB = 'bitcoin:addrB?amount=0.0002';

RecipientSubmit submit(AddressInputController address, String text) {
  address.controller.text = text;
  return address.submit(0);
}

Matcher appliedWith(int? uriAmount) =>
    isA<RecipientApplied>().having((r) => r.uriAmount, 'uriAmount', uriAmount);

void main() {
  setUpAll(initRustLibForTests);

  test("submit hands back each applied recipient's URI amount", () {
    final address = AddressInputController(
      FakeBuildTxState({uriA: 10000, uriB: 20000, 'addrC': null}),
    );

    expect(submit(address, uriA), appliedWith(10000));
    expect(submit(address, uriB), appliedWith(20000));
    expect(submit(address, 'addrC'), appliedWith(null));
  });

  test('re-submitting the applied recipient does not apply it again', () {
    final state = FakeBuildTxState({uriA: 10000});
    final address = AddressInputController(state);
    submit(address, uriA);

    expect(submit(address, uriA), isA<RecipientUnchanged>());
    expect(state.uriApplies, 1);
  });

  test('an invalid recipient is retried, not skipped as unchanged', () {
    final address = AddressInputController(FakeBuildTxState());

    expect(submit(address, 'nonsense'), isA<RecipientInvalid>());
    expect(submit(address, 'nonsense'), isA<RecipientInvalid>());
  });

  test(
    'setting the amount replaces Send Max, even matching the hidden text',
    () {
      final state = FakeBuildTxState();
      final amount = AmountInputController(state: state);
      amount.amount = 10000;
      state.recipientAmount = AmountType.sendMax();

      amount.amount = 10000;

      expect(amount.textEditingController.text, '10000');
      expect(state.recipientAmount, AmountType.value(10000));
    },
  );

  // The field keeps its last valid amount behind unparseable text, so setting that same amount
  // must still replace the text.
  test(
    'setting the amount replaces unparseable text holding the same value',
    () {
      final state = FakeBuildTxState();
      final amount = AmountInputController(state: state);
      amount.amount = 10000;
      amount.nextUnit();
      amount.textEditingController.text = '0.000100001';
      expect(amount.error, isNotNull);

      amount.amount = 10000;

      expect(amount.textEditingController.text, '0.0001');
      expect(amount.error, isNull);
      expect(state.recipientAmount, AmountType.value(10000));
    },
  );
}
