import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:frostsnap/wallet_send_recipient.dart';

import 'support/fake_send_form.dart';
import 'support/rust_lib.dart';

const _addressA =
    'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr';
const _addressB =
    'bc1pp7w6kxnj7lzgm29pmuhezwl0vjdlcrthqukll5gn9xuqfq5n673smy4m63';
const _requestA = 'bitcoin:$_addressA?amount=0.0001';
const _otherRequestA = 'bitcoin:$_addressA?amount=0.0002';

void main() {
  setUpAll(initRustLibForTests);

  group('amountOnSubmit', () {
    for (final (name, submitted, wasSendMax, isSameAddress, isFromRequest, want)
        in [
          (
            'a new request amount wins, even over Send Max',
            SubmittedAmount.newRequest,
            true,
            true,
            false,
            AmountOnSubmit.takeRequest,
          ),
          (
            'the same request again keeps the user\'s edit',
            SubmittedAmount.sameRequest,
            false,
            true,
            false,
            AmountOnSubmit.keepField,
          ),
          (
            'the same request again keeps Send Max',
            SubmittedAmount.sameRequest,
            true,
            true,
            false,
            AmountOnSubmit.keepSendMax,
          ),
          (
            'the same plain address keeps Send Max',
            SubmittedAmount.none,
            true,
            true,
            false,
            AmountOnSubmit.keepSendMax,
          ),
          (
            'a different plain address does not inherit Send Max',
            SubmittedAmount.none,
            true,
            false,
            false,
            AmountOnSubmit.clear,
          ),
          (
            'a plain address drops an amount a request filled',
            SubmittedAmount.none,
            false,
            false,
            true,
            AmountOnSubmit.clear,
          ),
          (
            'a plain address keeps a typed amount',
            SubmittedAmount.none,
            false,
            false,
            false,
            AmountOnSubmit.keepField,
          ),
        ]) {
      test(name, () {
        expect(
          amountOnSubmit(
            submitted: submitted,
            wasSendMax: wasSendMax,
            isSameAddress: isSameAddress,
            isFromRequest: isFromRequest,
          ),
          want,
        );
      });
    }
  });

  group('submitRecipient', () {
    late FakeSendForm form;
    late AddressInputController recipient;
    late AmountInputController amount;
    late List<int?> reported;

    setUp(() {
      form = FakeSendForm();
      reported = [];
      recipient = AddressInputController(form);
      amount = AmountInputController(
        onAmountChanged: (sats) {
          reported.add(sats);
          sats == null
              ? form.clearAmount(recipient: 0)
              : form.setAmount(recipient: 0, amount: sats);
        },
      );
    });

    tearDown(() {
      amount.dispose();
      recipient.dispose();
    });

    bool submit(String text) {
      recipient.controller.text = text;
      return submitRecipient(recipient, amount);
    }

    test('a BIP21 amount reaches the field and the form', () {
      expect(submit(_requestA), isTrue);

      expect(amount.textEditingController.text, '10000');
      expect(reported.last, 10000);
      expect(form.sats, 10000);
    });

    test('a rejected recipient leaves the amount alone', () {
      amount.textEditingController.text = '5000';
      reported.clear();

      expect(submit('not an address'), isFalse);

      expect(reported, isEmpty);
      expect(amount.textEditingController.text, '5000');
    });

    test('the same request again keeps an edited amount', () {
      submit(_requestA);
      amount.textEditingController.text = '5000';

      submit(_requestA);

      expect(amount.textEditingController.text, '5000');
      expect(reported.last, 5000);
      expect(form.sats, 5000);
    });

    test('a different request replaces an edited amount', () {
      submit(_requestA);
      amount.textEditingController.text = '5000';

      submit(_otherRequestA);

      expect(amount.textEditingController.text, '20000');
      expect(form.sats, 20000);
    });

    // A plain submit forgets the request, so pasting it again counts as new.
    test('a request pasted again after Send Max on its address wins', () {
      submit(_requestA);
      form.setSendMax(recipient: 0);
      submit(_addressA);

      submit(_requestA);

      expect(form.isSendMaxOn, isFalse);
      expect(form.sats, 10000);
      expect(amount.textEditingController.text, '10000');
    });

    test('a request pasted again after another recipient wins', () {
      submit(_requestA);
      amount.textEditingController.text = '5000';
      submit(_addressB);
      amount.textEditingController.text = '500000';

      submit(_requestA);

      expect(form.sats, 10000);
      expect(amount.textEditingController.text, '10000');
    });

    test('a request pasted again after Send Max elsewhere wins', () {
      submit(_requestA);
      amount.textEditingController.text = '5000';
      submit(_addressB);
      form.setSendMax(recipient: 0);

      submit(_requestA);

      expect(form.isSendMaxOn, isFalse);
      expect(form.sats, 10000);
      expect(amount.textEditingController.text, '10000');
    });

    test('a plain address keeps a typed amount', () {
      amount.textEditingController.text = '5000';

      submit(_addressB);

      expect(amount.textEditingController.text, '5000');
      expect(reported.last, 5000);
      expect(form.sats, 5000);
    });

    // Also the path where the fee dialog is cancelled after request A, which
    // leaves the user on the recipient step with A's amount in the field.
    test('a plain address after a request starts with no amount', () {
      submit('bitcoin:$_addressA?amount=0.0005');

      submit(_addressB);

      expect(amount.textEditingController.text, '');
      expect(form.amountType, isNull);
    });

    test('Send Max survives re-submitting the same address', () {
      submit(_addressA);
      amount.textEditingController.text = '5000';
      form.setSendMax(recipient: 0);
      reported.clear();

      submit(_addressA);

      expect(form.isSendMaxOn, isTrue);
      expect(reported, isNot(contains(5000)));
    });

    test('Send Max with an empty field survives re-submitting', () {
      submit(_addressA);
      form.setSendMax(recipient: 0);

      submit(_addressA);

      expect(form.isSendMaxOn, isTrue);
    });

    test('a request amount ends Send Max', () {
      submit(_addressA);
      form.setSendMax(recipient: 0);

      submit(_requestA);

      expect(form.sats, 10000);
      expect(amount.textEditingController.text, '10000');
    });

    test('Send Max does not carry over to a different address', () {
      submit(_addressA);
      amount.textEditingController.text = '5000';
      form.setSendMax(recipient: 0);

      submit(_addressB);

      expect(form.amountType, isNull);
      expect(amount.textEditingController.text, '');
    });

    test('a plain address does not report an amount shown as wrong', () {
      submit(_addressA);
      amount.textEditingController.text = '5000';
      amount.nextUnit();
      amount.textEditingController.text = '0.000200001';
      reported.clear();

      submit(_addressA);

      expect(reported, [null]);
      expect(form.amountType, isNull);
    });

    // The submit writes the request's amount into the form again, but the
    // field's error says the user no longer asks for it.
    test('the same request over a field error leaves no amount', () {
      submit(_requestA);
      amount.nextUnit();
      amount.textEditingController.text = '0.000200001';

      submit(_requestA);

      expect(amount.error, isNotNull);
      expect(form.amountType, isNull);
    });

    test('a field error after a re-submit keeps the amount step closed', () {
      submit(_addressA);
      amount.textEditingController.text = '5000';
      amount.nextUnit();
      amount.textEditingController.text = '0.000200001';

      submit(_addressA);

      expect(
        canConfirmAmount(
          formAmount: form.sats,
          isSendMax: form.isSendMaxOn,
          fieldError: amount.error,
        ),
        isFalse,
      );
    });
  });
}
