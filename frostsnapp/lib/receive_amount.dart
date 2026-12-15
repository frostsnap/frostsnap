import 'package:flutter/material.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/wallet_send_controllers.dart';

/// What Copy puts on the clipboard: the bare address, since many services
/// expect exactly that, unless the receiver asked for an amount.
String receiveCopyText(Address address, int? amountSats) => amountSats == null
    ? address.toString()
    : receiveQrData(address, amountSats);

/// What the QR code encodes: always a BIP21 URI, carrying the requested amount
/// when there is one.
String receiveQrData(Address address, int? amountSats) =>
    address.bip21Uri(amount: amountSats);

/// What the receive amount field asks a payer for.
sealed class AmountRequest {
  const AmountRequest();
}

/// No amount (none entered, zero, or removed): share the bare address.
final class NoAmount extends AmountRequest {
  const NoAmount();
}

/// The field shows an error. Nothing may be shared until the user fixes the
/// amount or removes it, so the payer never gets less than the user meant.
final class InvalidAmount extends AmountRequest {
  const InvalidAmount();
}

/// An amount a payer can send, in the unit the receiver typed it in.
final class RequestedAmount extends AmountRequest {
  final int sats;
  final AmountUnit unit;

  const RequestedAmount(this.sats, this.unit);

  /// The amount as the receiver typed it: "25,000 sat" or "0.00025 ₿".
  String get text => switch (unit) {
    AmountUnit.satoshi => '${_groupThousands(sats)} sat',
    AmountUnit.bitcoin => '${_bitcoinDecimal(sats)} \u20BF',
  };

  @override
  bool operator ==(Object other) =>
      other is RequestedAmount && other.sats == sats && other.unit == unit;

  @override
  int get hashCode => Object.hash(sats, unit);

  @override
  String toString() => 'RequestedAmount($sats, ${unit.name})';
}

String _groupThousands(int n) =>
    n.toString().replaceAllMapped(RegExp(r'\B(?=(\d{3})+(?!\d))'), (_) => ',');

// Integer arithmetic, so no amount picks up float rounding.
String _bitcoinDecimal(int sats) {
  final whole = sats ~/ satoshisInOneBtc;
  final fraction = (sats % satoshisInOneBtc)
      .toString()
      .padLeft(8, '0')
      .replaceFirst(RegExp(r'0+$'), '');
  return fraction.isEmpty ? '$whole' : '$whole.$fraction';
}

/// An optional amount to request when sharing a receive address.
///
/// Collapsed to an "Add amount" button until asked for. Reports what the
/// field asks for after every change; an amount below the address's dust
/// limit or one that does not parse is an [InvalidAmount], shown in the field.
class ReceiveAmountControl extends StatefulWidget {
  /// The smallest amount an output to the shared address can carry.
  final int minNonDust;
  final ValueChanged<AmountRequest> onChanged;

  const ReceiveAmountControl({
    super.key,
    required this.minNonDust,
    required this.onChanged,
  });

  @override
  State<ReceiveAmountControl> createState() => _ReceiveAmountControlState();
}

class _ReceiveAmountControlState extends State<ReceiveAmountControl> {
  late final AmountInputController _controller;
  bool _expanded = false;

  @override
  void initState() {
    super.initState();
    _controller = AmountInputController(onAmountChanged: _onAmountChanged);
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  void _onAmountChanged(int? sats) {
    final isBelowDust = sats != null && sats > 0 && sats < widget.minNonDust;
    _controller.customError = isBelowDust
        ? 'Minimum amount is ${widget.minNonDust} sat'
        : null;
    // `error` covers the dust limit as well as parse errors, which report
    // no amount; it comes first so neither reads as "no amount".
    widget.onChanged(switch (sats) {
      _ when _controller.error != null => const InvalidAmount(),
      null || 0 => const NoAmount(),
      final sats => RequestedAmount(sats, _controller.unit),
    });
  }

  void _remove() {
    // Clearing the text reports NoAmount through the controller.
    _controller.textEditingController.clear();
    setState(() => _expanded = false);
  }

  @override
  Widget build(BuildContext context) {
    if (!_expanded) {
      return Align(
        alignment: AlignmentDirectional.centerStart,
        child: TextButton.icon(
          onPressed: () => setState(() => _expanded = true),
          icon: const Icon(Icons.add_rounded),
          label: const Text('Add amount'),
        ),
      );
    }
    return Row(
      spacing: 4,
      children: [
        Expanded(
          child: AmountInput(
            model: _controller,
            decoration: const InputDecoration(
              filled: true,
              labelText: 'Amount',
              errorMaxLines: 2,
            ),
          ),
        ),
        IconButton(
          onPressed: _remove,
          tooltip: 'Remove amount',
          icon: const Icon(Icons.close_rounded),
        ),
      ],
    );
  }
}
