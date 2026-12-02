import 'dart:async';

import 'package:frostsnap/device_selector.dart';
import 'package:frostsnap/camera/camera.dart';
import 'package:frostsnap/contexts.dart';
import 'package:flutter/services.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/label_field.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_coins.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:frostsnap/wallet_send_feerate_picker.dart';
import 'package:frostsnap/wallet_tx_details.dart';

enum SendPageIndex { recipient, amount, signers }

const _selectedCoinsGone =
    'A selected coin was spent or frozen. Choose coins again.';

/// The line under the Coins row. Send max hides the amount field, and with it the error the
/// field shows, so under send max this line says why ✓ is disabled, whatever the cause, in the
/// field's error style. Without send max the field says it, and there is no line to say it twice.
Widget? sendMaxErrorLine(
  BuildContext context, {
  required bool isSendMax,
  required Widget? amountErr,
}) {
  if (!isSendMax || amountErr == null) return null;
  final theme = Theme.of(context);
  return DefaultTextStyle.merge(
    style: theme.textTheme.bodySmall?.copyWith(color: theme.colorScheme.error),
    child: amountErr,
  );
}

/// Whether the signers step must send the user back to the amount step, because the plan it
/// shows has died: the amount is no longer valid, or a coin the user chose was spent or frozen.
/// The amount alone misses the second — it counts only the chosen coins still there, so with
/// one of two gone it stays valid, while the plan still spends the coin that went.
bool signersStepMustGoBack({
  required bool amountValid,
  required bool selectedCoinsGone,
}) => !amountValid || selectedCoinsGone;

/// The amount step's row for choosing which coins pay. It lives beside the amount because the
/// choice sets the balance Send Max offers and the limit the amount is checked against.
class CoinsRow extends StatelessWidget {
  /// How many coins the user chose, or null while the wallet chooses.
  final int? selectedCount;
  final VoidCallback onTap;

  const CoinsRow({super.key, required this.selectedCount, required this.onTap});

  /// The amount card's corner radius less its padding, so the row's corners follow the card's.
  static const _shape = RoundedRectangleBorder(
    borderRadius: BorderRadius.all(Radius.circular(16)),
  );

  @override
  Widget build(BuildContext context) {
    final (value, explanation) = switch (selectedCount) {
      null => ('Automatic', 'The wallet chooses which coins to spend.'),
      final count => (
        '$count selected',
        'This payment spends exactly the selected coins.',
      ),
    };
    // One node, so a screen reader says "Coins, Automatic, button" and then the explanation,
    // rather than reading the row's texts as unrelated pieces. Only the texts are replaced. The
    // tile still makes the node a button with a tap action, and reports keyboard focus.
    return MergeSemantics(
      child: Semantics(
        label: 'Coins',
        value: value,
        hint: explanation,
        child: ListTile(
          onTap: onTap,
          shape: _shape,
          tileColor: Theme.of(context).colorScheme.surfaceContainerHighest,
          contentPadding: const EdgeInsetsDirectional.only(start: 12, end: 8),
          leading: const Icon(Icons.toll_rounded),
          title: ExcludeSemantics(child: _titleLine(context, value)),
          subtitle: ExcludeSemantics(child: Text(explanation)),
        ),
      ),
    );
  }

  /// "Coins", with the value and its chevron at the end of the same line rather than in a column
  /// of their own, so on a phone the explanation below gets the row's full width. At large text
  /// sizes the value drops under the title, and wraps when even a line of its own is too narrow.
  Widget _titleLine(BuildContext context, String value) {
    final theme = Theme.of(context);
    return SizedBox(
      width: double.infinity,
      child: Wrap(
        alignment: WrapAlignment.spaceBetween,
        crossAxisAlignment: WrapCrossAlignment.center,
        spacing: 8,
        children: [
          const Text('Coins'),
          Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Flexible(
                child: Text(
                  value,
                  style: theme.textTheme.labelLarge?.copyWith(
                    color: theme.colorScheme.primary,
                  ),
                ),
              ),
              const Icon(Icons.chevron_right_rounded),
            ],
          ),
        ],
      ),
    );
  }
}

class WalletSendPage extends StatefulWidget {
  final SuperWallet superWallet;
  final MasterAppkey masterAppkey;

  /// The transaction stream of the wallet [superWallet] and [masterAppkey] name. Passed in beside
  /// them rather than looked up, so the page cannot follow one wallet while building for another.
  final Stream<TxState> txStream;
  final double initialFeerate;
  final ScrollController? scrollController;
  const WalletSendPage({
    super.key,
    required this.superWallet,
    required this.masterAppkey,
    required this.txStream,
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

  /// A sync can spend a chosen coin while the form is open, which only the wallet's stream
  /// reports; rebuilding on it is what surfaces the "selected coin was spent" error then.
  late final StreamSubscription<TxState> _txSub;

  /// Whether a return to the amount step is already waiting for the frame to end.
  bool _amountReturnPending = false;

  late final ScrollController scrollController;
  late final BuildTxState state;
  late final SignerSelection selection;

  /// The coin selection confirming the amount produced. Reserves nothing; committing it (the
  /// "Sign transaction" tap) is what allocates the change address.
  SendPlan? plan;

  late final AddressInputController addrController;
  String? addrError;

  late final AmountInputController amountController;

  /// The send's label. Signing waits for one, so every send is labelled from the moment it
  /// commits.
  final labelController = TextEditingController();
  bool get hasLabel => hasVisibleText(labelController.text);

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
    _txSub = widget.txStream.listen((_) => mounted ? setState(() {}) : null);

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

  @override
  void dispose() {
    amountController.dispose();
    addrController.dispose();
    labelController.dispose();
    _changesSub.cancel();
    _txSub.cancel();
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
    }
    final selectedCoins = state.selectedCoins()?.length;
    if (signersStepMustGoBack(
      amountValid: liveAmount != null,
      selectedCoinsGone:
          selectedCoins != null && state.selectedCoinsUnavailable(),
    )) {
      _returnToAmountAfterBuild();
    }
    final amount = plan?.recipientValue(index: 0) ?? liveAmount;

    Widget leadingCard(String data) => summaryRowChip(context, data);

    return Column(
      children: [
        if (selectedCoins != null)
          ListTile(
            onTap: () => setState(() => pageIndex = SendPageIndex.amount),
            leading: Row(
              mainAxisSize: MainAxisSize.min,
              mainAxisAlignment: MainAxisAlignment.center,
              crossAxisAlignment: CrossAxisAlignment.center,
              spacing: 4.0,
              children: [
                completedCardLabel(context, 'Coins'),
                Flexible(child: leadingCard('$selectedCoins selected')),
              ],
            ),
            title: SatoshiText(value: plan?.inputTotal()),
          ),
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

  /// Back to the amount step, which has become invalid while a later step was showing. Called
  /// from build, where setState throws, so the move waits for the frame to end — and is made
  /// once, however many rebuilds see the same invalid amount before then.
  void _returnToAmountAfterBuild() {
    if (_amountReturnPending) return;
    _amountReturnPending = true;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      _amountReturnPending = false;
      if (mounted && pageIndex.index > SendPageIndex.amount.index) {
        setState(() => pageIndex = SendPageIndex.amount);
      }
    });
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
              subtitle: switch (ownedRecipientLabel) {
                null => null,
                final label => Padding(
                  padding: const EdgeInsets.only(top: 4.0),
                  child: Align(
                    alignment: Alignment.centerRight,
                    child: _toSelfPill(context, label),
                  ),
                ),
              },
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
    // Under a manual choice the ceiling is the chosen coins, not the wallet, and the errors say so.
    final selectedCoins = state.selectedCoins()?.length;
    // A chosen coin that went away makes any amount look wrong, so it is named instead, and the
    // limit is not explained for a choice that has to be made again anyway.
    final selectedCoinsGone =
        selectedCoins != null && state.selectedCoinsUnavailable();
    final showNonceLimit =
        !selectedCoinsGone && (availableAmount ?? 0) < balance;
    final nonceLimitWarning = NonceLimitWarning(
      action: NonceLimitedAction.send,
      maxInputs: maxInputs,
      spendable: availableAmount ?? 0,
      total: balance,
      // Only asked when the warning shows, since it is another pass over the wallet's coins.
      frozen: showNonceLimit && selectedCoins == null
          ? (state.availableAmountIfUnfrozen(recipient: 0) ?? balance) - balance
          : null,
      chosenCoins: selectedCoins,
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
        AmountError_NoAmountAvailable() => Text(
          selectedCoins == null
              ? 'No balance available.'
              : 'The selected coins can\'t cover the fee.',
        ),
        // Wraps, because on a narrow phone the selected-coins wording and a shortfall in
        // bitcoin are wider than the field.
        AmountError_TargetExceedsAvailable(:final target, :final available) =>
          Wrap(
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              Text(
                selectedCoins == null
                    ? 'Exceeds max by '
                    : 'Exceeds the selected coins by ',
              ),
              // In bitcoin at a large text size the shortfall is wider than the field, and it
              // shrinks rather than fade its last digits.
              FittedBox(
                fit: BoxFit.scaleDown,
                child: amountDisplay(target - available),
              ),
            ],
          ),
        AmountError_TooManyCoinsChosen(:final chosen, :final maxInputs) => Text(
          tooManyCoinsChosen(chosen: chosen, maxInputs: maxInputs),
        ),
        AmountError_OnlyFrozenCoins() => Text(
          'Your spendable coins are all frozen. Unfreeze one on the Coins page '
          'to send.',
        ),
        AmountError_NeedsFrozenCoins() => Text(
          'This amount needs your frozen coins. To send it, unfreeze them on '
          'the Coins page.',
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
    if (selectedCoinsGone) amountErr = Text(_selectedCoinsGone);
    // Enter and the done button advance on the same terms.
    final canFinishAmount = amount != null && !selectedCoinsGone;
    final sendMaxError = sendMaxErrorLine(
      context,
      isSendMax: state.isSendMax(recipient: 0),
      amountErr: amountErr,
    );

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
                onSubmitted: (_) {
                  if (canFinishAmount) amountDone(context);
                },
                decoration: InputDecoration(
                  filled: false,
                  errorMaxLines: 2,
                  hintText: 'Amount',
                  error: amountErr,
                ),
              ),
            CoinsRow(
              selectedCount: selectedCoins,
              onTap: () => pickCoins(context),
            ),
            if (sendMaxError != null) sendMaxError,
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                // Flexible, so on a narrow phone the button gets the width left beside ✓ and the
                // balance moves under "Send Max" instead of past the card's edge.
                Flexible(
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Flexible(
                        child: TextButton.icon(
                          // Turning it off stays possible even when the chosen coins leave
                          // nothing to send, or the amount field would stay hidden behind it.
                          onPressed:
                              (availableAmount ?? 0) == 0 &&
                                  !state.isSendMax(recipient: 0)
                              ? null
                              : () => state.toggleSendMax(
                                  recipient: 0,
                                  fallbackAmount: amountController.amount,
                                ),
                          label: Wrap(
                            spacing: 4.0,
                            crossAxisAlignment: WrapCrossAlignment.center,
                            children: [
                              Text('Send Max'),
                              // A balance wider than its line at a large text size shrinks to
                              // fit, so every digit still shows.
                              FittedBox(
                                fit: BoxFit.scaleDown,
                                child: SatoshiText(value: availableAmount),
                              ),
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
                      if (showNonceLimit) nonceLimitWarning,
                    ],
                  ),
                ),
                IconButton.filled(
                  onPressed: canFinishAmount ? () => amountDone(context) : null,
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
                onPressed: selection.remaining() == 0 && hasLabel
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
        label: labelController.text.trim(),
      );
    } catch (e) {
      // The one real failure: a planned input was spent, or frozen, while this page was open.
      // The plan is dead; send the user back to re-confirm the amount, which builds a fresh one.
      // Under a manual choice that coin was one the user picked, and the fix is to pick again.
      final selectedCoinsGone =
          state.selectedCoins() != null && state.selectedCoinsUnavailable();
      showErrorSnackbar(
        context,
        selectedCoinsGone
            ? _selectedCoinsGone
            : 'Wallet changed while building: $e',
      );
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
            superWallet: widget.superWallet,
          ),
        ),
      ),
    );
  }

  /// Opens the coin picker on the current choice and applies what comes back. The held plan
  /// priced the old coins, so any change drops it.
  Future<void> pickCoins(BuildContext context) async {
    final current = state.selectedCoins()?.map((op) => op.toString()).toSet();
    final chosen = await showBottomSheetOrDialog<List<Coin>>(
      context,
      title: Text('Choose coins'),
      builder: (context, scrollController) => CoinPicker(
        coins: widget.superWallet.listCoins(masterAppkey: widget.masterAppkey),
        initiallySelected: current ?? {},
        tipHeight: widget.superWallet.height(),
        scrollController: scrollController,
      ),
    );
    if (chosen == null || !mounted) return;
    setState(() => plan = null);
    if (chosen.isEmpty) {
      state.useAutomaticCoins();
    } else {
      state.setSelectedCoins(
        outpoints: chosen.map((coin) => coin.outpoint).toList(),
      );
    }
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
        TryFinishTxError.nonceLimitExceeded => switch (state.selectedCoins()) {
          final chosen? => tooManyCoinsChosen(
            chosen: chosen.length,
            maxInputs: selection.maxSignableInputs(),
          ),
          null =>
            'This amount needs more coins than your devices can sign at once. '
                'Lower it, or consolidate your coins from the More menu',
        },
        TryFinishTxError.selectedCoinsUnavailable => _selectedCoinsGone,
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
