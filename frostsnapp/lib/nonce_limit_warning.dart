import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

enum NonceLimitedAction { send, consolidate }

/// Shown where nonces rather than coins bound a figure. Opens its explanation only when tapped,
/// so a limit nobody asked about never interrupts the flow.
class NonceLimitWarning extends StatelessWidget {
  final NonceLimitedAction action;
  final int maxInputs;
  final int spendable;
  final int? total;

  /// [total] is null when there is no plan to measure it against, such as a consolidation that
  /// cannot be planned at a cap of 0.
  const NonceLimitWarning({
    super.key,
    required this.action,
    required this.maxInputs,
    required this.spendable,
    required this.total,
  });

  Future<void> _explain(BuildContext context) {
    final keyId = WalletContext.of(context)!.keyId;
    return showDialog<void>(
      context: context,
      builder: (dialogContext) => BackdropFilter(
        filter: blurFilter,
        child: _NonceLimitExplanation(
          action: action,
          maxInputs: maxInputs,
          spendable: spendable,
          total: total,
          // A device tops up a full stream before it signs, so unfinished signing lowers the
          // cap only by holding every stream the devices have, which leaves them none.
          hasPendingSessions:
              maxInputs == 0 &&
              coord.activeSigningSessions(keyId: keyId).isNotEmpty,
        ),
      ),
    );
  }

  @override
  Widget build(BuildContext context) => IconButton.filledTonal(
    onPressed: () => _explain(context),
    tooltip: 'Why is this limited?',
    visualDensity: VisualDensity.compact,
    style: IconButton.styleFrom(
      backgroundColor: tintSurfaceContainer(context, tint: cautionColor),
    ),
    icon: _warningIcon,
  );
}

const _warningIcon = Icon(Icons.warning_amber_rounded, color: cautionColor);

class _NonceLimitExplanation extends StatelessWidget {
  final NonceLimitedAction action;
  final int maxInputs;
  final int spendable;
  final int? total;
  final bool hasPendingSessions;

  const _NonceLimitExplanation({
    required this.action,
    required this.maxInputs,
    required this.spendable,
    required this.total,
    required this.hasPendingSessions,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final (title, verbed, nowLabel, totalLabel) = switch (action) {
      NonceLimitedAction.send => (
        'Send amount limited',
        'spent',
        'Spendable now',
        'Owned',
      ),
      NonceLimitedAction.consolidate => (
        'Consolidation limited',
        'merged',
        'Merging now',
        'Selected',
      ),
    };
    final coins = maxInputs == 1 ? '1 coin' : '$maxInputs coins';
    // At zero no threshold of distinct shares has nonces, which is not a rule about input counts;
    // devices sharing a share don't count twice, so "too few devices" can be false.
    final reason = maxInputs == 0
        ? 'Your devices can\'t reach the signing threshold with the nonces '
              'they have left, so nothing can be $verbed right now.'
        : 'Your chosen devices only allow signing $coins at a time right now.';
    // Consolidating can only raise the cap's reach when a round merges two or more coins; at a
    // cap of 1 it would spend one coin back to the wallet for a fee.
    final suggestConsolidating =
        action == NonceLimitedAction.send && maxInputs >= 2;
    final hintStyle = theme.textTheme.bodyMedium?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );

    Widget amountRow(String label, int value, TextStyle? style) => Row(
      children: [
        Expanded(child: Text(label, style: style)),
        SatoshiText(value: value, style: style),
      ],
    );

    return AlertDialog(
      constraints: dialogConstraints,
      scrollable: true,
      icon: CircleAvatar(
        backgroundColor: tintSurfaceContainer(context, tint: cautionColor),
        child: _warningIcon,
      ),
      title: Text(title),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        spacing: 16,
        children: [
          Text(reason, textAlign: TextAlign.center),
          Container(
            padding: const EdgeInsets.all(16),
            decoration: BoxDecoration(
              color: theme.colorScheme.surfaceContainerHighest,
              borderRadius: BorderRadius.circular(16),
            ),
            child: Column(
              spacing: 8,
              children: [
                amountRow(nowLabel, spendable, theme.textTheme.titleMedium),
                if (total case final total?)
                  amountRow(
                    totalLabel,
                    total,
                    theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
              ],
            ),
          ),
          if (suggestConsolidating)
            Text(
              'Consolidating your coins, from the wallet\'s More menu, lets you '
              'send larger amounts.',
              textAlign: TextAlign.center,
              style: hintStyle,
            ),
          if (hasPendingSessions)
            Text(
              'Finishing or cancelling pending signing sessions frees up more.',
              textAlign: TextAlign.center,
              style: hintStyle,
            ),
        ],
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: Text('Close'),
        ),
      ],
    );
  }
}
