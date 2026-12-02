import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

enum NonceLimitedAction { send, consolidate }

String _coins(int n) => n == 1 ? '1 coin' : '$n coins';

/// Why a manual choice of [chosen] coins can't be sent: it is spent whole, and the devices can
/// sign at most [maxInputs] coins in one transaction right now.
String tooManyCoinsChosen({required int chosen, required int maxInputs}) =>
    maxInputs == 0
    ? 'You chose ${_coins(chosen)}, and your devices can\'t sign any right now.'
    : 'You chose ${_coins(chosen)}, and your devices can sign '
          '${_coins(maxInputs)} at a time right now.';

/// Shown where nonces rather than coins bound a figure. Opens its explanation only when tapped,
/// so a limit nobody asked about never interrupts the flow.
class NonceLimitWarning extends StatelessWidget {
  final NonceLimitedAction action;
  final int maxInputs;
  final int spendable;
  final int? total;

  /// How many coins a manual choice names, or null when the wallet chooses.
  final int? chosenCoins;

  /// What frozen coins hold back from an automatic send, on the same terms as [total], which
  /// leaves them out. Null or zero when nothing is frozen.
  final int? frozen;

  /// [total] is null when there is no plan to measure it against, such as a consolidation that
  /// cannot be planned at a cap of 0.
  const NonceLimitWarning({
    super.key,
    required this.action,
    required this.maxInputs,
    required this.spendable,
    required this.total,
    this.chosenCoins,
    this.frozen,
  });

  Future<void> _explain(BuildContext context) {
    final keyId = WalletContext.of(context)!.keyId;
    return showDialog<void>(
      context: context,
      builder: (dialogContext) => BackdropFilter(
        filter: blurFilter,
        child: NonceLimitExplanation(
          action: action,
          maxInputs: maxInputs,
          spendable: spendable,
          total: total,
          chosenCoins: chosenCoins,
          frozen: frozen,
          hasPendingSessions: coord
              .activeSigningSessions(keyId: keyId)
              .isNotEmpty,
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
    icon: _warningIcon(context),
  );
}

/// Amber as the dark theme shows it, and a darker amber that reads on the
/// light theme's surfaces.
Widget _warningIcon(BuildContext context) => Icon(
  Icons.warning_amber_rounded,
  color: legibleAccent(Theme.of(context), cautionColor),
);

/// What [NonceLimitWarning] opens: why a figure is limited, and the figures it is limited from.
class NonceLimitExplanation extends StatelessWidget {
  final NonceLimitedAction action;
  final int maxInputs;
  final int spendable;
  final int? total;
  final int? chosenCoins;
  final int? frozen;
  final bool hasPendingSessions;

  const NonceLimitExplanation({
    super.key,
    required this.action,
    required this.maxInputs,
    required this.spendable,
    required this.total,
    required this.chosenCoins,
    required this.hasPendingSessions,
    this.frozen,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    // A manual choice is spent whole, so its coins, not the wallet's, are what the limit is
    // measured against.
    final chosen = chosenCoins;
    final tooManyChosen = chosen != null && chosen > maxInputs && maxInputs > 0;
    // Frozen coins are never spent automatically, so the total leaves them out. When some are
    // frozen the total says so, and a line of its own shows what they hold.
    final frozen = chosen == null ? (this.frozen ?? 0) : 0;
    final (title, verbed, nowLabel, totalLabel) = switch (action) {
      NonceLimitedAction.send => (
        'Send amount limited',
        'spent',
        'Spendable now',
        chosen != null
            ? 'Chosen'
            : frozen > 0
            ? 'Not frozen'
            : 'Owned',
      ),
      NonceLimitedAction.consolidate => (
        'Consolidation limited',
        'merged',
        'Merging now',
        'Selected',
      ),
    };
    // At zero no threshold of distinct shares has nonces, which is not a rule about input counts;
    // devices sharing a share don't count twice, so "too few devices" can be false.
    final reason = maxInputs == 0
        ? 'Your devices can\'t reach the signing threshold with the nonces '
              'they have left, so nothing can be $verbed right now.'
        : tooManyChosen
        ? tooManyCoinsChosen(chosen: chosen, maxInputs: maxInputs)
        : 'Your chosen devices only allow signing ${_coins(maxInputs)} at a '
              'time right now.';
    // Consolidating can only raise the cap's reach when a round merges two or more coins; at a
    // cap of 1 it would spend one coin back to the wallet for a fee. A manual choice is fixed by
    // choosing fewer coins instead.
    final suggestConsolidating =
        action == NonceLimitedAction.send && maxInputs >= 2 && chosen == null;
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
        child: _warningIcon(context),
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
                if (frozen > 0)
                  amountRow(
                    'Frozen',
                    frozen,
                    theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
              ],
            ),
          ),
          if (tooManyChosen)
            Text(
              'Choose at most ${_coins(maxInputs)} to send.',
              textAlign: TextAlign.center,
              style: hintStyle,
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
