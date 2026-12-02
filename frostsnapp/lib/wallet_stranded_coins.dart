import 'package:frostsnap/device_selector.dart';
import 'dart:async';
import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/label_field.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_send_feerate_picker.dart';
import 'package:frostsnap/wallet_tx_details.dart';

/// The feerate the nudge judges a coin's rescue against. Nothing is spent at this rate — it is the
/// bar for mentioning a coin at all, chosen so we only raise the alarm about a coin whose rescue
/// would pay for itself at an ordinary feerate. What a rescue actually moves is decided at the rate
/// the user picks in the fee picker, which can be higher or lower than this.
const nudgeFeerate = 10.0;

/// Nudges the user to consolidate coins sitting past the recovery gap.
///
/// A standard restore crawls addresses and stalls at the first unused stretch wider than its
/// gap limit, so a coin past such a stretch would be missed. Any outgoing transaction whose coins
/// the wallet chooses consolidates those coins automatically (`plan_send` force-selects them);
/// this banner exists so the user knows one is worth making.
class StrandedCoinsBanner extends StatefulWidget {
  const StrandedCoinsBanner({super.key});

  @override
  State<StrandedCoinsBanner> createState() => _StrandedCoinsBannerState();
}

class _StrandedCoinsBannerState extends State<StrandedCoinsBanner> {
  Stream<TxState>? _source;
  Stream<(int, int)>? _stranded;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    final walletCtx = WalletContext.of(context)!;
    // Derived here rather than in build, where asyncMap would open a fresh subscription on every
    // rebuild. Keyed on the source's identity so selecting another wallet re-derives: the streams
    // are cached per key, so a different wallet is a different stream.
    if (_source != walletCtx.txStream) {
      _source = walletCtx.txStream;
      _stranded = _source!.asyncMap(
        (_) => walletCtx.superWallet.gapStrandedValue(
          masterAppkey: walletCtx.masterAppkey,
          feerate: nudgeFeerate,
        ),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final walletCtx = WalletContext.of(context)!;

    return StreamBuilder<(int, int)>(
      stream: _stranded,
      builder: (context, snapshot) {
        // The last figures stay up while the next scan runs — StreamBuilder holds the previous
        // event, so recomputing never blinks the banner out and back. Not-yet-known reads as
        // nothing to say, which is a state this banner already has and animates into.
        final (count, sats) = snapshot.data ?? (0, 0);

        final card = count == 0
            ? SizedBox(width: double.infinity)
            : Card(
                margin: EdgeInsets.symmetric(horizontal: 16, vertical: 4),
                shape: cardShape(context),
                color: tintSurfaceContainer(context, tint: cautionColor),
                clipBehavior: Clip.hardEdge,
                child: ListTile(
                  onTap: () => showBottomSheetOrDialog(
                    context,
                    title: Text('Consolidate'),
                    builder: (context, scrollController) => walletCtx.wrap(
                      ConsolidatePage(
                        scrollController: scrollController,
                        planner: (feerate, maxInputs) =>
                            walletCtx.superWallet.planConsolidateStranded(
                              masterAppkey: walletCtx.masterAppkey,
                              feerate: feerate,
                              maxInputs: maxInputs,
                            ),
                      ),
                    ),
                  ),
                  leading: Icon(Icons.merge_rounded, color: cautionColor),
                  trailing: Icon(Icons.chevron_right),
                  title: Text(
                    count == 1
                        ? 'A coin could be missed by a future restore'
                        : '$count coins could be missed by a future restore',
                  ),
                  subtitle: Row(
                    children: [
                      Expanded(
                        child: Text(
                          'Consolidate now, or your next payment consolidates automatically unless you choose its coins',
                          style: theme.textTheme.bodySmall?.copyWith(
                            color: theme.colorScheme.onSurfaceVariant,
                          ),
                        ),
                      ),
                      SatoshiText(
                        value: sats,
                        style: theme.textTheme.bodySmall?.copyWith(
                          color: theme.colorScheme.onSurfaceVariant,
                        ),
                      ),
                    ],
                  ),
                ),
              );

        return AnimatedSize(
          duration: Durations.medium4,
          curve: Curves.easeInOutCubicEmphasized,
          alignment: Alignment.topCenter,
          child: card,
        );
      },
    );
  }
}

/// Reviews and signs a consolidation: a fixed set of the wallet's own coins in, one change
/// output back. The only degree of freedom is the feerate, so this is the send flow's signer
/// step with a consolidation summary above it — deliberately the same surface, since it is the
/// same act. The destination is not shown: it is change, allocated at commit like all change,
/// and does not exist until then.
class ConsolidatePage extends StatefulWidget {
  final ScrollController? scrollController;

  /// Builds the plan for a feerate, using at most `maxInputs` coins when given. The page doesn't
  /// know how the input set was chosen, so a whole-wallet consolidation reuses it with a different
  /// planner.
  final SendPlan Function(double feerate, int? maxInputs) planner;

  /// An optional line above the summary, for entry points that need to say something the rows
  /// cannot (whole-wallet consolidation links every coin on-chain).
  final String? description;

  const ConsolidatePage({
    super.key,
    this.scrollController,
    required this.planner,
    this.description,
  });

  /// [anyFrozen] is whether the wallet holds frozen coins, which the merge leaves where they are.
  static Future<void> showWholeWallet(
    BuildContext context, {
    bool anyFrozen = false,
  }) {
    final walletCtx = WalletContext.of(context)!;
    return showBottomSheetOrDialog(
      context,
      title: Text('Consolidate'),
      builder: (context, scrollController) => walletCtx.wrap(
        ConsolidatePage(
          scrollController: scrollController,
          description:
              'Merges this wallet\'s coins into one. This links them together '
              'on-chain; what is merged returns to this wallet, minus the fee.'
              '${anyFrozen ? ' Frozen coins stay out of the merge.' : ''}',
          planner: (feerate, maxInputs) =>
              walletCtx.superWallet.planConsolidateWallet(
                masterAppkey: walletCtx.masterAppkey,
                feerate: feerate,
                maxInputs: maxInputs,
              ),
        ),
      ),
    );
  }

  @override
  State<ConsolidatePage> createState() => _ConsolidatePageState();
}

class _ConsolidatePageState extends State<ConsolidatePage> {
  /// Borrowed to hold the feerate the send flow's picker sets.
  BuildTxState? state;
  StreamSubscription<void>? stateSub;
  SendPlan? plan;

  /// What the plan would be with plentiful nonces: what a capped [plan] falls short of.
  SendPlan? uncappedPlan;
  ConsolidatePlanError? planError;
  bool estimateRunning = false;
  late final ScrollController scrollController;
  late final SignerSelection selection;

  /// The consolidation's label. A consolidation is a send, and signing waits for a label the
  /// same as for any other send.
  final labelController = TextEditingController();
  bool get hasLabel => hasVisibleText(labelController.text);

  @override
  void initState() {
    super.initState();
    scrollController = widget.scrollController ?? ScrollController();
  }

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
    setState(() => state = built);
    stateSub = built.changes().watch().listen(
      (_) => mounted ? setState(() {}) : null,
    );
    WidgetsBinding.instance.addPostFrameCallback((_) => _plan());
  }

  @override
  void dispose() {
    stateSub?.cancel();
    state?.dispose();
    labelController.dispose();
    if (widget.scrollController == null) scrollController.dispose();
    super.dispose();
  }

  Future<void> _plan({bool repick = false}) async {
    final walletCtx = WalletContext.of(context)!;
    final state = this.state!;
    // Nothing can be signed at a cap of 0, at any feerate, so there is nothing to plan.
    if (selection.maxSignableInputs() == 0) {
      setState(() {
        plan = null;
        uncappedPlan = null;
        planError = null;
      });
      return;
    }
    if (repick || state.feerate() == null) {
      await showDialog<ConfirmationTarget>(
        context: context,
        builder: (context) => BackdropFilter(
          filter: blurFilter,
          child: FeeRatePickerDialog(walletContext: walletCtx, state: state),
        ),
      );
    }
    final feerate = state.feerate();
    if (feerate == null) {
      if (mounted) Navigator.pop(context);
      return;
    }
    if (!mounted) return;
    final SendPlan capped;
    try {
      capped = widget.planner(feerate, selection.maxSignableInputs());
    } on ConsolidatePlanError catch (e) {
      // Drop the dead plan with it. The summary renders above the error, so its fee and change
      // would sit beside the feerate chip showing the rate that just failed.
      setState(() {
        plan = null;
        uncappedPlan = null;
        planError = e;
      });
      return;
    }
    selection.requireNonces(nonces: capped.inputCount());
    final uncapped = _planUncapped(feerate);
    setState(() {
      plan = capped;
      uncappedPlan = uncapped;
      planError = null;
    });
  }

  /// Null when it can't be planned: it is only a comparison, and without a cap the planner can
  /// refuse for a reason the cap overrides, so its refusal must never stand in for the capped
  /// plan's.
  SendPlan? _planUncapped(double feerate) {
    try {
      return widget.planner(feerate, null);
    } on ConsolidatePlanError {
      return null;
    }
  }

  Future<void> _sign(BuildContext context) async {
    final walletCtx = WalletContext.of(context)!;
    final fsCtx = FrostsnapContext.of(context)!;
    final UnsignedTx unsignedTx;
    try {
      unsignedTx = walletCtx.superWallet.commitSend(
        coord: coord,
        plan: plan!,
        label: labelController.text.trim(),
      );
    } catch (e) {
      // A planned input was spent while this page was open: the plan is dead. Replan — the
      // input set is recomputed, not chosen.
      showErrorSnackbar(context, 'Wallet changed while building: $e');
      await _plan();
      return;
    }

    final access = walletCtx.wallet.frostKey()!.accessStructures()[0];
    final tx = unsignedTx.details();
    final txDetails = TxDetailsModel(tx: tx, now: DateTime.now());
    if (!context.mounted) return;
    Navigator.pop(context);
    await showBottomSheetOrDialog(
      context,
      title: Text('Transaction Details'),
      builder: (context, scrollController) => walletCtx.wrap(
        TxDetailsPage(
          scrollController: scrollController,
          txStates: walletCtx.txStream,
          txDetails: txDetails,
          psbtMan: fsCtx.psbtManager,
          signingParams: StartSigning(
            accessStructureRef: access.accessStructureRef(),
            unsignedTx: unsignedTx,
            devices: selection.selected(),
            superWallet: walletCtx.superWallet,
          ),
        ),
      ),
    );
  }

  Future<void> refreshConfirmationEstimates() async {
    if (!mounted || estimateRunning) return;
    setState(() => estimateRunning = true);
    await state!.refreshConfirmationEstimates();
    if (mounted) setState(() => estimateRunning = false);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final state = this.state;
    final plan = this.plan;
    final planError = this.planError;
    final cardColor = theme.colorScheme.surfaceContainerHigh;

    final noSignableInputs = selection.maxSignableInputs() == 0;
    final feerateMatters =
        !noSignableInputs && (planError?.rateDependent ?? true);
    if (state == null ||
        (!noSignableInputs && plan == null && planError == null)) {
      return SizedBox(
        height: 180,
        child: Center(child: CircularProgressIndicator()),
      );
    }

    final confirmationBlocks = state.confirmationBlocksOfFeerate();
    final feerate = state.feerate();

    // The same control the send flow changes its feerate with, in the same place: on a
    // consolidation it is the only input, so it stays live rather than locking at the signer
    // step, and each change replans for free.
    final etaInputCard = TextButton.icon(
      onPressed: () => _plan(repick: true),
      icon: Stack(
        alignment: AlignmentDirectional.bottomCenter,
        children: [
          Icon(Icons.speed_rounded),
          if (estimateRunning)
            SizedBox(
              height: 2.0,
              width: 12.0,
              child: LinearProgressIndicator(),
            ),
        ],
      ),
      label: Row(
        mainAxisAlignment: MainAxisAlignment.spaceBetween,
        children: [
          Flexible(
            child: Text.rich(
              confirmationBlocks != null
                  ? TextSpan(
                      children: [
                        TextSpan(text: 'Confirms in '),
                        TextSpan(
                          text: '~${confirmationBlocks * 10} min',
                          style: TextStyle(fontWeight: FontWeight.bold),
                        ),
                      ],
                    )
                  : TextSpan(text: 'Feerate'),
            ),
          ),
          if (feerate != null)
            Flexible(child: Text('${feerate.toStringAsFixed(1)} sat/vB')),
        ],
      ),
    );

    final Widget body;
    if (planError != null) {
      body = Card.outlined(
        color: cardColor,
        shape: cardShape(context),
        margin: EdgeInsets.all(0.0),
        child: Padding(
          padding: EdgeInsets.all(16.0),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Text(
                'Couldn\'t build the consolidation: ${planError.message}',
                style: theme.textTheme.bodyMedium,
              ),
              if (planError.rateDependent) ...[
                SizedBox(height: 16),
                FilledButton(
                  onPressed: () => _plan(repick: true),
                  child: Text('Try a different feerate'),
                ),
              ],
            ],
          ),
        ),
      );
    } else {
      body = Card.outlined(
        color: cardColor,
        shape: cardShape(context),
        margin: EdgeInsets.all(0.0),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.end,
          children: [
            DeviceSelectorList(
              selection: selection,
              title: 'Select Signers',
              trailing: '${selection.threshold()} required',
            ),
            Padding(
              padding: const EdgeInsets.fromLTRB(12.0, 12.0, 12.0, 0.0),
              child: LabelField(
                controller: labelController,
                onChanged: (_) => setState(() {}),
              ),
            ),
            Padding(
              padding: const EdgeInsets.all(12.0),
              child: SignerSelectionBuilder(
                selection: selection,
                builder: (context) => FilledButton(
                  onPressed:
                      plan != null && selection.remaining() == 0 && hasLabel
                      ? () => _sign(context)
                      : null,
                  child: Text(
                    plan == null
                        ? 'Devices can\'t sign right now'
                        : selection.remaining() > 0
                        ? 'Select ${selection.remaining()} more'
                        : 'Sign transaction',
                  ),
                ),
              ),
            ),
          ],
        ),
      );
    }

    final description = widget.description;
    final coins = plan?.inputCount() ?? 0;
    final totalCoins = uncappedPlan?.inputCount() ?? 0;
    final capped = coins < totalCoins;
    final nonceLimitWarning = NonceLimitWarning(
      action: NonceLimitedAction.consolidate,
      maxInputs: selection.maxSignableInputs(),
      spendable: plan?.inputTotal() ?? 0,
      total: uncappedPlan?.inputTotal(),
    );
    final summary = Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (description != null)
          Padding(
            padding: EdgeInsets.fromLTRB(16, 8, 16, 0),
            child: Text(
              description,
              style: theme.textTheme.bodyMedium?.copyWith(
                color: theme.colorScheme.onSurfaceVariant,
              ),
            ),
          ),
        if (plan == null && noSignableInputs)
          ListTile(
            leading: summaryRowLabel(context, 'No coins can be merged'),
            trailing: nonceLimitWarning,
          ),
        if (plan != null) ...[
          ListTile(
            onTap: () => _plan(repick: true),
            leading: summaryRowLabel(
              context,
              capped
                  ? 'Merging $coins of $totalCoins coins'
                  : 'Consolidating $coins coin${coins == 1 ? '' : 's'}',
            ),
            title: SatoshiText(value: plan.inputTotal()),
            trailing: capped ? nonceLimitWarning : null,
          ),
          ListTile(
            onTap: () => _plan(repick: true),
            leading: Row(
              mainAxisSize: MainAxisSize.min,
              mainAxisAlignment: MainAxisAlignment.center,
              crossAxisAlignment: CrossAxisAlignment.center,
              spacing: 4.0,
              children: [
                summaryRowLabel(context, 'Fee'),
                Flexible(
                  child: summaryRowChip(
                    context,
                    '${feerate?.toStringAsFixed(1) ?? '~'} sat/vB',
                  ),
                ),
              ],
            ),
            title: SatoshiText(
              value: plan.fee(),
              style: TextStyle(color: theme.colorScheme.secondary),
            ),
          ),
          ListTile(
            onTap: () => _plan(repick: true),
            leading: summaryRowLabel(context, 'Returning to this wallet'),
            title: SatoshiText(value: plan.changeValue()),
          ),
          SizedBox(height: 24.0),
        ],
      ],
    );

    // On a phone the page is a bottom sheet, which the keyboard would cover. The padding keeps
    // the Label field and Sign above the keyboard. A dialog takes the keyboard out of the insets
    // itself, so there the padding is zero.
    return Padding(
      padding: EdgeInsets.only(bottom: MediaQuery.viewInsetsOf(context).bottom),
      child: CustomScrollView(
        controller: scrollController,
        reverse: true,
        shrinkWrap: true,
        slivers: [
          SliverSafeArea(
            sliver: SliverToBoxAdapter(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  summary,
                  Padding(
                    padding: EdgeInsets.fromLTRB(16.0, 0.0, 16.0, 8.0),
                    child: Column(
                      children: [
                        if (feerateMatters)
                          Padding(
                            padding: EdgeInsets.symmetric(vertical: 12.0),
                            child: etaInputCard,
                          ),
                        body,
                      ],
                    ),
                  ),
                ],
              ),
            ),
          ),
        ],
      ),
    );
  }
}
