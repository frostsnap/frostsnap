import 'package:flutter/foundation.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';

/// Stands in for the Rust send form, applying its rules for recipient 0: a
/// submit sets the address and replaces the amount with the request's, or
/// with none, which also ends Send Max. Like the Rust form, it tells its
/// listeners only when something actually changed.
class FakeSendForm with ChangeNotifier implements BuildTxState {
  /// The dust limit of the P2TR addresses the tests use.
  static const minNonDust = 330;

  Address? address;
  AmountType? amountType;

  /// The wallet's coins, each net of the fee to spend it. A transaction of at
  /// most `maxInputs` inputs spends the largest of them, as the Rust form's
  /// capped coin selection does.
  List<int> coins = [1000000];

  /// What a transaction of at most [maxInputs] inputs can pay recipient 0, or
  /// the whole balance with no cap.
  int spendable({int? maxInputs}) {
    final largest = [...coins]..sort((a, b) => b.compareTo(a));
    return largest
        .take(maxInputs ?? largest.length)
        .fold(0, (sum, coin) => sum + coin);
  }

  bool get isSendMaxOn => amountType == const AmountType.sendMax();
  int? get sats => switch (amountType) {
    AmountType_Value(:final field0) => field0,
    _ => null,
  };

  void _set(Address? newAddress, AmountType? newAmount) {
    final changed =
        newAddress?.toString() != address?.toString() ||
        newAmount != amountType;
    address = newAddress;
    amountType = newAmount;
    if (changed) notifyListeners();
  }

  @override
  void setRecipientWithUri({required int recipient, required String uri}) {
    final parsed = BitcoinNetwork.bitcoin.validateDestinationAddress(uri: uri);
    final sats = parsed.amount;
    _set(parsed.address, sats == null ? null : AmountType.value(sats));
  }

  @override
  Recipient? recipient({required int recipient}) =>
      Recipient.raw(address: address, amount: amountType);

  @override
  bool isSendMax({required int recipient}) => isSendMaxOn;

  @override
  void setSendMax({required int recipient}) =>
      _set(address, const AmountType.sendMax());

  @override
  bool toggleSendMax({required int recipient, int? fallbackAmount}) {
    final wasSendMax = isSendMaxOn;
    _set(
      address,
      wasSendMax
          ? (fallbackAmount == null ? null : AmountType.value(fallbackAmount))
          : const AmountType.sendMax(),
    );
    return wasSendMax;
  }

  @override
  void setAmount({required int recipient, required int amount}) =>
      _set(address, AmountType.value(amount));

  @override
  void clearAmount({required int recipient}) => _set(address, null);

  @override
  int? availableAmount({required int recipient, required int maxInputs}) =>
      spendable(maxInputs: maxInputs);

  @override
  int? availableAmountIgnoringNonces({required int recipient}) => spendable();

  /// As `BuildTxState::amount`: the amount to send, or why there is none. An
  /// amount is measured against what [maxInputs] inputs can spend.
  @override
  int amount({required int recipient, required int maxInputs}) {
    final available = spendable(maxInputs: maxInputs);
    if (available == 0 && spendable() == 0) {
      throw const AmountError.noAmountAvailable();
    }
    final target = switch (amountType) {
      null => throw const AmountError.unspecifiedAmount(),
      AmountType_SendMax() => available,
      AmountType_Value(:final field0) => field0,
    };
    if (target > available) {
      throw AmountError.targetExceedsAvailable(
        target: target,
        available: available,
      );
    }
    if (address == null) throw const AmountError.unspecifiedAddress();
    if (target < minNonDust) {
      throw const AmountError.amountBelowDust(minNonDust: minNonDust);
    }
    return target;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}
