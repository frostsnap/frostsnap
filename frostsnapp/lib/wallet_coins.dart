import 'dart:math';

import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

/// What the coin list and the send flow key a coin by. The bridge gives every decoded outpoint
/// its own identity, so two copies of the same coin are only equal by this.
String coinKey(Coin coin) => coin.outpoint.toString();

/// Enough of each end of an address to tell coins apart at a glance.
String shortAddress(String address) {
  const keep = 8;
  if (address.length <= keep * 2) return spacedHex(address).trimRight();
  final head = spacedHex(address.substring(0, keep)).trimRight();
  final tail = spacedHex(address.substring(address.length - keep)).trimRight();
  return '$head … $tail';
}

/// "Unconfirmed", or how deep the coin's transaction is against `tipHeight`.
String confirmationLabel(Coin coin, int tipHeight) {
  final height = coin.confirmationHeight;
  if (height == null) return 'Unconfirmed';
  // A confirmed coin has at least one confirmation even while the tip we hold lags its block.
  final confirmations = max(1, tipHeight - height + 1);
  return confirmations == 1 ? '1 confirmation' : '$confirmations confirmations';
}

/// One coin, as both coin lists show it: its value, the address it was paid to, which keychain
/// and how settled it is, and whether it is frozen — said with an icon and a word, never by
/// colour alone.
class CoinTile extends StatelessWidget {
  final Coin coin;

  /// The chain tip, which turns the coin's confirmation height into a count.
  final int tipHeight;
  final Widget? leading;
  final Widget? trailing;
  final GestureTapCallback? onTap;
  final bool enabled;

  /// A line under the tags saying why the row is the way it is.
  final String? note;

  /// Freezes the coin. Given, a possible dust attack that isn't frozen yet says what the flag
  /// means and offers a Freeze button, so acting on the warning takes one tap.
  final VoidCallback? onFreeze;

  const CoinTile({
    super.key,
    required this.coin,
    required this.tipHeight,
    this.leading,
    this.trailing,
    this.onTap,
    this.enabled = true,
    this.note,
    this.onFreeze,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final keychain = coin.isChange
        ? 'Change #${coin.derivationIndex}'
        : 'Receive #${coin.derivationIndex}';
    final onFreeze = this.onFreeze;
    return ListTile(
      enabled: enabled,
      onTap: onTap,
      leading: leading,
      trailing: trailing,
      title: SatoshiText(
        value: coin.value,
        hideLeadingWhitespace: true,
        align: TextAlign.start,
      ),
      subtitle: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        spacing: 4,
        children: [
          Text(
            shortAddress(coin.address),
            style: monospaceTextStyle.copyWith(
              fontSize: theme.textTheme.bodySmall?.fontSize,
            ),
          ),
          Wrap(
            spacing: 4,
            runSpacing: 4,
            children: [
              _CoinTag(label: keychain),
              _CoinTag(label: confirmationLabel(coin, tipHeight)),
              if (coin.frozen)
                _CoinTag(
                  label: 'Frozen',
                  icon: Icons.lock_rounded,
                  strong: true,
                ),
              if (coin.possibleDustAttack)
                _CoinTag(
                  label: 'Possible dust attack',
                  icon: Icons.warning_amber_rounded,
                  warning: true,
                ),
            ],
          ),
          if (note case final note?) Text(note),
          if (coin.possibleDustAttack && !coin.frozen && onFreeze != null) ...[
            Text(
              'Someone may have sent this tiny coin to trace your wallet. '
              'Freeze it to keep it out of your payments.',
            ),
            Align(
              alignment: AlignmentDirectional.centerStart,
              child: FilledButton.tonalIcon(
                onPressed: onFreeze,
                icon: const Icon(Icons.lock_rounded),
                label: const Text('Freeze'),
              ),
            ),
          ],
        ],
      ),
    );
  }
}

class _CoinTag extends StatelessWidget {
  final String label;
  final IconData? icon;

  /// Drawn in the accent container, for the one tag that changes what the wallet will do.
  final bool strong;

  /// Drawn in the app's caution amber, for a tag that asks the user to look at the coin.
  final bool warning;

  const _CoinTag({
    required this.label,
    this.icon,
    this.strong = false,
    this.warning = false,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final (background, foreground) = warning
        ? (tintSurfaceContainer(context, tint: cautionColor), cautionColor)
        : strong
        ? (colors.tertiaryContainer, colors.onTertiaryContainer)
        : (colors.surfaceContainerHighest, colors.onSurfaceVariant);
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
      decoration: BoxDecoration(
        color: background,
        borderRadius: BorderRadius.circular(6),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 2,
        children: [
          if (icon != null) Icon(icon, size: 12, color: foreground),
          // Flexible, so at a large text size a long tag wraps inside the row's width.
          Flexible(
            child: Text(
              label,
              style: theme.textTheme.labelSmall?.copyWith(color: foreground),
            ),
          ),
        ],
      ),
    );
  }
}

/// The More menu's line under Coins. It names the coins that may be part of a dust attack until
/// they're frozen, because people who never open the Coins page would otherwise miss the flag.
class CoinsMenuSubtitle extends StatelessWidget {
  final List<Coin> coins;

  const CoinsMenuSubtitle({super.key, required this.coins});

  @override
  Widget build(BuildContext context) {
    final flagged = coins
        .where((coin) => coin.possibleDustAttack && !coin.frozen)
        .length;
    if (flagged == 0) {
      return const Text('View coins and freeze any you want kept apart');
    }
    return Text(
      '${flagged == 1 ? '1 coin' : '$flagged coins'} may be part of a dust attack',
      style: TextStyle(color: cautionColor),
    );
  }
}

/// Every coin the wallet holds, each with a switch to freeze it.
///
/// Rebuilt from the wallet's tx stream, which a freeze pushes to, so the list, its totals and
/// every other view of the coins move together.
class CoinsPage extends StatelessWidget {
  final ScrollController? scrollController;

  const CoinsPage({super.key, this.scrollController});

  @override
  Widget build(BuildContext context) {
    final walletCtx = WalletContext.of(context)!;
    return StreamBuilder(
      stream: walletCtx.txStream,
      builder: (context, _) {
        final coins = walletCtx.superWallet.listCoins(
          masterAppkey: walletCtx.masterAppkey,
        );
        final tipHeight = walletCtx.superWallet.height();
        return CustomScrollView(
          controller: scrollController,
          shrinkWrap: true,
          slivers: [
            SliverToBoxAdapter(child: _CoinsSummary(coins: coins)),
            SliverSafeArea(
              top: false,
              sliver: coins.isEmpty
                  ? SliverToBoxAdapter(child: _NoCoins())
                  : SliverList.builder(
                      itemCount: coins.length,
                      itemBuilder: (context, index) => CoinTile(
                        coin: coins[index],
                        tipHeight: tipHeight,
                        trailing: _FreezeButton(coin: coins[index]),
                        onFreeze: () => _setFrozen(context, coins[index], true),
                      ),
                    ),
            ),
          ],
        );
      },
    );
  }
}

class _CoinsSummary extends StatelessWidget {
  final List<Coin> coins;

  const _CoinsSummary({required this.coins});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final total = coins.fold(0, (sum, coin) => sum + coin.value);
    final frozen = coins
        .where((coin) => coin.frozen)
        .fold(0, (sum, coin) => sum + coin.value);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        ListTile(
          leading: summaryRowLabel(context, 'Total'),
          title: SatoshiText(value: total),
        ),
        ListTile(
          leading: summaryRowLabel(context, 'Frozen'),
          title: SatoshiText(value: frozen),
        ),
        Padding(
          padding: const EdgeInsets.fromLTRB(16, 0, 16, 8),
          child: Text(
            'Frozen coins are never spent automatically. Freezing is saved '
            'only in this app and is not part of your backup.',
            style: theme.textTheme.bodySmall?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ),
        const Divider(height: 1),
      ],
    );
  }
}

class _NoCoins extends StatelessWidget {
  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 32),
      child: Column(
        spacing: 8,
        children: [
          Icon(
            Icons.toll_rounded,
            size: 32,
            color: theme.colorScheme.onSurfaceVariant,
          ),
          Text('No coins yet', style: theme.textTheme.titleMedium),
          Text(
            'Coins appear here once this wallet receives bitcoin.',
            textAlign: TextAlign.center,
            style: theme.textTheme.bodyMedium?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ],
      ),
    );
  }
}

/// Freezes or unfreezes `coin`. The wallet's tx stream redraws every view of the coins after.
void _setFrozen(BuildContext context, Coin coin, bool frozen) {
  final walletCtx = WalletContext.of(context)!;
  try {
    walletCtx.superWallet.setCoinFrozen(
      masterAppkey: walletCtx.masterAppkey,
      outpoint: coin.outpoint,
      frozen: frozen,
    );
  } catch (e) {
    showErrorSnackbar(
      context,
      '${frozen ? 'Freezing' : 'Unfreezing'} the coin failed. '
      '${displayExceptionMessage(e)}',
    );
  }
}

class _FreezeButton extends StatelessWidget {
  final Coin coin;

  const _FreezeButton({required this.coin});

  @override
  Widget build(BuildContext context) {
    return IconButton(
      isSelected: coin.frozen,
      icon: const Icon(Icons.lock_open_rounded),
      selectedIcon: const Icon(Icons.lock_rounded),
      tooltip: coin.frozen ? 'Unfreeze coin' : 'Freeze coin',
      onPressed: () => _setFrozen(context, coin, !coin.frozen),
    );
  }
}

/// Chooses the coins one send spends.
///
/// Pops with the chosen coins, an empty list to let the wallet choose, or null when dismissed.
/// The send spends every chosen coin and nothing else, so a frozen coin is shown but cannot be
/// checked: choosing it here would only be refused when the send is planned.
class CoinPicker extends StatefulWidget {
  final List<Coin> coins;

  /// [coinKey]s of the coins already chosen; empty when the wallet is choosing.
  final Set<String> initiallySelected;
  final int tipHeight;
  final ScrollController? scrollController;

  const CoinPicker({
    super.key,
    required this.coins,
    required this.initiallySelected,
    required this.tipHeight,
    this.scrollController,
  });

  @override
  State<CoinPicker> createState() => _CoinPickerState();
}

class _CoinPickerState extends State<CoinPicker> {
  /// Coins chosen earlier that have since been spent or frozen drop out here, so confirming
  /// the picker always hands the send a choice it can plan.
  late final Set<String> selected = widget.coins
      .where((coin) => !coin.frozen)
      .map(coinKey)
      .where(widget.initiallySelected.contains)
      .toSet();

  List<Coin> get chosen =>
      widget.coins.where((coin) => selected.contains(coinKey(coin))).toList();

  void toggle(Coin coin) {
    final key = coinKey(coin);
    setState(
      () => selected.contains(key) ? selected.remove(key) : selected.add(key),
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final chosen = this.chosen;
    final total = chosen.fold(0, (sum, coin) => sum + coin.value);

    final list = CustomScrollView(
      controller: widget.scrollController,
      shrinkWrap: true,
      slivers: [
        SliverToBoxAdapter(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(16, 0, 16, 8),
            child: Text(
              'This payment spends exactly the coins you check.',
              style: theme.textTheme.bodyMedium?.copyWith(
                color: theme.colorScheme.onSurfaceVariant,
              ),
            ),
          ),
        ),
        SliverList.builder(
          itemCount: widget.coins.length,
          itemBuilder: (context, index) {
            final coin = widget.coins[index];
            return CoinTile(
              coin: coin,
              tipHeight: widget.tipHeight,
              enabled: !coin.frozen,
              onTap: coin.frozen ? null : () => toggle(coin),
              note: coin.frozen
                  ? 'To spend this coin, unfreeze it on the Coins page.'
                  : null,
              leading: Checkbox(
                value: selected.contains(coinKey(coin)),
                onChanged: coin.frozen ? null : (_) => toggle(coin),
              ),
            );
          },
        ),
      ],
    );

    final summary = chosen.isEmpty
        ? Text('None selected', style: theme.textTheme.labelLarge)
        // Wraps, and the total shrinks rather than fade its last digits, so at a large text size
        // on a narrow phone the count and the whole total still show.
        : Wrap(
            spacing: 4,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              Text(
                '${chosen.length} selected ·',
                style: theme.textTheme.labelLarge,
              ),
              FittedBox(
                fit: BoxFit.scaleDown,
                child: SatoshiText(
                  value: total,
                  hideLeadingWhitespace: true,
                  align: TextAlign.start,
                  style: theme.textTheme.labelLarge,
                ),
              ),
            ],
          );

    // The summary takes its own line so the buttons never squeeze it, and the buttons stack
    // when even a line of their own is too narrow for them.
    final actions = BottomActionBar(
      padding: const EdgeInsets.fromLTRB(16, 8, 16, 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        spacing: 8,
        children: [
          summary,
          OverflowBar(
            alignment: MainAxisAlignment.end,
            overflowAlignment: OverflowBarAlignment.end,
            spacing: 8,
            overflowSpacing: 8,
            children: [
              TextButton(
                onPressed: () => Navigator.pop(context, <Coin>[]),
                child: const Text('Automatic'),
              ),
              FilledButton(
                onPressed: chosen.isEmpty
                    ? null
                    : () => Navigator.pop(context, chosen),
                child: Text(
                  chosen.length == 1
                      ? 'Use 1 coin'
                      : 'Use ${chosen.length} coins',
                ),
              ),
            ],
          ),
        ],
      ),
    );

    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Flexible(child: list),
        const Divider(height: 1),
        actions,
      ],
    );
  }
}
