import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';

/// Stands in for the Rust send form, applying its rules for recipient 0: a
/// submit sets the address and replaces the amount with the request's, or
/// with none, which also ends Send Max.
class FakeSendForm implements BuildTxState {
  Address? address;
  AmountType? amountType;

  bool get isSendMaxOn => amountType == const AmountType.sendMax();
  int? get sats => switch (amountType) {
    AmountType_Value(:final field0) => field0,
    _ => null,
  };

  @override
  void setRecipientWithUri({required int recipient, required String uri}) {
    final parsed = BitcoinNetwork.bitcoin.validateDestinationAddress(uri: uri);
    address = parsed.address;
    amountType = parsed.amount == null
        ? null
        : AmountType.value(parsed.amount!);
  }

  @override
  Recipient? recipient({required int recipient}) =>
      Recipient.raw(address: address, amount: amountType);

  @override
  bool isSendMax({required int recipient}) => isSendMaxOn;

  @override
  void setSendMax({required int recipient}) =>
      amountType = const AmountType.sendMax();

  @override
  void setAmount({required int recipient, required int amount}) =>
      amountType = AmountType.value(amount);

  @override
  void clearAmount({required int recipient}) => amountType = null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}
