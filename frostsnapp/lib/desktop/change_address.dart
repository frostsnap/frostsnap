import 'package:flutter/material.dart';

/// Asks before a change address is copied, and says whether to go ahead.
/// The wallet sends the change from its own payments there, so a payment to
/// it from someone else would tie them to those payments.
Future<bool> confirmCopyChangeAddress(BuildContext context) async =>
    await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('Copy a change address?'),
        content: const Text(
          'The wallet sends the change from its own payments to this '
          'address. A payment to it from someone else would tie them to '
          'those payments. To be paid, use a receive address.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context, false),
            child: const Text('Cancel'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('Copy'),
          ),
        ],
      ),
    ) ??
    false;
