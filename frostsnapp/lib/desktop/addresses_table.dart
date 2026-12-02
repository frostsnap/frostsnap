import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/desktop/change_address.dart';
import 'package:frostsnap/desktop/row_menu.dart';
import 'package:frostsnap/desktop/table_layout.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

/// The wallet's receive or change addresses, up to the next one it will
/// use, with what each has seen and where the unused gap begins.
class AddressesTable extends StatefulWidget {
  /// The receive or change rows. Only the keychain on show is read: each
  /// read walks the wallet's history.
  final List<AddressRow> Function(bool change) rowsFor;

  /// How many addresses past the next one the wallet asks its server about.
  final int scanAhead;
  final ValueChanged<AddressRow> onCopy;

  /// Receive addresses only: the device derives just the receive keychain
  /// from an index, and change is never handed out.
  final ValueChanged<AddressRow> onVerify;
  final ValueChanged<AddressRow> onShowInReceive;

  const AddressesTable({
    super.key,
    required this.rowsFor,
    required this.scanAhead,
    required this.onCopy,
    required this.onVerify,
    required this.onShowInReceive,
  });

  @override
  State<AddressesTable> createState() => _AddressesTableState();
}

class _AddressesTableState extends State<AddressesTable> with ClosesRowMenu {
  bool _change = false;
  final _menu = MenuController();

  @override
  MenuController get rowMenu => _menu;
  final _firstMenuItem = FocusNode(debugLabel: 'first address menu item');
  (bool, int)? _menuRow;

  /// The shown keychain's rows, read once per wallet update rather than on
  /// every rebuild: reading them walks the wallet in Rust.
  List<AddressRow>? _rows;

  @override
  void didUpdateWidget(AddressesTable oldWidget) {
    super.didUpdateWidget(oldWidget);
    // A new table from the parent means the wallet changed.
    _rows = null;
  }

  @override
  void dispose() {
    _firstMenuItem.dispose();
    super.dispose();
  }

  AddressRow? _currentMenuRow(List<AddressRow> rows) {
    final target = _menuRow;
    if (target == null || target.$1 != _change) return null;
    return rows.where((row) => row.index == target.$2).firstOrNull;
  }

  void _showMenu(AddressRow row, Offset globalPosition, bool fromKeyboard) {
    final box = context.findRenderObject()! as RenderBox;
    setState(() => _menuRow = (row.isChange, row.index));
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

  /// A change address is the wallet's own, for its change. Handing it out
  /// would put someone else's payment beside that change, so copying one
  /// takes a second look.
  Future<void> _copyChange(AddressRow row) async {
    if (await confirmCopyChangeAddress(context)) widget.onCopy(row);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final rows = _rows ??= widget.rowsFor(_change);
    final lastUsed = rows.lastIndexWhere((row) => row.used);
    final menuRow = _currentMenuRow(rows);
    // Applies a menu choice to the row as the list has it now.
    void onMenuRow(ValueChanged<AddressRow> action) {
      if (menuRow != null) action(menuRow);
    }

    final receiveRow = menuRow != null && !menuRow.isChange;
    final muted = theme.textTheme.bodySmall?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );

    return MenuAnchor(
      controller: _menu,
      menuChildren: [
        MenuItemButton(
          focusNode: _firstMenuItem,
          leadingIcon: const Icon(Icons.copy_rounded),
          onPressed: () => onMenuRow(
            menuRow?.isChange == true ? _copyChange : widget.onCopy,
          ),
          child: Text(
            menuRow?.isChange == true ? 'Copy change address…' : 'Copy address',
          ),
        ),
        if (receiveRow) ...[
          MenuItemButton(
            leadingIcon: const Icon(Icons.verified_user_outlined),
            onPressed: () => onMenuRow(widget.onVerify),
            child: const Text('Verify on device'),
          ),
          MenuItemButton(
            leadingIcon: const Icon(Icons.qr_code_rounded),
            onPressed: () => onMenuRow(widget.onShowInReceive),
            child: const Text('Show in Receive'),
          ),
        ],
      ],
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(16, 8, 16, 8),
            child: Align(
              alignment: AlignmentDirectional.centerStart,
              child: SegmentedButton<bool>(
                showSelectedIcon: false,
                style: const ButtonStyle(visualDensity: VisualDensity.compact),
                segments: const [
                  ButtonSegment(value: false, label: Text('Receive')),
                  ButtonSegment(value: true, label: Text('Change')),
                ],
                selected: {_change},
                onSelectionChanged: (choice) => setState(() {
                  _change = choice.single;
                  _rows = null;
                }),
              ),
            ),
          ),
          Expanded(
            child: ScrollsWhenNarrow(
              minWidth: _minTableWidth(context),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  const _AddressHeaderRow(),
                  const Divider(height: 1),
                  Expanded(
                    child: ListView.builder(
                      itemCount: rows.length,
                      itemBuilder: (context, index) {
                        final tile = _AddressRowTile(
                          row: rows[index],
                          onMenu: (position, fromKeyboard) =>
                              _showMenu(rows[index], position, fromKeyboard),
                        );
                        // A line where the unused gap begins: past it, nothing has
                        // been paid yet. With nothing used, it begins at the top.
                        final gapAbove = lastUsed < 0 && index == 0;
                        final gapBelow =
                            index == lastUsed && index < rows.length - 1;
                        if (!gapAbove && !gapBelow) return tile;
                        final gap = Semantics(
                          label:
                              'The addresses below this line have no payments yet.',
                          child: Divider(
                            key: const Key('address-gap'),
                            height: 1,
                            color: theme.colorScheme.outline,
                          ),
                        );
                        return Column(
                          mainAxisSize: MainAxisSize.min,
                          children: gapAbove ? [gap, tile] : [tile, gap],
                        );
                      },
                    ),
                  ),
                ],
              ),
            ),
          ),
          const Divider(height: 1),
          Padding(
            padding: const EdgeInsets.fromLTRB(16, 8, 16, 8),
            child: Text(
              _change
                  ? 'Change addresses are never handed out, so they are not '
                        'verified on a device. The wallet watches the next '
                        '${widget.scanAhead} addresses after the last one shown.'
                  : 'The wallet watches the next ${widget.scanAhead} '
                        'addresses after the last one shown. A payment to an '
                        'address further out is not seen until the wallet '
                        'reaches that address.',
              style: muted,
            ),
          ),
        ],
      ),
    );
  }
}

const _rowHeight = 40.0;
const _cellPadding = EdgeInsets.symmetric(horizontal: 12);
const _indexWidth = 64.0;
const _txsWidth = 120.0;
const _balanceWidth = 170.0;
const _statusWidth = 80.0;

/// Room for a shortened address before the table scrolls sideways.
const _addressMinWidth = 160.0;

/// The narrowest the columns go before the table scrolls sideways. They
/// widen with the text.
double _minTableWidth(BuildContext context) =>
    columnScale(context) *
    (_indexWidth + _addressMinWidth + _txsWidth + _balanceWidth + _statusWidth);

class _AddressColumns extends StatelessWidget {
  final Widget index, address, txs, balance, status;

  const _AddressColumns({
    required this.index,
    required this.address,
    required this.txs,
    required this.balance,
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
          width: _indexWidth * scale,
          child: cell(index, align: AlignmentDirectional.centerEnd),
        ),
        Expanded(child: cell(address)),
        SizedBox(
          width: _txsWidth * scale,
          child: cell(txs, align: AlignmentDirectional.centerEnd),
        ),
        SizedBox(
          width: _balanceWidth * scale,
          child: cell(
            FittedAmount(child: balance),
            align: AlignmentDirectional.centerEnd,
          ),
        ),
        SizedBox(width: _statusWidth * scale, child: cell(status)),
      ],
    );
  }
}

class _AddressHeaderRow extends StatelessWidget {
  const _AddressHeaderRow();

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
        child: const _AddressColumns(
          index: Text('#'),
          address: Text('Address'),
          txs: Text('Transactions'),
          balance: Text('Balance'),
          status: Text('Status'),
        ),
      ),
    );
  }
}

class _AddressRowTile extends StatelessWidget {
  final AddressRow row;

  /// Opens the row's menu at a global position, saying whether the
  /// keyboard asked for it.
  final void Function(Offset position, bool fromKeyboard) onMenu;

  const _AddressRowTile({required this.row, required this.onMenu});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final text = theme.textTheme.bodyMedium!;
    final muted = text.copyWith(color: theme.colorScheme.onSurfaceVariant);

    void menuFromKeyboard() {
      final box = context.findRenderObject()! as RenderBox;
      onMenu(box.localToGlobal(Offset(_indexWidth, box.size.height)), true);
    }

    // A row's actions are all in its menu, so activating the row opens it:
    // at the pointer for a click, under the row for Enter or a screen reader.
    Offset? pointer;

    return CallbackShortcuts(
      bindings: {
        const SingleActivator(LogicalKeyboardKey.f10, shift: true):
            menuFromKeyboard,
        const SingleActivator(LogicalKeyboardKey.contextMenu): menuFromKeyboard,
      },
      child: GestureDetector(
        onSecondaryTapUp: (details) => onMenu(details.globalPosition, false),
        child: MergeSemantics(
          child: Semantics(
            button: true,
            child: InkWell(
              onTapDown: (details) => pointer = details.globalPosition,
              // A press that became a drag leaves no pointer for Enter.
              onTapCancel: () => pointer = null,
              onTap: () {
                final at = pointer;
                pointer = null;
                at == null ? menuFromKeyboard() : onMenu(at, false);
              },
              child: ConstrainedBox(
                constraints: const BoxConstraints(minHeight: _rowHeight),
                child: DefaultTextStyle(
                  style: text,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  child: _AddressColumns(
                    index: Text('${row.index}', style: muted),
                    address: Text(
                      row.address,
                      style: monospaceTextStyle.copyWith(
                        fontSize: text.fontSize,
                        color: row.used ? muted.color : text.color,
                      ),
                    ),
                    txs: Text('${row.txCount}'),
                    balance: SatoshiText(value: row.balance, style: text),
                    status: Text(
                      row.isNext
                          ? 'Next'
                          : row.used
                          ? 'Used'
                          : '',
                      style: row.isNext
                          ? text.copyWith(color: theme.colorScheme.primary)
                          : muted,
                    ),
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
