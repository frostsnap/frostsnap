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

/// An optional amount to request when sharing a receive address.
///
/// Collapsed to an "Add amount" button until asked for. Reports the amount in
/// satoshis while a payer could send it, and `null` otherwise (empty, zero,
/// unparsable or below the address's dust limit), so a request never carries
/// an amount the field shows as wrong.
class ReceiveAmountControl extends StatefulWidget {
  /// The smallest amount an output to the shared address can carry.
  final int minNonDust;
  final ValueChanged<int?> onChanged;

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
    // `error` covers the dust limit as well as parse errors.
    final isRequestable = sats != null && sats > 0 && _controller.error == null;
    widget.onChanged(isRequestable ? sats : null);
  }

  void _remove() {
    // Clearing the text reports null through the controller.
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
