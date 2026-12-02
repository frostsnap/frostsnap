import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/desktop/app_intents.dart';
import 'package:frostsnap/src/rust/api.dart';

/// What the desktop layout shows of the selected wallet.
enum WalletView {
  transactions('Transactions', ShowTransactionsIntent()),
  coins('Coins', ShowCoinsIntent()),
  addresses('Addresses', ShowAddressesIntent());

  final String label;

  /// The command that shows this view, and so its key.
  final Intent intent;

  const WalletView(this.label, this.intent);
}

/// Which view each wallet is on, so switching wallets and back returns to
/// where the user was.
class WalletViews extends ChangeNotifier {
  final _views = <KeyId, WalletView>{};

  WalletView of(KeyId wallet) => _views[wallet] ?? WalletView.transactions;

  void show(KeyId wallet, WalletView view) {
    if (of(wallet) == view) return;
    _views[wallet] = view;
    notifyListeners();
  }
}

/// Picks the wallet view, each labelled with its key.
class WalletViewStrip extends StatelessWidget {
  final WalletView view;
  final ValueChanged<WalletView> onChanged;

  const WalletViewStrip({
    super.key,
    required this.view,
    required this.onChanged,
  });

  @override
  Widget build(BuildContext context) {
    final platform = defaultTargetPlatform;
    return SegmentedButton<WalletView>(
      showSelectedIcon: false,
      style: const ButtonStyle(visualDensity: VisualDensity.compact),
      segments: [
        for (final option in WalletView.values)
          ButtonSegment(
            value: option,
            // The key rides in the tooltip, so the labels stay short.
            tooltip: switch (shortcutFor(option.intent, platform)) {
              final key? => shortcutLabel(key, platform),
              null => null,
            },
            label: Text(option.label),
          ),
      ],
      selected: {view},
      onSelectionChanged: (selection) => onChanged(selection.single),
    );
  }
}
