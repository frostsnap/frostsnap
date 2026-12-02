import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/desktop/addresses_table.dart';
import 'package:frostsnap/desktop/app_intents.dart';
import 'package:frostsnap/desktop/coins_table.dart';
import 'package:frostsnap/desktop/table_layout.dart';
import 'package:frostsnap/desktop/wallet_views.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_receive.dart';
import 'package:frostsnap/desktop/tx_table.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_more.dart';
import 'package:frostsnap/wallet_stranded_coins.dart';
import 'package:frostsnap/wallet_tx_details.dart';

/// The selected wallet in the desktop layout: a header with the balance and
/// the main actions over the transactions table. It opens the same sheets
/// as the phone layout.
class DesktopWalletView extends StatelessWidget {
  const DesktopWalletView({super.key});

  @override
  Widget build(BuildContext context) {
    // Absent for a frame or two while a deleted wallet leaves the list.
    final walletCtx = WalletContext.of(context);
    if (walletCtx == null) return const SizedBox();
    final frostKey = coord.getFrostKey(keyId: walletCtx.keyId);

    return ScrollsWhenShort(
      top: [
        StreamBuilder<int>(
          stream: walletCtx.unbroadcastedTxCount(),
          initialData: 0,
          builder: (context, outgoing) => DesktopWalletHeader(
            name: frostKey?.keyName() ?? 'Unknown',
            balance: DesktopBalance(txStream: walletCtx.txStream),
            outgoing: outgoing.data ?? 0,
            onMore: () => showWalletMore(context, walletCtx),
          ),
        ),
        if (frostKey != null)
          BackupWarningBanner(frostKey: frostKey, shrink: false),
        const StrandedCoinsBanner(),
      ],
      minFillHeight: _minViewHeight * columnScale(context),
      fill: _WalletViews(walletCtx: walletCtx),
    );
  }
}

/// Room for the view strip, the Coins tab's actions, and a table's headings
/// and three rows, at the default text size.
const _minViewHeight = 48.0 + 120.0 + 32.0 + 3 * 40.0;

/// The strip and whichever view of the wallet it has chosen.
class _WalletViews extends StatelessWidget {
  final WalletContext walletCtx;

  const _WalletViews({required this.walletCtx});

  @override
  Widget build(BuildContext context) {
    final views = HomeContext.of(context)!.walletViews;
    return ListenableBuilder(
      listenable: views,
      builder: (context, _) {
        final view = views.of(walletCtx.keyId);
        return Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Padding(
              padding: const EdgeInsets.fromLTRB(16, 8, 16, 4),
              child: Align(
                alignment: AlignmentDirectional.centerStart,
                // The same command as the menu and the keys.
                child: WalletViewStrip(
                  view: view,
                  onChanged: (choice) =>
                      Actions.maybeInvoke(context, choice.intent),
                ),
              ),
            ),
            Expanded(
              child: switch (view) {
                WalletView.transactions => _WalletTxTable(walletCtx: walletCtx),
                WalletView.coins => _WalletCoinsTable(walletCtx: walletCtx),
                WalletView.addresses => _WalletAddressesTable(
                  walletCtx: walletCtx,
                ),
              },
            ),
          ],
        );
      },
    );
  }
}

/// Feeds [CoinsTable] from the wallet, re-listing the coins on every update.
class _WalletCoinsTable extends StatelessWidget {
  final WalletContext walletCtx;

  const _WalletCoinsTable({required this.walletCtx});

  void _setFrozen(BuildContext context, List<Coin> coins, bool frozen) {
    final failures = setCoinsFrozen(
      coins,
      frozen,
      (coin) => walletCtx.superWallet.setCoinFrozen(
        masterAppkey: walletCtx.masterAppkey,
        outpoint: coin.outpoint,
        frozen: frozen,
      ),
    );
    if (failures.isEmpty) return;
    final (_, error) = failures.first;
    showErrorSnackbar(
      context,
      '${frozen ? 'Freezing' : 'Unfreezing'} ${failures.length} of '
      '${coins.length} coins failed. ${displayExceptionMessage(error)}',
    );
  }

  @override
  Widget build(BuildContext context) {
    return StreamBuilder<TxState>(
      stream: walletCtx.txStream,
      builder: (context, _) => CoinsTable(
        coins: walletCtx.superWallet.listCoins(
          masterAppkey: walletCtx.masterAppkey,
        ),
        tipHeight: walletCtx.superWallet.height(),
        onSpend: (coins) => showPickOutgoingTxDialog(
          context,
          walletCtx,
          coins: [for (final coin in coins) coin.outpoint],
        ),
        onSetFrozen: (coins, frozen) => _setFrozen(context, coins, frozen),
        onCopyAddress: (coin) => copyToClipboard(coin.address),
        onCopyOutpoint: (coin) => copyToClipboard('${coin.outpoint}'),
        onExplore: (coin) =>
            explorerAction(context, txid: '${coin.outpoint}'.split(':').first),
      ),
    );
  }
}

/// Feeds [AddressesTable] from the wallet. Handing an address out anywhere
/// pushes a wallet update, and a signing session that starts or ends changes
/// which change address is next, so the table re-reads on either.
class _WalletAddressesTable extends StatefulWidget {
  final WalletContext walletCtx;

  const _WalletAddressesTable({required this.walletCtx});

  @override
  State<_WalletAddressesTable> createState() => _WalletAddressesTableState();
}

class _WalletAddressesTableState extends State<_WalletAddressesTable> {
  WalletContext get walletCtx => widget.walletCtx;

  /// Made once: a new stream on each wallet update would replay the last
  /// signal and read the rows a second time.
  late final _reservationChanges = walletCtx.signingSessionSignals
      .map((_) => _reservations())
      .distinct();

  /// Copying a receive address hands it out, as Copy in Receive does. The
  /// unfinished backup comes up first, the copy marks the address shared so
  /// Receive offers a fresh one next, and the device checks it right after.
  /// A change address is only copied: the table has already warned.
  Future<void> _copy(BuildContext context, AddressRow row) async {
    if (row.isChange) {
      await copyToClipboard(row.address);
      return;
    }
    if (!await readyToReceive(context, walletCtx)) return;
    if (!await copyToClipboard(row.address)) return;
    await walletCtx.wallet.markAddressShared(row.index);
    if (context.mounted) _showInReceive(context, row, verify: true);
  }

  /// Receive hands its address out, so it waits on the backup too.
  Future<void> _openInReceive(
    BuildContext context,
    AddressRow row, {
    required bool verify,
  }) async {
    if (!await readyToReceive(context, walletCtx)) return;
    if (context.mounted) _showInReceive(context, row, verify: verify);
  }

  void _showInReceive(
    BuildContext context,
    AddressRow row, {
    required bool verify,
  }) {
    // Receive derives the receive keychain from an index, so a change row
    // never gets this far.
    if (row.isChange) return;
    final address = walletCtx.wallet.getAddressInfo(row.index);
    if (address == null) return;
    showAddressInReceive(context, walletCtx, address, verify: verify);
  }

  /// The transactions still being signed or broadcast. Their sessions hold
  /// change addresses, so the table re-reads when one starts or ends, not on
  /// every signature along the way.
  /// Sorted, since the same sessions can be listed in another order.
  String _reservations() => ([
    for (final unbroadcast in coord.unbroadcastedTxs(
      sWallet: walletCtx.superWallet,
      masterAppkey: walletCtx.masterAppkey,
    ))
      unbroadcast.tx.txid,
  ]..sort()).join(',');

  @override
  Widget build(BuildContext context) {
    final superWallet = walletCtx.superWallet;
    final masterAppkey = walletCtx.masterAppkey;
    return StreamBuilder<TxState>(
      stream: walletCtx.txStream,
      builder: (context, _) => StreamBuilder<String>(
        stream: _reservationChanges,
        builder: (context, _) => AddressesTable(
          rowsFor: (change) => superWallet.addressRows(
            coord: coord,
            masterAppkey: masterAppkey,
            change: change,
          ),
          scanAhead: superWallet.addressScanAhead(),
          onCopy: (row) => _copy(context, row),
          onVerify: (row) => _openInReceive(context, row, verify: true),
          onShowInReceive: (row) => _openInReceive(context, row, verify: false),
        ),
      ),
    );
  }
}

/// The wallet's name and balance beside its main actions.
class DesktopWalletHeader extends StatelessWidget {
  final String name;
  final Widget balance;
  final int outgoing;
  final VoidCallback onMore;

  const DesktopWalletHeader({
    super.key,
    required this.name,
    required this.balance,
    required this.outgoing,
    required this.onMore,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Padding(
      padding: const EdgeInsets.fromLTRB(24, 20, 16, 12),
      // The actions move under the balance when both don't fit on one line,
      // as with large text, so the balance keeps its size.
      child: Wrap(
        alignment: WrapAlignment.spaceBetween,
        crossAxisAlignment: WrapCrossAlignment.end,
        spacing: 16,
        runSpacing: 12,
        children: [
          Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            spacing: 4,
            children: [
              Text(
                name,
                style: theme.textTheme.titleMedium,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
              ),
              balance,
            ],
          ),
          DesktopWalletActions(outgoing: outgoing, onMore: onMore),
        ],
      ),
    );
  }
}

/// Receive, Send and More, labelled with their keys. Receive and Send run
/// the same intents as the menu bar and the keyboard.
class DesktopWalletActions extends StatelessWidget {
  /// Transactions still to sign or broadcast; Send continues those first.
  final int outgoing;
  final VoidCallback onMore;

  const DesktopWalletActions({
    super.key,
    required this.outgoing,
    required this.onMore,
  });

  @override
  Widget build(BuildContext context) {
    // A Wrap, so the buttons break onto a second line at large text.
    return Wrap(
      spacing: 8,
      runSpacing: 8,
      crossAxisAlignment: WrapCrossAlignment.center,
      children: [
        _IntentButton(
          icon: Icons.south_east,
          label: 'Receive',
          intent: const ReceiveIntent(),
        ),
        Badge.count(
          count: outgoing,
          isLabelVisible: outgoing > 0,
          child: _IntentButton(
            icon: Icons.north_east,
            label: outgoing > 0 ? 'Continue' : 'Send',
            intent: const SendIntent(),
          ),
        ),
        IconButton(
          onPressed: onMore,
          icon: const Icon(Icons.more_vert_rounded),
          tooltip: 'More actions',
        ),
      ],
    );
  }
}

class _IntentButton extends StatelessWidget {
  final IconData icon;
  final String label;
  final Intent intent;

  const _IntentButton({
    required this.icon,
    required this.label,
    required this.intent,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final key = shortcutFor(intent, defaultTargetPlatform);
    final keyLabel = key == null
        ? null
        : shortcutLabel(key, defaultTargetPlatform);
    return FilledButton.tonalIcon(
      onPressed: () => Actions.maybeInvoke(context, intent),
      icon: Icon(icon),
      label: Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 8,
        children: [
          Text(label),
          // A hint for the eye. Screen readers announce the label alone.
          if (keyLabel != null)
            ExcludeSemantics(
              child: Text(
                keyLabel,
                style: theme.textTheme.labelSmall?.copyWith(
                  color: theme.colorScheme.onSecondaryContainer.withValues(
                    alpha: 0.72,
                  ),
                ),
              ),
            ),
        ],
      ),
    );
  }
}

class DesktopBalance extends StatelessWidget {
  final Stream<TxState> txStream;

  const DesktopBalance({required this.txStream});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final settings = SettingsContext.of(context)!.settings;
    final pendingStyle = theme.textTheme.bodyMedium?.copyWith(
      color: theme.disabledColor,
    );
    return StreamBuilder<TxState>(
      stream: txStream,
      builder: (context, snapshot) {
        final txState = snapshot.data;
        final pending = txState?.untrustedPendingBalance ?? 0;
        // Scaled down rather than cut off when the header is too narrow for
        // the whole balance.
        return FittedBox(
          fit: BoxFit.scaleDown,
          alignment: AlignmentDirectional.centerStart,
          // Pending sits under the balance, as on phones, so the header
          // needs no more width for it.
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Tooltip(
                message: 'Hide or show the balance',
                child: InkWell(
                  borderRadius: const BorderRadius.all(Radius.circular(8)),
                  onTap: () => toggleHideBalance(settings),
                  child: SatoshiText(
                    value: txState?.balance ?? 0,
                    style: theme.textTheme.headlineMedium,
                    hideLeadingWhitespace: true,
                    align: TextAlign.start,
                  ),
                ),
              ),
              if (pending > 0)
                Tooltip(
                  message: 'This incoming bitcoin is not confirmed yet',
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Icon(
                        Icons.hourglass_top,
                        size: pendingStyle?.fontSize,
                        color: theme.disabledColor,
                      ),
                      SatoshiText(
                        value: pending,
                        showSign: true,
                        style: pendingStyle,
                        disabledColor: theme.colorScheme.outlineVariant,
                      ),
                    ],
                  ),
                ),
            ],
          ),
        );
      },
    );
  }
}

/// Feeds [TxTable] from the wallet: transactions still being signed or
/// broadcast on top, then the history.
class _WalletTxTable extends StatelessWidget {
  final WalletContext walletCtx;

  const _WalletTxTable({required this.walletCtx});

  @override
  Widget build(BuildContext context) {
    return StreamBuilder<TxState>(
      stream: walletCtx.txStream,
      builder: (context, txState) {
        if (!txState.hasData) {
          return const Center(child: CircularProgressIndicator());
        }
        return StreamBuilder<void>(
          stream: walletCtx.signingSessionSignals,
          builder: (context, _) => _table(context, txState.data!),
        );
      },
    );
  }

  Widget _table(BuildContext context, TxState txState) {
    final pending = [
      for (final unbroadcast in coord.unbroadcastedTxs(
        sWallet: walletCtx.superWallet,
        masterAppkey: walletCtx.masterAppkey,
      ))
        (unbroadcast, unbroadcast.tx),
    ];
    final rows = TxRows(
      unbroadcast: [
        for (final (unbroadcast, tx) in pending)
          (tx, unbroadcast.activeSession?.state()),
      ],
      history: txState.txs,
      balance: txState.balance,
    );

    void open(TxTableRow row) {
      final now = DateTime.now();
      for (final (unbroadcast, tx) in pending) {
        if (identical(tx, row.tx)) {
          showUnbroadcastedTxDetails(context, walletCtx, unbroadcast);
          return;
        }
      }
      showTxDetails(context, walletCtx, TxDetailsModel(tx: row.tx, now: now));
    }

    return TxTable(
      rows: rows,
      onOpen: open,
      onCopyTxid: (row) => copyToClipboard(row.txid),
      onExplore: (row) => explorerAction(context, txid: row.txid),
    );
  }
}
