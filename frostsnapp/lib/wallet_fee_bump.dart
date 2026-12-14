import 'dart:async';

import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/device_action.dart';
import 'package:frostsnap/device_selector.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api/fee_bump.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_fee_bump_summary.dart';
import 'package:frostsnap/wallet_send_feerate_picker.dart';
import 'package:frostsnap/wallet_tx_details.dart';

/// The bumps transaction details can offer. Which of them a transaction allows is the wallet's
/// call (`feeBumpOptions`), and each is planned by its own call into the wallet.
enum FeeBump {
  increaseFee(
    title: 'Increase fee',
    icon: Icons.trending_up_rounded,
    description:
        'Replaces this transaction with one that pays the same recipients '
        'and a higher fee. Only one of the two can confirm.',
    feeLabel: 'New fee',
    changeLabel: 'Change',
  ),
  cancel(
    title: 'Cancel transaction',
    icon: Icons.cancel_schedule_send_rounded,
    description:
        'Replaces this transaction with one that sends its coins back to '
        'this wallet and pays a higher fee. The payment is canceled only if '
        'the replacement confirms before the original.',
    feeLabel: 'New fee',
    changeLabel: 'Returning to this wallet',
  ),
  cpfp(
    title: 'Speed up',
    icon: Icons.fast_forward_rounded,
    description:
        'Spends this wallet\'s coin from the transaction with a fee high '
        'enough to pay for both. Miners take the two together.',
    feeLabel: 'Added fee',
    changeLabel: 'Returning to this wallet',
  );

  const FeeBump({
    required this.title,
    required this.icon,
    required this.description,
    required this.feeLabel,
    required this.changeLabel,
  });

  final String title;
  final IconData icon;
  final String description;
  final String feeLabel;
  final String changeLabel;

  bool offeredBy(FeeBumpOptions options) => switch (this) {
    FeeBump.increaseFee => options.increaseFee,
    FeeBump.cancel => options.cancel,
    FeeBump.cpfp => options.cpfp,
  };

  /// Increase fee looks `txid` up among the PSBTs in `psbtManager`, since another program's
  /// PSBT can pay this wallet's change address on purpose.
  FeeBumpPlan plan(
    WalletContext walletCtx, {
    required String txid,
    required double feerate,
    required int? maxInputs,
    required PsbtManager psbtManager,
  }) => switch (this) {
    FeeBump.increaseFee => walletCtx.superWallet.planIncreaseFee(
      masterAppkey: walletCtx.masterAppkey,
      txid: txid,
      feerate: feerate,
      maxInputs: maxInputs,
      psbtManager: psbtManager,
    ),
    FeeBump.cancel => walletCtx.superWallet.planCancel(
      masterAppkey: walletCtx.masterAppkey,
      txid: txid,
      feerate: feerate,
      maxInputs: maxInputs,
    ),
    FeeBump.cpfp => walletCtx.superWallet.planCpfp(
      masterAppkey: walletCtx.masterAppkey,
      txid: txid,
      feerate: feerate,
      maxInputs: maxInputs,
    ),
  };
}

/// One chip per bump the wallet allows on `txid`, for the transaction details actions row.
List<Widget> feeBumpChips(
  BuildContext context, {
  required String txid,
  required FeeBumpOptions options,
}) => [
  for (final bump in FeeBump.values)
    if (bump.offeredBy(options))
      ActionChip(
        avatar: Icon(bump.icon),
        label: Text(bump.title),
        onPressed: () => showFeeBump(context, txid: txid, bump: bump),
      ),
];

/// Plans and signs `bump` on `txid`. Once signing starts, the details of the transaction being
/// signed take the place of the details `context` belongs to, since it supersedes them.
Future<void> showFeeBump(
  BuildContext context, {
  required String txid,
  required FeeBump bump,
}) async {
  final walletCtx = WalletContext.of(context)!;
  final fsCtx = FrostsnapContext.of(context)!;
  final signing = await showBottomSheetOrDialog<StartSigning>(
    context,
    title: Text(bump.title),
    builder: (context, scrollController) => walletCtx.wrap(
      FeeBumpPage(scrollController: scrollController, txid: txid, bump: bump),
    ),
  );
  if (signing == null || !context.mounted) return;
  // Closing the details can take their context with them at once, when another route still sits
  // above, so the signing page opens from the navigator's own context, which outlives both.
  final navigator = Navigator.of(context);
  closeOwnRoute(context);
  await showBottomSheetOrDialog(
    navigator.context,
    title: Text('Transaction Details'),
    builder: (context, scrollController) => walletCtx.wrap(
      TxDetailsPage(
        scrollController: scrollController,
        txStates: walletCtx.txStream,
        txDetails: TxDetailsModel(
          tx: signing.unsignedTx.details(),
          now: DateTime.now(),
        ),
        psbtMan: fsCtx.psbtManager,
        signingParams: signing,
      ),
    ),
  );
}

/// Picks the feerate for a bump and the devices to sign it. The feerate is the only choice, so
/// this is the consolidation page's shape: the picker, what the bump pays, then the signers. It
/// closes with what to sign once the wallet commits the plan.
class FeeBumpPage extends StatefulWidget {
  final ScrollController? scrollController;
  final String txid;
  final FeeBump bump;

  const FeeBumpPage({
    super.key,
    this.scrollController,
    required this.txid,
    required this.bump,
  });

  @override
  State<FeeBumpPage> createState() => _FeeBumpPageState();
}

class _FeeBumpPageState extends State<FeeBumpPage> {
  /// Borrowed to hold the feerate the send flow's picker sets.
  BuildTxState? state;
  StreamSubscription<void>? stateSub;
  late final SignerSelection selection;
  FeeBumpPlan? plan;
  FeeBumpPlanError? planError;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (state != null) return;
    final walletCtx = WalletContext.of(context)!;
    final built = walletCtx.superWallet.buildTx(
      coord: coord,
      masterAppkey: walletCtx.masterAppkey,
    )!;
    final accessStructure = built.accessStructures().first;
    built.setAccessId(accessId: accessStructure.accessStructureId());
    selection = coord.signerSelection(accessStructure: accessStructure);
    if (built.confirmationEstimates() == null) {
      built.refreshConfirmationEstimates();
    }
    state = built;
    stateSub = built.changes().watch().listen(
      (_) => mounted ? setState(() {}) : null,
    );
    WidgetsBinding.instance.addPostFrameCallback((_) => _plan());
  }

  @override
  void dispose() {
    stateSub?.cancel();
    // The picker borrows the state and can outlive the page, so it hands the state back to be
    // disposed when it closes.
    if (!picking) state?.dispose();
    super.dispose();
  }

  /// Whether the feerate picker is open on [state].
  bool picking = false;

  Future<void> _plan({bool repick = false}) async {
    if (!mounted) return;
    final walletCtx = WalletContext.of(context)!;
    final state = this.state!;
    if (repick || state.feerate() == null) {
      picking = true;
      final picked = await showDialog<ConfirmationTarget>(
        context: context,
        builder: (context) => BackdropFilter(
          filter: blurFilter,
          child: FeeRatePickerDialog(walletContext: walletCtx, state: state),
        ),
      );
      picking = false;
      // A page closed under its picker left the state to the picker, which is done with it.
      if (!mounted) {
        state.dispose();
        return;
      }
      if (picked == null) {
        // Dismissing the first pick leaves the bump, even if estimates arrived meanwhile and
        // set a rate nobody chose. Dismissing a later one keeps the plan already shown.
        if (plan == null && planError == null) closeOwnRoute(context);
        return;
      }
    }
    final feerate = state.feerate();
    if (feerate == null) {
      closeOwnRoute(context);
      return;
    }
    try {
      final plan = widget.bump.plan(
        walletCtx,
        txid: widget.txid,
        feerate: feerate,
        maxInputs: selection.maxSignableInputs(),
        psbtManager: FrostsnapContext.of(context)!.psbtManager,
      );
      selection.requireNonces(nonces: plan.inputCount());
      setState(() {
        this.plan = plan;
        planError = null;
      });
    } on FeeBumpPlanError catch (e) {
      setState(() {
        plan = null;
        planError = e;
      });
    }
  }

  void _sign() {
    final walletCtx = WalletContext.of(context)!;
    final UnsignedTx unsignedTx;
    try {
      unsignedTx = walletCtx.superWallet.commitFeeBump(
        coord: coord,
        plan: plan!,
      );
    } catch (e) {
      // The transaction confirmed or changed while this page was open. Replan, and the wallet
      // says what is possible now.
      showErrorSnackbar(
        context,
        'Wallet changed while building: ${displayExceptionMessage(e)}',
      );
      _plan();
      return;
    }
    final access = walletCtx.wallet.frostKey()!.accessStructures()[0];
    closeOwnRoute(
      context,
      StartSigning(
        accessStructureRef: access.accessStructureRef(),
        unsignedTx: unsignedTx,
        devices: selection.selected(),
        superWallet: walletCtx.superWallet,
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final plan = this.plan;
    if (state == null || (plan == null && planError == null)) {
      return SizedBox(
        height: 180,
        child: Center(child: CircularProgressIndicator()),
      );
    }
    final signers = Card.outlined(
      color: Theme.of(context).colorScheme.surfaceContainerHigh,
      shape: cardShape(context),
      margin: EdgeInsets.zero,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.end,
        children: [
          DeviceSelectorList(
            selection: selection,
            title: 'Select Signers',
            trailing: '${selection.threshold()} required',
          ),
          Padding(
            padding: const EdgeInsets.all(12.0),
            child: SignerSelectionBuilder(
              selection: selection,
              builder: (context) => FilledButton(
                onPressed: selection.remaining() == 0 ? _sign : null,
                child: Text(
                  selection.remaining() > 0
                      ? 'Select ${selection.remaining()} more'
                      : 'Sign transaction',
                ),
              ),
            ),
          ),
        ],
      ),
    );
    return SingleChildScrollView(
      controller: widget.scrollController,
      padding: EdgeInsets.fromLTRB(16, 8, 16, 16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        spacing: 12,
        children: [
          FeeBumpSummary(
            bump: widget.bump,
            plan: plan,
            error: planError,
            onRepick: () => _plan(repick: true),
          ),
          if (plan != null) signers,
        ],
      ),
    );
  }
}
