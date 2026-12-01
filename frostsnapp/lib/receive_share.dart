import 'dart:async';

import 'package:flutter/material.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/theme.dart';

/// The Share card's body: the address, an optional amount to request, and
/// Copy / QR Code. It owns the request, so the request outlives a switch of
/// address and ends with the sheet.
class ReceiveShareBody extends StatefulWidget {
  final Address address;

  /// The smallest amount an output to [address] can carry.
  final int minNonDust;

  /// False for change addresses, which are never handed out with a request.
  final bool allowAmount;

  /// Copies [text], the bare address or a BIP21 request.
  final Future<void> Function(String text) onCopy;

  /// Shows [data] as a QR code, with the amount it requests.
  final void Function(String data, RequestedAmount? amount) onShowQr;

  const ReceiveShareBody({
    super.key,
    required this.address,
    required this.minNonDust,
    required this.allowAmount,
    required this.onCopy,
    required this.onShowQr,
  });

  @override
  State<ReceiveShareBody> createState() => _ReceiveShareBodyState();
}

class _ReceiveShareBodyState extends State<ReceiveShareBody> {
  AmountRequest _request = const NoAmount();
  bool _justCopied = false;
  Timer? _copyRevertTimer;

  @override
  void dispose() {
    _copyRevertTimer?.cancel();
    super.dispose();
  }

  /// The amount to put in the request, or null for the bare address.
  int? get _sats => switch (_request) {
    RequestedAmount(:final sats) => sats,
    _ => null,
  };

  // While the field shows an error, sharing anything would hand the payer a
  // request the user did not mean; they fix the amount or remove it.
  bool get _canShare => _request is! InvalidAmount;

  Future<void> _copy() async {
    // Outlasts the page's pause before Verify plus the cross-fade, so the
    // label does not flip mid-transition.
    const copyRevert = Duration(milliseconds: 800);
    setState(() => _justCopied = true);
    _copyRevertTimer?.cancel();
    _copyRevertTimer = Timer(copyRevert, () {
      if (mounted) setState(() => _justCopied = false);
    });
    await widget.onCopy(receiveCopyText(widget.address, _sats));
  }

  void _showQr() {
    final request = _request;
    widget.onShowQr(
      receiveQrData(widget.address, _sats),
      request is RequestedAmount ? request : null,
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Padding(
          padding: const EdgeInsets.fromLTRB(16, 20, 16, 20),
          child: Text(
            spacedHex(widget.address.toString()),
            style: theme.textTheme.labelLarge?.copyWith(
              fontFamily: monospaceTextStyle.fontFamily,
              color: theme.colorScheme.onSurfaceVariant,
            ),
            textAlign: TextAlign.start,
          ),
        ),
        if (widget.allowAmount)
          Padding(
            padding: const EdgeInsets.symmetric(horizontal: 20),
            child: ReceiveAmountControl(
              minNonDust: widget.minNonDust,
              onChanged: (request) => setState(() => _request = request),
            ),
          ),
        Padding(
          padding: const EdgeInsets.symmetric(vertical: 12, horizontal: 20),
          child: Row(
            spacing: 12,
            children: [
              Expanded(
                child: FilledButton.tonalIcon(
                  onPressed: _canShare ? _copy : null,
                  label: Text(switch ((_justCopied, _request)) {
                    (true, _) => 'Copied',
                    (_, RequestedAmount()) => 'Copy request',
                    _ => 'Copy',
                  }),
                  icon: Icon(
                    _justCopied ? Icons.check_rounded : Icons.copy_rounded,
                    color: _justCopied ? theme.colorScheme.primary : null,
                  ),
                ),
              ),
              Expanded(
                child: FilledButton.tonalIcon(
                  onPressed: _canShare ? _showQr : null,
                  label: const Text('QR Code'),
                  icon: const Icon(Icons.qr_code_2_rounded),
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }
}
