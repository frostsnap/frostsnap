import 'package:flutter/material.dart';
import 'package:frostsnap/src/rust/api/fee_bump.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_fee_bump.dart';

/// What a bump does, from its plan, or why it can't be planned at this feerate.
class FeeBumpSummary extends StatelessWidget {
  final FeeBump bump;
  final FeeBumpPlan? plan;
  final FeeBumpPlanError? error;
  final VoidCallback onRepick;

  const FeeBumpSummary({
    super.key,
    required this.bump,
    required this.plan,
    required this.error,
    required this.onRepick,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final plan = this.plan;
    final error = this.error;
    String rate(double feerate) => '${feerate.toStringAsFixed(1)} sat/vB';
    Widget row(String label, Widget value, {String? chip}) => ListTile(
      contentPadding: EdgeInsets.zero,
      onTap: onRepick,
      leading: Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4.0,
        children: [
          summaryRowLabel(context, label),
          if (chip != null) Flexible(child: summaryRowChip(context, chip)),
        ],
      ),
      title: value,
    );
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(
          bump.description,
          style: theme.textTheme.bodyMedium?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        if (plan != null) ...[
          row(
            'Fee now',
            SatoshiText(value: plan.previousFee()),
            chip: rate(plan.previousFeerate()),
          ),
          row(
            bump.feeLabel,
            SatoshiText(
              value: plan.fee(),
              style: TextStyle(color: theme.colorScheme.secondary),
            ),
            chip: rate(plan.feerate()),
          ),
          if (plan.addedInputCount() > 0)
            row(
              'Coins added',
              Text('${plan.addedInputCount()}', textAlign: TextAlign.end),
            ),
          row(
            bump.changeLabel,
            plan.changeValue() == null
                ? Text('None', textAlign: TextAlign.end)
                : SatoshiText(value: plan.changeValue()),
          ),
        ],
        if (error != null) ...[
          SizedBox(height: 16),
          Text(error.message, style: theme.textTheme.bodyMedium),
          SizedBox(height: 16),
        ],
        if (error == null || error.rateDependent)
          TextButton.icon(
            onPressed: onRepick,
            icon: Icon(Icons.speed_rounded),
            label: Text(
              error == null ? 'Change feerate' : 'Try a different feerate',
            ),
          ),
      ],
    );
  }
}
