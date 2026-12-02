import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/desktop/change_address.dart';
import 'package:frostsnap/desktop/row_menu.dart';
import 'package:frostsnap/desktop/table_layout.dart';
import 'package:frostsnap/desktop/tx_table.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_coins.dart';

/// Freezes or unfreezes each coin, carrying on past a failure so one bad
/// coin does not leave the rest unchanged. Returns the coins that failed and
/// why; what actually happened is read back from the wallet, never assumed.
List<(Coin, Object)> setCoinsFrozen(
  List<Coin> coins,
  bool frozen,
  void Function(Coin coin) setOne,
) {
  final failures = <(Coin, Object)>[];
  for (final coin in coins) {
    try {
      setOne(coin);
    } catch (error) {
      failures.add((coin, error));
    }
  }
  return failures;
}

/// The wallet's coins as a table: pick several with the mouse or keyboard,
/// then spend or freeze them together.
class CoinsTable extends StatefulWidget {
  final List<Coin> coins;

  /// The chain tip, which turns a confirmation height into a count.
  final int tipHeight;
  final ValueChanged<List<Coin>> onSpend;
  final void Function(List<Coin> coins, bool frozen) onSetFrozen;
  final ValueChanged<Coin> onCopyAddress;
  final ValueChanged<Coin> onCopyOutpoint;
  final ValueChanged<Coin> onExplore;

  const CoinsTable({
    super.key,
    required this.coins,
    required this.tipHeight,
    required this.onSpend,
    required this.onSetFrozen,
    required this.onCopyAddress,
    required this.onCopyOutpoint,
    required this.onExplore,
  });

  @override
  State<CoinsTable> createState() => CoinsTableState();
}

class CoinsTableState extends State<CoinsTable> with ClosesRowMenu {
  /// [coinKey]s of the chosen coins.
  Set<String> selection = {};

  /// Where a Shift-click extends from.
  String? _anchor;

  final _menu = MenuController();
  final _firstMenuItem = FocusNode(debugLabel: 'first coin menu item');

  @override
  MenuController get rowMenu => _menu;
  String? _menuCoin;

  /// Holds the keyboard when no row does, so Select All reaches the table
  /// as soon as it shows, and again after a button that had the keyboard
  /// goes away.
  final _tableFocus = FocusNode(debugLabel: 'coins table', skipTraversal: true);

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || ModalRoute.of(context)?.isCurrent == false) return;
      final focused = FocusManager.instance.primaryFocus?.context;
      // Never out of a text field the user is typing in.
      if (focused?.findAncestorWidgetOfExactType<EditableText>() != null) {
        return;
      }
      _tableFocus.requestFocus();
    });
  }

  @override
  void dispose() {
    _firstMenuItem.dispose();
    _tableFocus.dispose();
    super.dispose();
  }

  @override
  void didUpdateWidget(CoinsTable oldWidget) {
    super.didUpdateWidget(oldWidget);
    // A coin spent, or gone in a reorg, leaves the selection with the list.
    // One frozen elsewhere stays, and turns Spend selected off.
    final present = {for (final coin in widget.coins) coinKey(coin)};
    selection = selection.intersection(present);
    if (!present.contains(_anchor)) _anchor = null;
  }

  List<Coin> get _selected => [
    for (final coin in widget.coins)
      if (selection.contains(coinKey(coin))) coin,
  ];

  Coin? _coin(String? key) =>
      widget.coins.where((coin) => coinKey(coin) == key).firstOrNull;

  bool get _extendKey => defaultTargetPlatform == TargetPlatform.macOS
      ? HardwareKeyboard.instance.isMetaPressed
      : HardwareKeyboard.instance.isControlPressed;

  void _click(int index) {
    final key = coinKey(widget.coins[index]);
    setState(() {
      final anchor = _anchor;
      final anchorIndex = widget.coins.indexWhere(
        (coin) => coinKey(coin) == anchor,
      );
      if (HardwareKeyboard.instance.isShiftPressed && anchorIndex >= 0) {
        final (from, to) = anchorIndex < index
            ? (anchorIndex, index)
            : (index, anchorIndex);
        selection = {
          for (final coin in widget.coins.sublist(from, to + 1)) coinKey(coin),
        };
        return;
      }
      if (_extendKey) {
        _toggleKey(key);
      } else {
        selection = {key};
      }
      _anchor = key;
    });
  }

  void _toggleKey(String key) {
    if (!selection.remove(key)) selection.add(key);
  }

  /// A checkbox or Space picks or drops one coin, and a later Shift-click
  /// extends from it.
  void _toggle(Coin coin) => setState(() {
    final key = coinKey(coin);
    _toggleKey(key);
    _anchor = key;
  });

  void _selectAll() => setState(
    () => selection = {for (final coin in widget.coins) coinKey(coin)},
  );

  void _showMenu(Coin coin, Offset globalPosition, bool fromKeyboard) {
    final box = context.findRenderObject()! as RenderBox;
    setState(() => _menuCoin = coinKey(coin));
    _menu.open(position: box.globalToLocal(globalPosition));
    // A menu opened from the keyboard takes the focus, so the arrow keys and
    // Enter act on it rather than on the rows under it. Closing it hands the
    // focus back to the row.
    if (fromKeyboard) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted && _menu.isOpen) _firstMenuItem.requestFocus();
      });
    }
  }

  /// Copies a coin's address. A change address, as in the Addresses tab,
  /// only after a warning: it is not one to be paid at.
  Future<void> _copyAddress(Coin coin) async {
    if (coin.isChange && !await confirmCopyChangeAddress(context)) return;
    widget.onCopyAddress(coin);
  }

  /// Applies a menu choice to the coin as the list has it now.
  void _onMenuCoin(void Function(Coin coin) action) {
    final coin = _coin(_menuCoin);
    if (coin != null) action(coin);
  }

  @override
  Widget build(BuildContext context) {
    final coins = widget.coins;
    final chosen = _selected;
    final menuCoin = _coin(_menuCoin);

    return MenuAnchor(
      controller: _menu,
      menuChildren: [
        MenuItemButton(
          focusNode: _firstMenuItem,
          leadingIcon: const Icon(Icons.copy_rounded),
          onPressed: () => _onMenuCoin(_copyAddress),
          child: Text(
            menuCoin?.isChange == true
                ? 'Copy change address…'
                : 'Copy address',
          ),
        ),
        MenuItemButton(
          leadingIcon: const Icon(Icons.tag_rounded),
          onPressed: () => _onMenuCoin(widget.onCopyOutpoint),
          child: const Text('Copy outpoint'),
        ),
        MenuItemButton(
          leadingIcon: const Icon(Icons.north_east),
          // Never offered for a frozen coin; the wallet refuses one anyway.
          onPressed: menuCoin == null || menuCoin.frozen
              ? null
              : () => _onMenuCoin((coin) => widget.onSpend([coin])),
          child: const Text('Spend this coin'),
        ),
        MenuItemButton(
          leadingIcon: Icon(
            menuCoin?.frozen == true
                ? Icons.lock_open_rounded
                : Icons.lock_rounded,
          ),
          onPressed: () =>
              _onMenuCoin((coin) => widget.onSetFrozen([coin], !coin.frozen)),
          child: Text(menuCoin?.frozen == true ? 'Unfreeze' : 'Freeze'),
        ),
        MenuItemButton(
          leadingIcon: const Icon(Icons.open_in_new_rounded),
          onPressed: () => _onMenuCoin(widget.onExplore),
          child: const Text('View transaction in block explorer'),
        ),
      ],
      // ⌘A (Ctrl+A elsewhere) and the Edit menu's Select All both arrive as
      // this intent, from whatever in the table has the keyboard.
      child: Actions(
        actions: {
          SelectAllTextIntent: CallbackAction<SelectAllTextIntent>(
            onInvoke: (_) => _selectAll(),
          ),
        },
        child: Focus(
          focusNode: _tableFocus,
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _CoinActions(
                selected: chosen,
                onSpend: () => widget.onSpend(chosen),
                onSetFrozen: (frozen) => widget.onSetFrozen([
                  for (final coin in chosen)
                    if (coin.frozen != frozen) coin,
                ], frozen),
                summary: CoinsSummary(
                  total: _sum(coins),
                  frozen: _sum(coins.where((coin) => coin.frozen)),
                  selectedCount: chosen.length,
                  selectedValue: _sum(chosen),
                ),
              ),
              Expanded(
                child: ScrollsWhenNarrow(
                  minWidth: _minTableWidth(context),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      const _CoinHeaderRow(),
                      const Divider(height: 1),
                      Expanded(
                        child: coins.isEmpty
                            ? const Center(child: Text('No coins yet'))
                            : ListView.builder(
                                itemCount: coins.length,
                                itemBuilder: (context, index) => _CoinRow(
                                  key: ValueKey(
                                    'coin ${coinKey(coins[index])}',
                                  ),
                                  coin: coins[index],
                                  tipHeight: widget.tipHeight,
                                  selected: selection.contains(
                                    coinKey(coins[index]),
                                  ),
                                  onClick: () => _click(index),
                                  onToggle: () => _toggle(coins[index]),
                                  onMenu: (position, fromKeyboard) => _showMenu(
                                    coins[index],
                                    position,
                                    fromKeyboard,
                                  ),
                                ),
                              ),
                      ),
                    ],
                  ),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  static int _sum(Iterable<Coin> coins) =>
      coins.fold(0, (sum, coin) => sum + coin.value);
}

/// The actions on the chosen coins beside the totals, over the freezing
/// note: one band that keeps its height as coins are picked, so the table
/// never moves under the pointer.
class _CoinActions extends StatelessWidget {
  final List<Coin> selected;
  final VoidCallback onSpend;
  final ValueChanged<bool> onSetFrozen;
  final Widget summary;

  const _CoinActions({
    required this.selected,
    required this.onSpend,
    required this.onSetFrozen,
    required this.summary,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final anyFrozen = selected.any((coin) => coin.frozen);
    final spend = FilledButton(
      onPressed: selected.isEmpty || anyFrozen ? null : onSpend,
      child: const Text('Spend selected'),
    );
    return Padding(
      padding: const EdgeInsets.fromLTRB(16, 8, 16, 4),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        spacing: 8,
        children: [
          // One line while it fits. With large text or a narrow window the
          // buttons wrap, and the totals go under them.
          Wrap(
            alignment: WrapAlignment.spaceBetween,
            crossAxisAlignment: WrapCrossAlignment.end,
            spacing: 8,
            runSpacing: 8,
            children: [
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: [
                  anyFrozen
                      ? Tooltip(
                          message: 'Unfreeze the frozen coins first',
                          child: spend,
                        )
                      : spend,
                  // Always there and always as wide as its longer label, so
                  // picking coins never reflows the band. With frozen coins
                  // chosen, unfreezing them is what lets Spend work.
                  OutlinedButton(
                    onPressed: selected.isEmpty
                        ? null
                        : () => onSetFrozen(!anyFrozen),
                    child: ConstrainedBox(
                      constraints: BoxConstraints(
                        minWidth: [_freezeLabel, _unfreezeLabel]
                            .map((label) => _labelWidth(context, label))
                            .reduce(max),
                      ),
                      child: Text(
                        anyFrozen ? _unfreezeLabel : _freezeLabel,
                        textAlign: TextAlign.center,
                      ),
                    ),
                  ),
                ],
              ),
              summary,
            ],
          ),
          Text(
            frozenCoinsNote,
            style: theme.textTheme.bodySmall?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ],
      ),
    );
  }
}

const _freezeLabel = 'Freeze selected';
const _unfreezeLabel = 'Unfreeze selected';

/// How wide [label] is on a button at the current text size.
double _labelWidth(BuildContext context, String label) {
  final painter = TextPainter(
    text: TextSpan(text: label, style: Theme.of(context).textTheme.labelLarge),
    textScaler: MediaQuery.textScalerOf(context),
    textDirection: Directionality.of(context),
    maxLines: 1,
  )..layout();
  final width = painter.width;
  painter.dispose();
  return width;
}

/// The coins' total, how much of it is frozen, and what is chosen.
class CoinsSummary extends StatelessWidget {
  final int total;
  final int frozen;
  final int selectedCount;
  final int selectedValue;

  const CoinsSummary({
    super.key,
    required this.total,
    required this.frozen,
    required this.selectedCount,
    required this.selectedValue,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final label = theme.textTheme.labelMedium?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    Widget figure(String name, int value) => Row(
      mainAxisSize: MainAxisSize.min,
      spacing: 8,
      children: [
        Text(name, style: label),
        SatoshiText(value: value, hideLeadingWhitespace: true),
      ],
    );
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.end,
      children: [
        figure('Total', total),
        figure('Frozen total', frozen),
        // Its line is kept while nothing is chosen, so choosing one never
        // moves the table.
        Visibility(
          visible: selectedCount > 0,
          maintainSize: true,
          maintainAnimation: true,
          maintainState: true,
          child: figure('$selectedCount selected', selectedValue),
        ),
      ],
    );
  }
}

const _rowHeight = 40.0;
const _cellPadding = EdgeInsets.symmetric(horizontal: 12);
// Each fits its longest label in full at the default text size.
// desktop_window_test.dart checks this at the minimum window size.
const _checkWidth = 40.0;
const _addressWidth = 180.0;
const _originWidth = 115.0;
const _confirmationsWidth = 135.0;
const _statusWidth = 95.0;

/// Room for an amount such as "0.00 012 345 ₿". A longer one scales down.
const _amountMinWidth = 120.0;

/// The narrowest the columns go before the table scrolls sideways. The
/// checkbox keeps its size, and the text columns widen with the text.
double _minTableWidth(BuildContext context) =>
    _checkWidth +
    columnScale(context) *
        (_amountMinWidth +
            _addressWidth +
            _originWidth +
            _confirmationsWidth +
            _statusWidth);

class _CoinColumns extends StatelessWidget {
  final Widget check, amount, address, origin, confirmations, status;

  const _CoinColumns({
    required this.check,
    required this.amount,
    required this.address,
    required this.origin,
    required this.confirmations,
    required this.status,
  });

  @override
  Widget build(BuildContext context) {
    final scale = columnScale(context);
    Widget cell(Widget child, {AlignmentGeometry? align}) => Padding(
      padding: _cellPadding,
      child: Align(
        alignment: align ?? AlignmentDirectional.centerStart,
        child: child,
      ),
    );
    return Row(
      children: [
        SizedBox(
          width: _checkWidth,
          child: Center(child: check),
        ),
        Expanded(
          child: cell(
            FittedAmount(child: amount),
            align: AlignmentDirectional.centerEnd,
          ),
        ),
        SizedBox(width: _addressWidth * scale, child: cell(address)),
        SizedBox(width: _originWidth * scale, child: cell(origin)),
        SizedBox(
          width: _confirmationsWidth * scale,
          child: cell(confirmations),
        ),
        SizedBox(width: _statusWidth * scale, child: cell(status)),
      ],
    );
  }
}

class _CoinHeaderRow extends StatelessWidget {
  const _CoinHeaderRow();

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return DefaultTextStyle(
      style: theme.textTheme.labelMedium!.copyWith(
        color: theme.colorScheme.onSurfaceVariant,
      ),
      // A minimum, not a fixed height, so larger text still fits.
      child: ConstrainedBox(
        constraints: const BoxConstraints(minHeight: 32),
        child: const _CoinColumns(
          check: SizedBox.shrink(),
          amount: Text('Amount'),
          address: Text('Address'),
          origin: Text('Origin'),
          confirmations: Text('Confirmations'),
          status: Text('Status'),
        ),
      ),
    );
  }
}

class _CoinRow extends StatefulWidget {
  final Coin coin;
  final int tipHeight;
  final bool selected;
  final VoidCallback onClick;
  final VoidCallback onToggle;

  /// Opens the coin's menu at a global position, saying whether the
  /// keyboard asked for it.
  final void Function(Offset position, bool fromKeyboard) onMenu;

  const _CoinRow({
    super.key,
    required this.coin,
    required this.tipHeight,
    required this.selected,
    required this.onClick,
    required this.onToggle,
    required this.onMenu,
  });

  @override
  State<_CoinRow> createState() => _CoinRowState();
}

class _CoinRowState extends State<_CoinRow> {
  final _focus = FocusNode();

  @override
  void dispose() {
    _focus.dispose();
    super.dispose();
  }

  void _menuFromKeyboard() {
    final box = context.findRenderObject()! as RenderBox;
    widget.onMenu(
      box.localToGlobal(Offset(_checkWidth, box.size.height)),
      true,
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final coin = widget.coin;
    final text = theme.textTheme.bodyMedium!;
    final muted = text.copyWith(color: theme.colorScheme.onSurfaceVariant);

    return CallbackShortcuts(
      bindings: {
        const SingleActivator(LogicalKeyboardKey.space): widget.onToggle,
        const SingleActivator(LogicalKeyboardKey.f10, shift: true):
            _menuFromKeyboard,
        const SingleActivator(LogicalKeyboardKey.contextMenu):
            _menuFromKeyboard,
      },
      child: GestureDetector(
        onSecondaryTapUp: (details) =>
            widget.onMenu(details.globalPosition, false),
        child: MergeSemantics(
          child: Material(
            color: widget.selected
                ? theme.colorScheme.secondaryContainer
                : Colors.transparent,
            child: InkWell(
              focusNode: _focus,
              onTap: () {
                // A click also gives the row the keyboard, so Space, ⌘A
                // and the menu key work on it next.
                _focus.requestFocus();
                widget.onClick();
              },
              child: ConstrainedBox(
                constraints: const BoxConstraints(minHeight: _rowHeight),
                child: DefaultTextStyle(
                  style: text,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  child: _CoinColumns(
                    // The row takes the keyboard; the box is for the mouse.
                    check: ExcludeFocus(
                      child: Checkbox(
                        value: widget.selected,
                        onChanged: (_) {
                          // As a click on the row does, so Space acts here.
                          _focus.requestFocus();
                          widget.onToggle();
                        },
                      ),
                    ),
                    amount: SatoshiText(value: coin.value, style: text),
                    address: Text(
                      shortAddress(coin.address),
                      style: monospaceTextStyle.copyWith(
                        fontSize: theme.textTheme.bodySmall?.fontSize,
                        color: muted.color,
                      ),
                    ),
                    origin: Text(
                      '${coin.isChange ? 'Change' : 'Receive'} '
                      '#${coin.derivationIndex}',
                      style: muted,
                    ),
                    confirmations: Text(
                      _confirmations(coin, widget.tipHeight),
                      style: muted,
                    ),
                    status: coin.frozen
                        ? const _FrozenChip()
                        : const SizedBox.shrink(),
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

/// As the transactions table counts them, so the two tables agree.
String _confirmations(Coin coin, int tipHeight) {
  final height = coin.confirmationHeight;
  if (height == null) return 'Unconfirmed';
  // Confirmed has at least one, even while the tip we hold lags its block.
  return confirmationsLabel(max(1, tipHeight - height + 1));
}

/// Says "frozen" with an icon and a word, never by colour alone.
class _FrozenChip extends StatelessWidget {
  const _FrozenChip();

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final color = theme.colorScheme.onTertiaryContainer;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
      decoration: BoxDecoration(
        color: theme.colorScheme.tertiaryContainer,
        borderRadius: BorderRadius.circular(999),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4,
        children: [
          Icon(Icons.lock_rounded, size: 12, color: color),
          Flexible(
            child: Text(
              'Frozen',
              style: theme.textTheme.labelSmall?.copyWith(color: color),
            ),
          ),
        ],
      ),
    );
  }
}
