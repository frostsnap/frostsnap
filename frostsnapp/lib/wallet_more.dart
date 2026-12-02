import 'package:flutter/material.dart';
import 'package:frostsnap/address.dart';
import 'package:frostsnap/backup_workflow.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/nostr_chat/channel_setup.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/psbt.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/sign_message.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_stranded_coins.dart';
import 'package:pretty_qr_code/pretty_qr_code.dart';

class WalletMore extends StatefulWidget {
  final ScrollController? scrollController;

  const WalletMore({super.key, this.scrollController});

  @override
  State<WalletMore> createState() => _WalletMoreState();
}

class _WalletMoreState extends State<WalletMore> {
  static const contentPadding = EdgeInsets.symmetric(horizontal: 16);
  static const tileShape = RoundedRectangleBorder(
    borderRadius: BorderRadius.vertical(
      top: Radius.circular(4),
      bottom: Radius.circular(4),
    ),
  );
  static const tileShapeTop = RoundedRectangleBorder(
    borderRadius: BorderRadius.vertical(
      top: Radius.circular(24),
      bottom: Radius.circular(4),
    ),
  );
  static const tileShapeEnd = RoundedRectangleBorder(
    borderRadius: BorderRadius.vertical(
      top: Radius.circular(4),
      bottom: Radius.circular(24),
    ),
  );
  static const tileShapeSingle = RoundedRectangleBorder(
    borderRadius: BorderRadius.all(Radius.circular(24)),
  );

  bool expandManage = true;

  @override
  Widget build(BuildContext context) {
    final walletCtx = WalletContext.of(context);
    return CustomScrollView(
      controller: widget.scrollController,
      shrinkWrap: true,
      physics: ClampingScrollPhysics(),
      slivers: [
        if (walletCtx != null)
          SliverToBoxAdapter(child: buildColumn(context, walletCtx)),
        SliverToBoxAdapter(child: SizedBox(height: 12)),
      ],
    );
  }

  Widget buildColumn(BuildContext context, WalletContext walletCtx) {
    final theme = Theme.of(context);
    final tileColor = theme.colorScheme.surfaceContainer;

    final superCtx = SuperWalletContext.of(context)!;
    final walletCtx = WalletContext.of(context)!;
    final frostKey = coord.getFrostKey(keyId: walletCtx.keyId);

    final isDeveloperMode =
        SettingsContext.of(context)?.settings.isInDeveloperMode() ?? false;

    final signColumn = StreamBuilder(
      stream: walletCtx.txStream,
      builder: (context, _) {
        final utxos = walletCtx.superWallet.utxoCount(
          masterAppkey: walletCtx.masterAppkey,
        );
        // One coin into one coin is a pure fee burn, so the action only exists past that.
        final showConsolidate = utxos > 1;
        return Padding(
          padding: const EdgeInsets.symmetric(horizontal: 16.0),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            spacing: 2,
            children: [
              ListTile(
                contentPadding: contentPadding,
                tileColor: tileColor,
                shape: showConsolidate || isDeveloperMode
                    ? tileShapeTop
                    : tileShapeSingle,
                title: Text('PSBT'),
                subtitle: Text('Sign a partially signed bitcoin transaction'),
                leading: Icon(Icons.edit_document),
                onTap: () async {
                  await MaybeFullscreenDialog.show(
                    context: context,
                    child: walletCtx.wrap(
                      LoadPsbtPage(wallet: walletCtx.wallet),
                    ),
                  );
                },
              ),
              if (showConsolidate)
                ListTile(
                  contentPadding: contentPadding,
                  tileColor: tileColor,
                  shape: isDeveloperMode ? tileShape : tileShapeEnd,
                  title: Text('Consolidate ($utxos)'),
                  subtitle: Text(
                    'Merge all coins into one — this links them together on-chain',
                  ),
                  leading: Icon(Icons.merge_rounded),
                  onTap: () => showBottomSheetOrDialog(
                    context,
                    title: Text('Consolidate'),
                    builder: (context, scrollController) => walletCtx.wrap(
                      ConsolidatePage(
                        scrollController: scrollController,
                        description:
                            'Merges all of this wallet\'s coins into one. This '
                            'links your coins together on-chain; everything '
                            'returns to this wallet, minus the fee.',
                        planner: (feerate) =>
                            walletCtx.superWallet.planConsolidate(
                              masterAppkey: walletCtx.masterAppkey,
                              outpoints: walletCtx.superWallet
                                  .allUnspentOutpoints(
                                    masterAppkey: walletCtx.masterAppkey,
                                    feerate: feerate,
                                  ),
                              feerate: feerate,
                            ),
                      ),
                    ),
                  ),
                ),
              if (isDeveloperMode)
                ListTile(
                  contentPadding: contentPadding,
                  tileColor: tileColor,
                  shape: tileShapeEnd,
                  title: Text('Message'),
                  subtitle: Text('Sign an arbitrary message'),
                  leading: Icon(Icons.edit_note),
                  onTap: frostKey == null
                      ? null
                      : () async {
                          await MaybeFullscreenDialog.show(
                            context: context,
                            child: walletCtx.wrap(
                              SignMessagePage(frostKey: frostKey),
                            ),
                          );
                        },
                ),
            ],
          ),
        );
      },
    );

    final manageColumn = Padding(
      padding: const EdgeInsets.symmetric(horizontal: 16),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        spacing: 2,
        children: [
          ListTile(
            contentPadding: contentPadding,
            tileColor: tileColor,
            shape: tileShapeTop,
            title: Text('Keys'),
            subtitle: Text('View wallet access structure and add devices'),
            leading: Icon(Icons.key_rounded),
            onTap: () async {
              await MaybeFullscreenDialog.show(
                context: context,
                child: KeyContext(
                  keyId: walletCtx.keyId,
                  child: KeysSettings(),
                ),
              );
            },
          ),
          ListTile(
            contentPadding: contentPadding,
            tileColor: tileColor,
            shape: tileShape,
            title: Text('Backup'),
            subtitle: Text('Physically backup wallet keys'),
            leading: Icon(Icons.shield),
            onTap: frostKey == null
                ? null
                : () async {
                    await MaybeFullscreenDialog.show(
                      context: context,
                      child: superCtx.tryWrapInWalletContext(
                        keyId: walletCtx.keyId,
                        child: BackupChecklist(
                          accessStructure: frostKey.accessStructures()[0],
                          showAppBar: true,
                        ),
                      ),
                    );
                  },
          ),
          if (frostKey != null)
            _SharedWalletTile(
              frostKey: frostKey,
              tileColor: tileColor,
              shape: tileShape,
              contentPadding: contentPadding,
            ),
          ListTile(
            contentPadding: contentPadding,
            tileColor: tileColor,
            shape: tileShape,
            title: Text('Check address'),
            subtitle: Text('Check if an address is part of this wallet'),
            leading: Icon(Icons.pin_drop),
            onTap: () async {
              await MaybeFullscreenDialog.show(
                context: context,
                child: walletCtx.wrap(CheckAddressPage()),
              );
            },
          ),
          ListTile(
            contentPadding: contentPadding,
            tileColor: tileColor,
            shape: tileShape,
            title: Text('Descriptor'),
            subtitle: Text('Show the wallet\'s miniscript descriptor'),
            leading: Icon(Icons.code),
            onTap: () => showExportWalletDialog(
              context,
              walletCtx.network.descriptorForKey(
                masterAppkey: walletCtx.wallet.masterAppkey,
              ),
            ),
          ),
          ListTile(
            contentPadding: contentPadding,
            tileColor: tileColor,
            shape: tileShapeEnd,
            title: Text('Delete wallet'),
            subtitle: Text('Delete this wallet from the app'),
            leading: Icon(Icons.delete),
            textColor: theme.colorScheme.error,
            iconColor: theme.colorScheme.error,
            onTap: () async {
              await MaybeFullscreenDialog.show(
                context: context,
                child: walletCtx.wrap(DeleteWalletPage()),
              );
            },
          ),
        ],
      ),
    );

    final column = Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        makeTitle(context, title: Text('Sign')),
        signColumn,
        makeTitle(context, title: Text('Manage wallet')),
        manageColumn,
        SizedBox(height: 8),
      ],
    );
    return AnimatedSize(
      duration: Durations.short4,
      curve: Curves.easeInOutCubicEmphasized,
      alignment: AlignmentGeometry.topCenter,
      child: column,
    );
  }

  Widget makeTitle(
    BuildContext context, {
    Widget? title,
    Widget? trailing,
    Function()? onTap,
  }) {
    final theme = Theme.of(context);
    return ListTile(
      contentPadding: contentPadding,
      title: title,
      titleTextStyle: TextStyle(
        color: theme.colorScheme.secondary,
        fontWeight: FontWeight.w600,
        inherit: false,
      ),
      trailing: trailing,
      onTap: onTap,
    );
  }
}

/// Local-mode promotion entry on the More sheet. Hidden when the wallet
/// is already in shared mode.
class _SharedWalletTile extends StatelessWidget {
  const _SharedWalletTile({
    required this.frostKey,
    required this.tileColor,
    required this.shape,
    required this.contentPadding,
  });

  final FrostKey frostKey;
  final Color tileColor;
  final ShapeBorder shape;
  final EdgeInsetsGeometry contentPadding;

  @override
  Widget build(BuildContext context) {
    final devMode =
        SettingsContext.of(context)?.settings.isInDeveloperMode() ?? false;
    if (!devMode) return const SizedBox.shrink();
    final nostr = NostrContext.maybeOf(context);
    if (nostr == null) return const SizedBox.shrink();
    final asRef = frostKey.accessStructures()[0].accessStructureRef();
    if (nostr.isCoordinationUiEnabled(asRef)) {
      return const SizedBox.shrink();
    }
    return ListTile(
      contentPadding: contentPadding,
      tileColor: tileColor,
      shape: shape,
      title: const Text('Shared wallet'),
      subtitle: const Text('Co-sign remotely with other key holders'),
      leading: const Icon(Icons.groups_rounded),
      onTap: () async {
        final enabled = await enableSharedWallet(context, frostKey);
        if (!enabled || !context.mounted) return;
        Navigator.pop(context);
      },
    );
  }
}

void showExportWalletDialog(BuildContext context, String descriptor) async {
  final theme = Theme.of(context).copyWith(
    colorScheme: ColorScheme.fromSeed(
      brightness: Brightness.light,
      seedColor: seedColor,
    ),
  );

  final qrCode = QrCode(8, QrErrorCorrectLevel.L);
  qrCode.addData(descriptor);
  final qr = PrettyQrView(qrImage: QrImage(qrCode));

  final descriptorButton = CopyTapTarget(
    data: descriptor,
    builder: (ctx, onCopy, checked) => TextButton.icon(
      onPressed: onCopy,
      icon: CopyIcon(checked: checked),
      label: Text(
        descriptor,
        style: TextStyle(
          fontFamily: monospaceTextStyle.fontFamily,
          color: theme.colorScheme.onSurface,
        ),
      ),
      style: TextButton.styleFrom(alignment: Alignment.centerLeft),
    ),
  );

  final doneButton = FilledButton(
    onPressed: () => Navigator.popUntil(context, (r) => r.isFirst),
    child: Text('Done'),
  );

  await showDialog(
    context: context,
    barrierDismissible: true,
    builder: (BuildContext context) {
      return Theme(
        data: theme,
        child: Dialog(
          child: ConstrainedBox(
            constraints: BoxConstraints(maxWidth: 600),
            child: Padding(
              padding: EdgeInsets.all(16),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                spacing: 16,
                children: [
                  Flexible(
                    child: Center(
                      child: AspectRatio(aspectRatio: 1, child: qr),
                    ),
                  ),
                  Flexible(
                    child: SingleChildScrollView(child: descriptorButton),
                  ),
                  doneButton,
                ],
              ),
            ),
          ),
        ),
      );
    },
  );
}
