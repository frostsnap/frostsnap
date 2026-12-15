import 'dart:async';

import 'package:frostsnap/device_selector.dart';
import 'package:frostsnap/camera/camera.dart';
import 'package:frostsnap/contexts.dart';
import 'package:flutter/services.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:frostsnap/wallet_send_feerate_picker.dart';
import 'package:frostsnap/wallet_tx_details.dart';

enum SendPageIndex { recipient, amount, signers }

class WalletSendPage extends StatefulWidget {
  final SuperWallet superWallet;
  final MasterAppkey masterAppkey;
  final double initialFeerate;
  final ScrollController? scrollController;
  const WalletSendPage({
    super.key,
    required this.superWallet,
    required this.masterAppkey,
    this.initialFeerate = 3.0,
    this.scrollController,
  });

  BuildTxState buildTx() {
    final state = superWallet.buildTx(coord: coord, masterAppkey: masterAppkey);
    // This can only fail if the wallet does not have a frost key - in which case, we shouldn't even
    // be sending from this wallet!
    return state!;
  }

  @override
  State<WalletSendPage> createState() => _WalletSendPageState();
}

class _WalletSendPageState extends State<WalletSendPage> {
  static const sectionPadding = EdgeInsets.fromLTRB(16.0, 0.0, 16.0, 8.0);

  late final StreamSubscription<void> _changesSub;

  late final ScrollController scrollController;
  late final BuildTxState state;
  late final SignerSelection selection;

  /// The coin selection confirming the amount produced. Reserves nothing; committing it (the
  /// "Sign transaction" tap) is what allocates the change address.
  SendPlan? plan;

  late final AddressInputController addrController;
  String? addrError;

  late final AmountInputController amountController;

  var pageIndex = SendPageIndex.recipient;
  bool estimateRunning = false;

  @override
  void initState() {
    super.initState();

    scrollController = widget.scrollController ?? ScrollController();

    state = widget.buildTx();

    // We only support one access structure for now.
    final accessStructure = state.accessStructures().first;
    state.setAccessId(accessId: accessStructure.accessStructureId());
    selection = coord.signerSelection(accessStructure: accessStructure);
    if (state.confirmationEstimates() == null)
      state.refreshConfirmationEstimates();

    _changesSub = state.changes().watch().listen(
      (_) => mounted ? setState(() {}) : null,
    );

    addrController = AddressInputController(state);
    addrController.controller.addListener(_onRecipientTextChanged);
    amountController = AmountInputController(state: state);
  }

  // The page doesn't otherwise rebuild while typing — the TextField repaints
  // itself and AddressInputController only notifies on error changes — so the
  // pill's visibility needs this poke.
  void _onRecipientTextChanged() {
    if (mounted) setState(() {});
  }

  /// Derived, not stored, from whichever recipient is on screen: the raw field
  /// text while editing (a stale submitted recipient must not keep the pill
  /// alive), the submitted recipient after advancing (a BIP21 paste's parsed
  /// address rather than its URI text). Null when the recipient is not ours.
  String? get ownedRecipientLabel {
    final submitted = pageIndex.index > SendPageIndex.recipient.index
        ? state.recipient(recipient: 0)?.address?.toString()
        : null;
    return widget.superWallet.ownedAddressLabel(
      masterAppkey: widget.masterAppkey,
      addressStr: submitted ?? addrController.controller.text,
    );
  }

  /// Quiet tonal chip naming the output the way the signing device will.
  Widget _toSelfPill(BuildContext context, String label) {
    final theme = Theme.of(context);
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 10.0, vertical: 4.0),
      decoration: BoxDecoration(
        color: theme.colorScheme.secondaryContainer,
        borderRadius: BorderRadius.circular(999),
      ),
      child: Text(
        'To self: $label',
        style: theme.textTheme.labelMedium?.copyWith(
          color: theme.colorScheme.onSecondaryContainer,
        ),
      ),
    );
  }

  /// Strips control and format characters (newlines, bidi overrides, ...) from a BIP21 label
  /// or message and caps its length. These come from whoever made the URI, so they must not be
  /// able to add lines, reverse how the text reads, or push the amount and fee off screen.
  static String _sanitizeRequestText(String value) {
    const maxLength = 100;
    final cleaned = value.replaceAll(
      RegExp(r'[\p{Cc}\p{Cf}]', unicode: true),
      '',
    );
    if (cleaned.length > maxLength) return cleaned.substring(0, maxLength);
    return cleaned;
  }

  /// What sits under the recipient's address: the to-self pill, and the label and message a
  /// BIP21 URI carried. Those come from whoever made the URI, so they're shown as the
  /// request's words, not as anything we checked.
  Widget? _recipientSubtitle(BuildContext context, Recipient? recipient) {
    final theme = Theme.of(context);
    final requestStyle = theme.textTheme.bodySmall?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    final ownedLabel = ownedRecipientLabel;

    final children = [
      if (ownedLabel != null) _toSelfPill(context, ownedLabel),
      for (final (prefix, value) in [
        ('Request label', recipient?.label),
        ('Request message', recipient?.message),
      ])
        if (value != null)
          Text(
            '$prefix: ${_sanitizeRequestText(value)}',
            style: requestStyle,
            textAlign: TextAlign.right,
            maxLines: 2,
            overflow: TextOverflow.ellipsis,
          ),
    ];
    if (children.isEmpty) return null;

    return Padding(
      padding: const EdgeInsets.only(top: 4.0),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.end,
        spacing: 4.0,
        children: children,
      ),
    );
  }

  @override
  void dispose() {
    amountController.dispose();
    addrController.dispose();
    _changesSub.cancel();
    state.dispose();
    if (widget.scrollController == null) scrollController.dispose();
    super.dispose();
  }

  bool alreadyRefreshed = false;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (!mounted) return;
    if (state.confirmationEstimates() == null) {
      try {
        state.refreshConfirmationEstimates();
      } catch (e, _) {
        // Ignore in production, log in debug.
        assert(() {
          print('Ignored exception: $e');
          return true;
        }());
      }
    }
  }

  Widget _buildCompletedAmountAndFee(BuildContext context) {
    final theme = Theme.of(context);

    final isSendMax = state.isSendMax(recipient: 0);

    // Queried for its side effect: an amount that has since become invalid sends the user back
    // to fix it. The value displayed comes from the plan, not from here — under send max this
    // asks the wallet for the max as it stands now, which a deposit landing while the user
    // picks signers would raise above what the planned transaction actually pays.
    int? liveAmount;
    try {
      liveAmount = state.amount(
        recipient: 0,
        maxInputs: selection.maxSignableInputs(),
      );
    } on AmountError catch (e) {
      assert(() {
        print('Must have valid amount at this point: $e');
        return true;
      }());
      prevPageOrPop(null);
    }
    final amount = plan?.recipientValue(index: 0) ?? liveAmount;

    Widget leadingCard(String data) => summaryRowChip(context, data);

    return Column(
      children: [
        ListTile(
          onTap: () => setState(() => pageIndex = SendPageIndex.amount),
          leading: Row(
            mainAxisSize: MainAxisSize.min,
            mainAxisAlignment: MainAxisAlignment.center,
            crossAxisAlignment: CrossAxisAlignment.center,
            spacing: 4.0,
            children: [
              completedCardLabel(context, 'Amount'),
              if (isSendMax) Flexible(child: leadingCard('Max')),
            ],
          ),
          title: SatoshiText(value: amount),
        ),
        ListTile(
          onTap: () => showFeeRateDialog(context),
          leading: Row(
            mainAxisSize: MainAxisSize.min,
            mainAxisAlignment: MainAxisAlignment.center,
            crossAxisAlignment: CrossAxisAlignment.center,
            spacing: 4.0,
            children: [
              completedCardLabel(context, 'Fee'),
              Flexible(
                child: leadingCard(
                  '${state.feerate()?.toStringAsFixed(1) ?? '~'} sat/vB',
                ),
              ),
            ],
          ),
          title: SatoshiText(
            value: plan?.fee(),
            style: TextStyle(color: theme.colorScheme.secondary),
          ),
        ),
      ],
    );
  }

  Widget _buildCompletedList(BuildContext context) {
    // TODO: We only support one recipient right now!
    final recipient = state.recipient(recipient: 0);

    return AnimatedSize(
      duration: Durations.short4,
      curve: Curves.easeInOutCubicEmphasized,
      alignment: Alignment.topCenter,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (pageIndex.index > SendPageIndex.recipient.index)
            ListTile(
              onTap: () => setState(() => pageIndex = SendPageIndex.recipient),
              leading: completedCardLabel(context, 'Recipient'),
              title: Text(
                // addressModel.formattedAddress,
                spacedHex(recipient?.address?.toString() ?? '', groupSize: 4),
                textWidthBasis: TextWidthBasis.longestLine,
                textAlign: TextAlign.right,
                style: monospaceTextStyle,
              ),
              subtitle: _recipientSubtitle(context, recipient),
            ),
          if (pageIndex.index > SendPageIndex.amount.index)
            _buildCompletedAmountAndFee(context),
          if (pageIndex.index > SendPageIndex.recipient.index)
            SizedBox(height: 24.0),
        ],
      ),
    );
  }

  void refreshConfirmationEstimates() async {
    if (!mounted) return;
    if (estimateRunning) return;
    setState(() => estimateRunning = true);
    await state.refreshConfirmationEstimates();
    if (mounted) setState(() => estimateRunning = false);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final confirmationBlocks = state.confirmationBlocksOfFeerate();
    final feerate = state.feerate();

    final etaInputCard = TextButton.icon(
      onPressed: pageIndex.index < SendPageIndex.signers.index
          ? () => showFeeRateDialog(context)
          : null,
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
          if (pageIndex.index < SendPageIndex.signers.index && feerate != null)
            Flexible(child: Text('${feerate.toStringAsFixed(1)} sat/vB')),
        ],
      ),
    );

    final cardColor = theme.colorScheme.surfaceContainerHigh;

    final recipientInputCard = Card.outlined(
      color: cardColor,
      shape: cardShape(context),
      margin: EdgeInsets.all(0.0),
      child: Padding(
        padding: EdgeInsets.all(12.0),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          spacing: 12.0,
          children: [
            AddressInput(
              controller: addrController,
              onSubmitted: (_) => recipientDone(context),
              decoration: InputDecoration(
                filled: false,
                border: OutlineInputBorder(
                  borderRadius: BorderRadius.circular(8.0),
                  borderSide: BorderSide.none,
                ),
                hintText: 'Recipient',
                errorText: addrError,
                errorMaxLines: 2,
              ),
            ),
            if (ownedRecipientLabel case final label?)
              Align(
                alignment: Alignment.centerLeft,
                child: _toSelfPill(context, label),
              ),
            Row(
              spacing: 8.0,
              children: [
                Expanded(
                  child: SizedBox(
                    // Constrain height - horizontal ListView requires fixed vertical height.
                    height: 36,
                    child: ListView(
                      shrinkWrap: true,
                      scrollDirection: Axis.horizontal,
                      children: [
                        TextButton.icon(
                          onPressed: () => recipientPaste(context),
                          label: Text('Paste'),
                          icon: Icon(Icons.paste),
                        ),
                        TextButton.icon(
                          onPressed: () => recipientScan(context),
                          label: Text('Scan'),
                          icon: Icon(Icons.qr_code),
                        ),
                      ],
                    ),
                  ),
                ),
                IconButton.filled(
                  onPressed: addrController.errorText != null
                      ? null
                      : () => recipientDone(context),
                  icon: Icon(Icons.done),
                ),
              ],
            ),
          ],
        ),
      ),
    );

    final maxInputs = selection.maxSignableInputs();
    final availableAmount = state.availableAmount(
      recipient: 0,
      maxInputs: maxInputs,
    );
    final balance = state.availableAmountIgnoringNonces(recipient: 0) ?? 0;
    final nonceLimitWarning = NonceLimitWarning(
      action: NonceLimitedAction.send,
      maxInputs: maxInputs,
      spendable: availableAmount ?? 0,
      total: balance,
    );

    int? amount;
    Widget amountDisplay(int sats) {
      return switch (amountController.unit) {
        AmountUnit.satoshi => Text('$sats sat'),
        AmountUnit.bitcoin => SatoshiText(
          value: sats,
          hideLeadingWhitespace: true,
        ),
      };
    }

    Widget? amountErr;
    try {
      amount = state.amount(recipient: 0, maxInputs: maxInputs);
    } on AmountError catch (e) {
      amountErr = switch (e) {
        AmountError_UnspecifiedFeerate() => Text('No feerate set.'),
        AmountError_UnspecifiedAmount() => null,
        AmountError_NoAmountAvailable() => Text('No balance available.'),
        AmountError_TargetExceedsAvailable(:final target, :final available) =>
          Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Text('Exceeds max by '),
              amountDisplay(target - available),
            ],
          ),
        AmountError_UnspecifiedAddress() => Text('No recipient address.'),
        AmountError_AmountBelowDust(:final minNonDust) => Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Text('Minimum amount is '),
            amountDisplay(minNonDust.toInt()),
          ],
        ),
      };
    }

    final amountInputCard = Card.outlined(
      color: cardColor,
      shape: cardShape(context),
      margin: EdgeInsets.all(0.0),
      child: Padding(
        padding: EdgeInsets.all(12.0),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          spacing: 12.0,
          children: [
            if (!state.isSendMax(recipient: 0))
              AmountInput(
                model: amountController,
                onSubmitted: (_) => amountDone(context),
                decoration: InputDecoration(
                  filled: false,
                  errorMaxLines: 2,
                  hintText: 'Amount',
                  error: amountErr,
                ),
              ),
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                Flexible(
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Flexible(
                        child: TextButton.icon(
                          onPressed: (availableAmount ?? 0) == 0
                              ? null
                              : () => state.toggleSendMax(
                                  recipient: 0,
                                  fallbackAmount: amountController.amount,
                                ),
                          label: Row(
                            spacing: 4.0,
                            mainAxisAlignment: MainAxisAlignment.spaceBetween,
                            children: [
                              Text('Send Max'),
                              SatoshiText(value: availableAmount),
                            ],
                          ),
                          icon: Icon(
                            (state
                                        .recipient(recipient: 0)
                                        ?.amount
                                        ?.isSendMax() ??
                                    false)
                                ? Icons.check_box
                                : Icons.check_box_outline_blank,
                          ),
                        ),
                      ),
                      if ((availableAmount ?? 0) < balance) nonceLimitWarning,
                    ],
                  ),
                ),
                IconButton.filled(
                  onPressed: amount == null ? null : () => amountDone(context),
                  icon: Icon(Icons.done),
                ),
              ],
            ),
          ],
        ),
      ),
    );

    final signersInputCard = Card.outlined(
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
            padding: const EdgeInsets.all(12.0),
            child: SignerSelectionBuilder(
              selection: selection,
              builder: (context) => FilledButton(
                onPressed: selection.remaining() == 0
                    ? () => signersDone(context)
                    : null,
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

    final mediaQuery = MediaQuery.of(context);
    final scrollView = CustomScrollView(
      controller: scrollController,
      reverse: true,
      shrinkWrap: true,
      slivers: [
        SliverSafeArea(
          sliver: SliverToBoxAdapter(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                _buildCompletedList(context),
                Padding(
                  padding: sectionPadding.add(
                    EdgeInsets.only(bottom: mediaQuery.viewInsets.bottom),
                  ),
                  child: Column(
                    children: [
                      Padding(
                        padding: EdgeInsets.symmetric(vertical: 12.0),
                        child: etaInputCard,
                      ),
                      if (pageIndex == SendPageIndex.recipient)
                        recipientInputCard,
                      if (pageIndex == SendPageIndex.amount) amountInputCard,
                      if (pageIndex == SendPageIndex.signers) signersInputCard,
                      //if (pageIndex == SendPageIndex.sign) signInputCard,
                    ],
                  ),
                ),
              ],
            ),
          ),
        ),
      ],
    );

    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, result) {
        if (didPop) return;
        prevPageOrPop(result);
      },
      child: scrollView,
    );
  }

  Widget completedCardLabel(BuildContext context, String text) =>
      summaryRowLabel(context, text);

  Future<ConfirmationTarget?> showFeeRateDialog(BuildContext context) async {
    final walletCtx = WalletContext.of(context)!;

    final target = await showDialog<ConfirmationTarget>(
      context: context,
      builder: (context) {
        return BackdropFilter(
          filter: blurFilter,
          child: FeeRatePickerDialog(walletContext: walletCtx, state: state),
        );
      },
    );

    if (context.mounted && pageIndex.index > SendPageIndex.amount.index) {
      setState(() => pageIndex = SendPageIndex.amount);
    }
    return target;
  }

  signersDone(BuildContext context) async {
    final currentPlan = plan;
    if (currentPlan == null) return;

    final UnsignedTx unsignedTx;
    try {
      unsignedTx = widget.superWallet.commitSend(
        coord: coord,
        plan: currentPlan,
      );
    } catch (e) {
      // The one real failure: a planned input was spent while this page was open. The plan is
      // dead; send the user back to re-confirm the amount, which builds a fresh one.
      showErrorSnackbar(context, 'Wallet changed while building: $e');
      setState(() => pageIndex = SendPageIndex.amount);
      return;
    }

    final fsCtx = FrostsnapContext.of(context)!;
    final walletCtx = WalletContext.of(context)!;
    final access = walletCtx.wallet.frostKey()!.accessStructures()[0];
    final now = DateTime.now();

    final txDetails = TxDetailsModel(tx: unsignedTx.details(), now: now);
    nextPageOrPop(null);
    await showBottomSheetOrDialog(
      context,
      title: Text('Transaction Details'),
      builder: (context, scrollController) => walletCtx.wrap(
        TxDetailsPage(
          txStates: walletCtx.txStream,
          txDetails: txDetails,
          psbtMan: fsCtx.psbtManager,
          signingParams: StartSigning(
            accessStructureRef: access.accessStructureRef(),
            unsignedTx: unsignedTx,
            devices: selection.selected(),
          ),
        ),
      ),
    );
  }

  void amountDone(BuildContext context) {
    try {
      final plan = state.tryFinish(maxInputs: selection.maxSignableInputs());
      selection.requireNonces(nonces: plan.inputCount());
      this.plan = plan;
    } on TryFinishTxError catch (e) {
      final why = switch (e) {
        TryFinishTxError.missingFeerate => 'No feerate',
        TryFinishTxError.incompleteRecipientValues => 'No recipient amount',
        TryFinishTxError.insufficientBalance => 'Insufficient Balance',
        TryFinishTxError.nonceLimitExceeded =>
          'This amount needs more coins than your devices can sign at once. '
              'Lower it, or consolidate your coins from the More menu',
      };
      showErrorSnackbar(context, 'Invalid transaction: $why');
      return;
    }
    nextPageOrPop(null);
  }

  void recipientDone(BuildContext context) async {
    // Hardcoded recipient index for now - since only 1 recipient is supported.
    final submitOkay = addrController.submit(0);
    if (!submitOkay) {
      // So that we see the address input error.
      setState(() {});
      return;
    }
    if (state.feerate() == null) {
      final feerate = await showFeeRateDialog(context);
      if (feerate == null) return;
    }

    nextPageOrPop(null);
  }

  recipientPaste(BuildContext context) async {
    final data = await Clipboard.getData(Clipboard.kTextPlain);
    if (!context.mounted || data == null || data.text == null) return;
    addrController.controller.text = data.text!;
    recipientDone(context);
  }

  recipientScan(BuildContext context) async {
    final addressResult = await MaybeFullscreenDialog.show<String>(
      context: context,
      child: AddressScanner(),
    );
    if (!context.mounted || addressResult == null) return;
    addrController.controller.text = addressResult;
    recipientDone(context);
  }

  scrollToTop() {
    Future.delayed(Durations.long3).then((_) async {
      if (context.mounted) {
        await scrollController.animateTo(
          0,
          duration: Durations.short3,
          curve: Curves.linear,
        );
      }
    });
  }

  prevPageOrPop(Object? result) {
    final prevIndex = pageIndex.index - 1;
    if (prevIndex < 0) {
      Navigator.pop(context, result);
    } else {
      final prev = SendPageIndex.values[prevIndex];
      setState(() => pageIndex = prev);
      if (pageIndex == SendPageIndex.signers) scrollToTop();
    }
  }

  nextPageOrPop(Object? result) {
    final nextIndex = pageIndex.index + 1;
    if (nextIndex >= SendPageIndex.values.length) {
      Navigator.pop(context, result);
    } else {
      final next = SendPageIndex.values[nextIndex];
      setState(() => pageIndex = next);
      if (pageIndex == SendPageIndex.signers) scrollToTop();
    }
  }
}
