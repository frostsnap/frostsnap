import 'package:frostsnap/wallet_send_controllers.dart';

/// The amount a submitted recipient carries.
enum SubmittedAmount {
  /// A plain address, or a request without an amount.
  none,

  /// A request with an amount, and the very request that last filled the field.
  sameRequest,

  /// A request with an amount that has not filled the field before.
  newRequest,
}

/// What a recipient submit does to the amount the user chose.
enum AmountOnSubmit {
  /// The request's amount fills the field; Send Max is off.
  takeRequest,

  /// Send Max stays on, and the field's hidden fallback is not reported.
  keepSendMax,

  /// No amount: the field is emptied and Send Max is off.
  clear,

  /// The field keeps its amount, which is reported again.
  keepField,
}

/// Decides what happens to the amount when a recipient is submitted.
///
/// A submit keeps the user's amount choice unless it brings a new amount.
/// Send Max is a choice for one recipient, so it does not carry over to a
/// different one, and an amount that came from a previous request leaves with
/// that request.
AmountOnSubmit amountOnSubmit({
  required SubmittedAmount submitted,
  required bool wasSendMax,
  required bool isSameAddress,
  required bool isFromRequest,
}) {
  if (submitted == SubmittedAmount.newRequest) {
    return AmountOnSubmit.takeRequest;
  }
  if (wasSendMax) {
    return isSameAddress ? AmountOnSubmit.keepSendMax : AmountOnSubmit.clear;
  }
  if (submitted == SubmittedAmount.none && isFromRequest) {
    return AmountOnSubmit.clear;
  }
  return AmountOnSubmit.keepField;
}

/// Submits the recipient field to the send form (recipient 0) and brings the
/// amount in line with [amountOnSubmit].
///
/// Returns false, changing nothing, when the recipient is invalid; the field
/// then shows why.
bool submitRecipient(
  AddressInputController recipient,
  AmountInputController amount,
) {
  final form = recipient.state;
  final wasSendMax = form.isSendMax(recipient: 0);
  final previousAddress = form.recipient(recipient: 0)?.address?.toString();
  if (!recipient.submit(0)) return false;

  final submitted = form.recipient(recipient: 0);
  final request = recipient.controller.text;
  final requestAmount = submitted?.amount?.value();
  final effect = amountOnSubmit(
    submitted: switch (requestAmount) {
      null => SubmittedAmount.none,
      _ when amount.isSameRequest(request) => SubmittedAmount.sameRequest,
      _ => SubmittedAmount.newRequest,
    },
    wasSendMax: wasSendMax,
    isSameAddress: previousAddress == submitted?.address?.toString(),
    isFromRequest: amount.isFromRequest,
  );
  switch (effect) {
    case AmountOnSubmit.takeRequest:
      amount.fillFromRequest(request, requestAmount!);
    case AmountOnSubmit.keepSendMax:
      form.setSendMax(recipient: 0);
    case AmountOnSubmit.clear:
      amount.clear();
    case AmountOnSubmit.keepField:
      amount.reportAmount();
  }
  // A submit without a request amount ends that request: pasting it again
  // later is a new request, whatever happened to the amount in between.
  if (requestAmount == null) amount.forgetRequest();
  return true;
}
