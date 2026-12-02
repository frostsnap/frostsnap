import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/desktop/app_commands.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_list_controller.dart';
import 'package:frostsnap/wallet_more.dart';

/// The app commands on the home screen, each running the flow the mobile
/// layout opens for it. Wallet commands act on the selected wallet and are
/// unavailable without one.
AppCommands homeCommands(
  BuildContext context,
  WalletListController wallets, {
  required bool balanceHidden,
}) {
  final settings = SettingsContext.of(context)!.settings;
  final walletCtx = switch (wallets.selected) {
    WalletItemKey item => SuperWalletContext.of(
      context,
    )!.walletContext(item.frostKey.keyId()),
    _ => null,
  };

  return AppCommands(
    // The drawer's "Create or restore" destination offers both.
    newWallet: () => wallets.selectedIndex = null,
    openSettings: () => openSettings(context),
    toggleHideBalance: () => toggleHideBalance(settings),
    balanceHidden: balanceHidden,
    openPsbt: walletCtx == null ? null : () => showLoadPsbt(context, walletCtx),
    send: walletCtx == null
        ? null
        : () => showPickOutgoingTxDialog(context, walletCtx),
    receive: walletCtx == null ? null : () => showReceive(context, walletCtx),
  );
}
