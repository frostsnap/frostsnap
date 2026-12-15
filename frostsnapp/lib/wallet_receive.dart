import 'dart:async';
import 'dart:collection';
import 'dart:ui';

import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:flutter/semantics.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/receive_qr_dialog.dart';
import 'package:frostsnap/receive_share.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:glowy_borders/glowy_borders.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';

import 'global.dart';

class AddressList extends StatefulWidget {
  final ScrollController? scrollController;
  final bool showUsed;
  final Function(BuildContext, AddressInfo) onTap;
  final int? scrollToDerivationIndex;

  const AddressList({
    super.key,
    required this.onTap,
    this.showUsed = false,
    this.scrollToDerivationIndex,
    this.scrollController,
  });

  @override
  State<AddressList> createState() => _AddressListState();
}

class _AddressListState extends State<AddressList> {
  List<AddressInfo> _addresses = [];
  List<AddressInfo> get addresses => _addresses;

  final _firstAddrKey = GlobalKey();
  late final ScrollController? _scrollController;
  ScrollController get scrollController =>
      widget.scrollController ?? _scrollController!;

  void update(BuildContext context, {void Function()? andSetState}) async {
    final walletCtx = WalletContext.of(context);
    if (walletCtx != null) {
      if (mounted) {
        setState(() {
          _addresses = walletCtx.wallet.addressesState();
          if (andSetState != null) andSetState();
        });
      }
    }
  }

  @override
  void initState() {
    super.initState();
    _scrollController = widget.scrollController == null
        ? ScrollController()
        : null;

    update(context);

    // Scroll to the given derivation index (if requested).
    final startIndex = widget.scrollToDerivationIndex;
    if (startIndex != null) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        late final double addrItemHeight;
        final addrItemCtx = _firstAddrKey.currentContext;
        if (addrItemCtx != null) {
          final render = addrItemCtx.findRenderObject() as RenderBox;
          addrItemHeight = render.size.height;
        } else {
          addrItemHeight = 0;
        }
        final targetIndex =
            addresses.indexed
                .firstWhereOrNull((ia) => ia.$2.index == startIndex)
                ?.$1 ??
            0;
        final targetOffset =
            scrollController.offset + targetIndex * addrItemHeight;
        scrollController.animateTo(
          targetOffset,
          duration: Durations.long4,
          curve: Curves.easeInOutCubicEmphasized,
        );
      });
    }
  }

  @override
  dispose() {
    if (_scrollController != null) _scrollController.dispose();
    super.dispose();
  }

  Widget buildAddressItem(BuildContext context, AddressInfo addr, {Key? key}) {
    final theme = Theme.of(context);
    final usedTag = Card.outlined(
      color: Colors.transparent,
      child: Padding(
        padding: const EdgeInsets.symmetric(vertical: 4, horizontal: 8),
        child: Text('Used', style: TextStyle(color: theme.colorScheme.error)),
      ),
    );

    return ListTile(
      key: key,
      onTap: () {
        Navigator.pop(context);
        widget.onTap(context, addr);
      },
      tileColor:
          widget.scrollToDerivationIndex != null &&
              widget.scrollToDerivationIndex == addr.index
          ? theme.colorScheme.surfaceContainerHighest
          : null,
      leading: Text(
        '#${addr.index}',
        style: theme.textTheme.labelLarge?.copyWith(
          decoration: addr.used ? TextDecoration.lineThrough : null,
          color: theme.colorScheme.primary,
          decorationThickness: addr.used ? 3.0 : null,
          fontFamily: monospaceTextStyle.fontFamily,
        ),
      ),
      title: Text(
        spacedHex(addr.address.toString()),
        style: monospaceTextStyle.copyWith(
          color: addr.used ? theme.colorScheme.onSurfaceVariant : null,
        ),
        overflow: TextOverflow.ellipsis,
      ),
      trailing: Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4,
        children: [if (addr.used) usedTag, Icon(Icons.chevron_right_rounded)],
      ),
      contentPadding: EdgeInsets.symmetric(horizontal: 20),
    );
  }

  @override
  Widget build(BuildContext context) {
    var first = true;
    return CustomScrollView(
      controller: scrollController,
      shrinkWrap: true,
      physics: ClampingScrollPhysics(),
      slivers: [
        SliverSafeArea(
          sliver: SliverPadding(
            padding: const EdgeInsets.symmetric(vertical: 8.0),
            sliver: SliverList.list(
              children: addresses
                  .map(
                    (addr) => buildAddressItem(
                      context,
                      addr,
                      key: () {
                        if (first) {
                          first = false;
                          return _firstAddrKey;
                        } else {
                          return null;
                        }
                      }(),
                    ),
                  )
                  .toList(),
            ),
          ),
        ),
      ],
    );
  }
}

enum ReceivePageFocus { share, verify, awaitTx }

class ReceivePage extends StatefulWidget {
  final ScrollController? scrollController;
  final Wallet wallet;
  final Stream<TxState> txStream;

  /// The address to open on, or the next receive address when null.
  final AddressInfo? address;

  const ReceivePage({
    super.key,
    this.scrollController,
    required this.wallet,
    required this.txStream,
    this.address,
  });

  @override
  State<ReceivePage> createState() => _ReceiverPageState();
}

class _ReceiverPageState extends State<ReceivePage> {
  late final StreamSubscription txStreamSub;
  List<Transaction> allTxs = [];

  StreamSubscription<VerifyAddressProtocolState>? _verifyStreamSub;
  FullscreenActionDialogController? _fullscreenDialogController;
  bool verificationSuccess = false;

  ReceivePageFocus _focus = ReceivePageFocus.share;

  /// What the last copy that worked put on the clipboard, for a short while.
  String? _flashed;
  Timer? _copyRevertTimer;
  Timer? _verifyTimer;

  /// Count the copies started and the moves asked for, so a copy that ends
  /// late can tell whether a newer copy, or a move, came along while it ran.
  int _copiesStarted = 0;
  int _moves = 0;

  ReceivePageFocus get focus => _focus;
  set focus(ReceivePageFocus v) {
    _cancelMoveToVerify();
    // The device only ever derives the receive keychain from the index we send.
    if (v == ReceivePageFocus.verify && isChange) v = ReceivePageFocus.awaitTx;
    if (v == _focus || _address == null) return;
    if (v == ReceivePageFocus.verify) {
      _verifyStreamSub?.cancel();
      final targetDevices = widget.wallet
          .frostKey()!
          .accessStructures()
          .expand((as) => as.devices())
          .toSet();
      _fullscreenDialogController = _buildVerifyDialogController(targetDevices);
      // The protocol runs on the coordinator's background thread the moment
      // `verifyAddress` is called — the subscription isn't needed to keep it
      // alive, and cancellation goes through `coord.cancelProtocol()` below.
      // We still `.listen` so the stream is drained for logging/debug; the
      // emitted state (`targetDevices`, `connectedDevices`) duplicates info
      // we already derive synchronously, so we discard it.
      _verifyStreamSub = coord
          .verifyAddress(
            keyId: widget.wallet.keyId(),
            addressIndex: _address!.index,
          )
          .listen((_) {});

      setState(() {
        _focus = v;
      });
      return;
    }
    _fullscreenDialogController?.dispose();
    _fullscreenDialogController = null;
    if (_verifyStreamSub != null) coord.cancelProtocol();
    _verifyStreamSub?.cancel();
    _verifyStreamSub = null;
    setState(() {
      _focus = v;
    });
  }

  FullscreenActionDialogController _buildVerifyDialogController(
    Iterable<DeviceId> devices,
  ) {
    return FullscreenActionDialogController(
      context: context,
      devices: devices,
      title: 'Verify address on device',
      body: _dialogBodyBuilder,
      actionButtons: [
        OutlinedButton(
          child: Text('Cancel'),
          onPressed: () {
            verificationSuccess = false;
            _fullscreenDialogController?.enabled = false;
          },
        ),
        OutlinedButton(
          onPressed: () {
            verificationSuccess = true;
            _fullscreenDialogController?.enabled = false;
          },
          child: Text('Sender has correct address'),
        ),
      ],
      onDismissed: () {
        if (verificationSuccess) {
          focus = ReceivePageFocus.awaitTx;
        } else {
          focus = ReceivePageFocus.share;
        }
        verificationSuccess = false;
      },
    );
  }

  bool get isChange => _address?.external == false;
  bool get isRevealed => _address?.revealed ?? false;
  bool get isUsed => _address?.used ?? false;

  AddressInfo? _address;
  bool get isReady => _address != null;
  Wallet get wallet => widget.wallet;

  /// What the Share card asks a payer for, so Copy again copies what the
  /// card's Copy copies.
  AmountRequest _request = const NoAmount();

  /// The most of the screen's width the collapsed card's chip may take, so
  /// the title beside it keeps room at large text sizes.
  static const collapsedChipMaxWidthFraction = 0.4;

  static const tilePadding = EdgeInsets.symmetric(horizontal: 16);
  static const tileShape = RoundedRectangleBorder(
    borderRadius: BorderRadius.all(Radius.circular(28)),
  );
  static const sectionPadding = EdgeInsets.fromLTRB(16, 0, 16, 16);
  static const sectionHideDuration = Durations.medium4;
  static const sectionHideCurve = Curves.easeInOutCubicEmphasized;

  @override
  void initState() {
    super.initState();

    _address = widget.address ?? wallet.nextAddress();

    txStreamSub = widget.txStream.listen((txState) {
      if (context.mounted) {
        AddressInfo? addr;
        // `getAddressInfo` is receive-only, so it would swap in the wrong address.
        final index = isChange ? null : _address?.index;
        if (index != null) {
          addr = wallet.getAddressInfo(index);
        }
        setState(() {
          allTxs = txState.txs;
          if (addr != null) _address = addr;
        });
      }
    });
  }

  @override
  void dispose() {
    if (_focus == ReceivePageFocus.verify) {
      coord.cancelProtocol();
    }
    _verifyStreamSub?.cancel();
    txStreamSub.cancel();
    _fullscreenDialogController?.dispose();
    _copyRevertTimer?.cancel();
    _verifyTimer?.cancel();
    super.dispose();
  }

  /// [next] goes through [focus], so leaving Verify ends the old address's
  /// verify on the device.
  void updateToIndex(int index, {ReceivePageFocus? next}) {
    final addr = wallet.getAddressInfo(index);
    if (!mounted) return;
    setState(() => _address = addr);
    if (next != null) focus = next;
  }

  /// What Copy on the Share card copies now: the address, or the request
  /// while the card asks for an amount. Null while the amount shows an error,
  /// because the card shares nothing then.
  String? get shareText {
    final address = _address?.address;
    final request = _request;
    if (address == null || request is InvalidAmount) return null;
    final sats = request is RequestedAmount ? request.sats : null;
    return receiveCopyText(address, sats);
  }

  /// Every copy on this page goes through here. When the copy works, it marks
  /// the address shared, and Copy again flashes "Copied" while the card still
  /// asks for [text]. When the copy fails, the page says so. Only the newest
  /// copy flashes or says it failed. Returns whether the copy worked.
  Future<bool> copy(String text) async {
    final address = _address!;
    final copyNumber = ++_copiesStarted;
    final copied = await copyToClipboardQuietly(text);
    if (!mounted) return copied;
    final isNewest = copyNumber == _copiesStarted;
    if (!copied) {
      if (isNewest) {
        // Clears the flash of an earlier copy that worked.
        setState(() => _flashed = null);
        showCopyFailed();
      }
      return false;
    }
    if (isNewest) flashCopied(text);
    markAddressShared(context, address);
    return true;
  }

  void flashCopied(String text) {
    // Outlasts the pause before Verify and the cross-fade, so the label
    // doesn't flip mid-transition.
    const copyRevert = Duration(milliseconds: 800);
    setState(() => _flashed = text);
    _copyRevertTimer?.cancel();
    _copyRevertTimer = Timer(copyRevert, () {
      if (mounted) setState(() => _flashed = null);
    });
  }

  /// Any move, the user's or the pause's own, supersedes the move to Verify
  /// after a copy, whether the copy is still running or in its pause.
  void _cancelMoveToVerify() {
    _moves++;
    _verifyTimer?.cancel();
  }

  /// A copy of the old request must not move the page on, even if the amount
  /// later comes back to what was copied.
  void onRequestChanged(AmountRequest request) {
    final before = shareText;
    setState(() => _request = request);
    if (shareText != before) _cancelMoveToVerify();
  }

  /// Copies [text] and moves on to Verify after a short pause. Completes with
  /// whether the copy worked as soon as the copy ends, so the Share card can
  /// say "Copied" during the pause. The page stays on Share if the copy fails,
  /// or the user picks another address, changes the amount, copies again or
  /// moves elsewhere meanwhile.
  Future<bool> copyThenVerify(String text) async {
    const beforeVerify = Duration(milliseconds: 300);
    final moves = _moves;
    // This copy supersedes the pause of an earlier one, even if it fails.
    _verifyTimer?.cancel();
    final copying = copy(text);
    // Read once the copy has counted itself.
    final copyNumber = _copiesStarted;
    final copied = await copying;
    // A copy that ends after the page closed, or after the user picked
    // another address, changed the amount, copied again or moved, leaves the
    // page alone.
    if (!copied ||
        !mounted ||
        shareText != text ||
        copyNumber != _copiesStarted ||
        moves != _moves) {
      return copied;
    }
    _verifyTimer?.cancel();
    _verifyTimer = Timer(beforeVerify, () {
      if (mounted && shareText == text) focus = ReceivePageFocus.verify;
    });
    return true;
  }

  void showCopyFailed() {
    const message = "Couldn't copy to the clipboard";
    showMessageSnackbar(context, message);
    // Screen readers don't read the snackbar overlay out by themselves.
    SemanticsService.sendAnnouncement(
      View.of(context),
      message,
      Directionality.of(context),
    );
  }

  @override
  Widget build(BuildContext context) {
    return CustomScrollView(
      controller: widget.scrollController,
      shrinkWrap: true,
      physics: ClampingScrollPhysics(),
      slivers: [
        SliverToBoxAdapter(child: buildShareCard(context)),
        SliverToBoxAdapter(child: buildVerifyCard(context)),
        SliverToBoxAdapter(child: activityCard(context)),
        SliverSafeArea(
          // A bottom sheet does not move above the keyboard by itself, and the
          // amount field and Copy / QR Code row must stay visible while typing.
          sliver: SliverPadding(
            padding: EdgeInsets.only(
              bottom: 4 + MediaQuery.viewInsetsOf(context).bottom,
            ),
          ),
        ),
      ],
    );
  }

  Widget buildShareCard(BuildContext context) {
    final isFocused = focus == ReceivePageFocus.share;
    final theme = Theme.of(context);

    final addressName =
        '${isChange ? 'Change' : 'Address'} #${_address?.index}';
    Text addressLabel(String text) => Text(
      text,
      semanticsLabel: addressName,
      style: monospaceTextStyle.copyWith(
        decoration: isUsed ? TextDecoration.lineThrough : null,
        decorationThickness: isUsed ? 3.0 : null,
      ),
    );
    final openPicker = _address == null || isChange
        ? null
        : () => openAddressPicker(context, _address!);
    final dropdownArrow = Icon(Icons.arrow_drop_down_rounded);
    // The collapsed header shares its row with Copy again, and a narrow phone
    // has no room there for the full chip. A receive address shortens to its
    // number. A change address keeps its name, the only sign that it's change,
    // and drops the dropdown arrow, since its chip can't open the picker. A
    // ListTile's trailing widget can't grow past one line, so at large text
    // sizes the label scales down to fit instead of wrapping onto a line that
    // would be cut off.
    TextButton addressPicker({required bool compact}) {
      if (!compact) {
        return TextButton.icon(
          onPressed: openPicker,
          label: addressLabel(addressName),
          icon: dropdownArrow,
        );
      }
      final label = FittedBox(
        fit: BoxFit.scaleDown,
        child: addressLabel(isChange ? addressName : '#${_address?.index}'),
      );
      if (isChange) return TextButton(onPressed: null, child: label);
      return TextButton.icon(
        onPressed: openPicker,
        label: label,
        icon: dropdownArrow,
      );
    }

    // Copy moves the page on and collapses this card to its header, so the
    // header keeps a way to copy again. It copies what the card's Copy copies,
    // so a request goes out with its amount, and it's off while Copy is.
    final shareText = this.shareText;
    // The check shows only while the card still asks for what was copied. The
    // user may pick another address, or change the amount, during the flash.
    final copyJustHit = _flashed != null && _flashed == shareText;
    final copyIcon = copyJustHit ? Icons.check_rounded : Icons.copy_rounded;
    final copyIconColor = copyJustHit ? theme.colorScheme.primary : null;
    final copyAgain = Tooltip(
      message: 'Copy again',
      // The icon carries the label, so a screen reader reads it once.
      excludeFromSemantics: true,
      child: IconButton(
        onPressed: shareText == null ? null : () => copy(shareText),
        icon: Icon(copyIcon, color: copyIconColor, semanticLabel: 'Copy again'),
      ),
    );
    ListTile header({required bool collapsed}) => ListTile(
      shape: tileShape,
      contentPadding: tilePadding.copyWith(right: 8),
      title: Text('Share Address'),
      trailing: collapsed
          ? Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                ConstrainedBox(
                  constraints: BoxConstraints(
                    maxWidth:
                        MediaQuery.sizeOf(context).width *
                        collapsedChipMaxWidthFraction,
                  ),
                  child: addressPicker(compact: true),
                ),
                copyAgain,
              ],
            )
          : addressPicker(compact: false),
      onTap: switch (focus) {
        ReceivePageFocus.share => null,
        _ => () => focus = ReceivePageFocus.share,
      },
    );
    final address = _address;
    final cardBody = address == null
        ? const SizedBox.shrink()
        : ReceiveShareBody(
            address: address.address,
            minNonDust: address.address.minimalNonDust(),
            // Change addresses are never handed out, so never with a request.
            allowAmount: !isChange,
            onCopy: copyThenVerify,
            onRequestChanged: onRequestChanged,
            onShowQr: (data, amount) =>
                showAddressQr(context, address, data, amount),
          );
    final activeCard = Card.outlined(
      shape: cardShape(context),
      margin: sectionPadding,
      color: theme.colorScheme.surfaceContainerHigh,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [header(collapsed: false), cardBody],
      ),
    );
    final inactiveCard = Card.outlined(
      shape: cardShape(context),
      // We cannot control the size of the `AnimatedGradientBorder` of the verify card.
      margin: focus == ReceivePageFocus.verify ? tilePadding : sectionPadding,
      color: theme.colorScheme.surfaceContainerLow,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [header(collapsed: true)],
      ),
    );
    return AnimatedCrossFade(
      firstChild: activeCard,
      secondChild: inactiveCard,
      crossFadeState: isFocused
          ? CrossFadeState.showFirst
          : CrossFadeState.showSecond,
      duration: sectionHideDuration,
      sizeCurve: sectionHideCurve,
    );
  }

  Widget buildVerifyCard(BuildContext context) {
    if (isChange) return const SizedBox.shrink();
    final isFocused = focus == ReceivePageFocus.verify;

    final theme = Theme.of(context);
    final activeCard = AnimatedGradientBorder(
      borderSize: 1,
      glowSize: 6,
      animationTime: 6,
      borderRadius: BorderRadius.circular(28),
      gradientColors: [
        theme.colorScheme.outlineVariant,
        theme.colorScheme.primary,
        theme.colorScheme.secondary,
        theme.colorScheme.tertiary,
      ],
      child: Card.filled(
        margin: EdgeInsets.zero,
        color: theme.colorScheme.surfaceContainerHigh,
        shape: cardShape(context),
        child: _verifyStreamSub == null
            ? null
            : Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  ListTile(
                    shape: tileShape,
                    title: Text('Verify Address'),
                    contentPadding: tilePadding,
                    minVerticalPadding: 16,
                  ),
                  Padding(
                    padding: sectionPadding.copyWith(top: 20, bottom: 36),
                    child: Text(
                      'Plug in a device to verify the address on a device screen.',
                      softWrap: true,
                      style: theme.textTheme.bodyMedium?.copyWith(
                        color: theme.colorScheme.onSurfaceVariant,
                      ),
                    ),
                  ),
                  Padding(
                    padding: sectionPadding,
                    child: OutlinedButton(
                      onPressed: () => focus = ReceivePageFocus.awaitTx,
                      child: Text('Skip'),
                    ),
                  ),
                ],
              ),
      ),
    );
    final inactiveCard = Card.outlined(
      shape: cardShape(context),
      margin: sectionPadding,
      color: theme.colorScheme.surfaceContainerLow,
      child: ListTile(
        shape: tileShape,
        title: Text('Verify Address'),
        contentPadding: tilePadding,
        onTap: () => focus = ReceivePageFocus.verify,
      ),
    );
    return AnimatedSize(
      clipBehavior: Clip.none,
      alignment: AlignmentDirectional.topCenter,
      duration: sectionHideDuration,
      curve: sectionHideCurve,
      child: isFocused ? activeCard : inactiveCard,
    );
  }

  Widget activityCard(BuildContext context) {
    final fsCtx = FrostsnapContext.of(context)!;
    final thisAddr = _address?.address;
    final thisSpk = _address?.address.spk();
    final walletCtx = WalletContext.of(context)!;
    final isFocused = focus == ReceivePageFocus.awaitTx;
    final theme = Theme.of(context);
    final now = DateTime.now();

    final relevantTxs = allTxs.where((tx) {
      if (thisAddr == null || thisSpk == null) return false;
      final netSpent = (tx.sumInputsSpendingSpk(spk: thisSpk) ?? 0);
      final netReceived = tx.sumOutputsToSpk(spk: thisSpk);
      return (netSpent > 0 || netReceived > 0);
    }).toList();
    final txTiles = relevantTxs.map((tx) {
      final txDetails = TxDetailsModel(tx: tx, now: now);
      return TxSentOrReceivedTile(
        txDetails: txDetails,
        onTap: () => showBottomSheetOrDialog(
          context,
          title: Text('Transaction Details'),
          builder: (context, scrollController) => walletCtx.wrap(
            TxDetailsPage(
              scrollController: scrollController,
              txStates: walletCtx.txStream,
              txDetails: txDetails,
              psbtMan: fsCtx.psbtManager,
            ),
          ),
        ),
      );
    });
    final subtitle = Text(switch (relevantTxs.length) {
      1 => '1 transaction',
      _ => '${relevantTxs.length} transactions',
    });
    final header = ListTile(
      shape: tileShape,
      contentPadding: tilePadding,
      title: Text('Activity'),
      trailing: subtitle,
      onTap: isFocused ? null : () => focus = ReceivePageFocus.awaitTx,
    );
    final activeCard = Card.outlined(
      margin: sectionPadding,
      color: theme.colorScheme.surfaceContainerHigh,
      shape: cardShape(context),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.center,
        children: [
          header,
          Column(
            mainAxisSize: MainAxisSize.min,
            mainAxisAlignment: MainAxisAlignment.start,
            children: [
              ...txTiles,
              if (relevantTxs.isEmpty)
                Padding(
                  padding: EdgeInsets.fromLTRB(24, 0, 24, 24),
                  child: AspectRatio(
                    aspectRatio: 4,
                    child: Center(
                      child: Text(
                        'Waiting for transactions...',
                        textAlign: TextAlign.center,
                        style: TextStyle(color: theme.colorScheme.outline),
                      ),
                    ),
                  ),
                ),
            ],
          ),
        ],
      ),
    );
    final inactiveCard = Card.outlined(
      margin: isFocused ? tilePadding : sectionPadding,
      color: theme.colorScheme.surfaceContainerLow,
      shape: cardShape(context),
      child: Column(mainAxisSize: MainAxisSize.min, children: [header]),
    );
    return AnimatedCrossFade(
      firstChild: activeCard,
      secondChild: inactiveCard,
      crossFadeState: isFocused
          ? CrossFadeState.showFirst
          : CrossFadeState.showSecond,
      duration: sectionHideDuration,
      sizeCurve: sectionHideCurve,
    );
  }

  void markAddressShared(BuildContext context, AddressInfo address) async {
    // Only receive addresses are handed out.
    if (!address.external) return;
    final walletCtx = WalletContext.of(context)!;
    await walletCtx.wallet.markAddressShared(address.index);
    // Refresh the card only if it still shows this address. The user may have
    // picked another one meanwhile, and that choice stands.
    if (address.index == _address?.index) updateToIndex(address.index);
  }

  void showAddressQr(
    BuildContext context,
    AddressInfo address,
    String data,
    RequestedAmount? amount,
  ) async {
    if (mounted) focus = ReceivePageFocus.share;
    final isDone =
        await showDialog<bool>(
          context: context,
          barrierDismissible: true,
          builder: (context) => ReceiveQrDialog(data: data, amount: amount),
        ) ??
        false;
    if (isDone) {
      if (context.mounted) markAddressShared(context, address);
      if (mounted) focus = ReceivePageFocus.verify;
    }
  }

  void openAddressPicker(BuildContext context, AddressInfo address) {
    _cancelMoveToVerify();
    final walletCtx = WalletContext.of(context)!;
    showBottomSheetOrDialog(
      context,
      title: Text('Receive Addresses'),
      builder: (context, scrollController) {
        return walletCtx.wrap(
          AddressList(
            onTap: (context, addr) =>
                updateToIndex(addr.index, next: ReceivePageFocus.share),
            showUsed: address.used,
            scrollToDerivationIndex: address.index,
            scrollController: scrollController,
          ),
        );
      },
    );
  }

  Widget _dialogBodyBuilder(BuildContext context) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      spacing: 8,
      children: [
        const Text(
          "Check the address you have copied to give to the sender against the address shown on your device.\n\nFor full verification, check directly with the sender.",
          softWrap: true,
        ),
        if (_address != null) ...[
          SizedBox(height: 8),
          Text(
            'Receive Address #${_address!.index}',
            style: Theme.of(context).textTheme.titleSmall,
          ),
          _BlurredAddress(address: spacedHex(_address!.address.toString())),
        ],
      ],
    );
  }
}

class _BlurredAddress extends StatefulWidget {
  final String address;

  const _BlurredAddress({required this.address});

  @override
  State<_BlurredAddress> createState() => _BlurredAddressState();
}

class _BlurredAddressState extends State<_BlurredAddress>
    with SingleTickerProviderStateMixin {
  bool _revealed = false;
  late final AnimationController _controller;
  late final Animation<double> _blurSigma;
  late final Animation<double> _overlayOpacity;
  late final Animation<double> _cautionOpacity;

  @override
  void initState() {
    super.initState();
    _controller = AnimationController(vsync: this, duration: Durations.medium4);
    final curved = CurvedAnimation(parent: _controller, curve: Curves.easeOut);
    _blurSigma = Tween(begin: 5.0, end: 0.0).animate(curved);
    _overlayOpacity = Tween(begin: 1.0, end: 0.0).animate(curved);
    _cautionOpacity = curved;
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  void _toggleReveal() {
    setState(() => _revealed = !_revealed);
    if (_revealed) {
      _controller.forward();
    } else {
      _controller.reverse();
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      spacing: 8,
      children: [
        GestureDetector(
          onTap: _toggleReveal,
          child: ClipRRect(
            borderRadius: BorderRadius.circular(12),
            child: AnimatedBuilder(
              animation: _blurSigma,
              builder: (context, child) {
                return Stack(
                  children: [
                    child!,
                    Positioned.fill(
                      child: BackdropFilter(
                        filter: ImageFilter.blur(
                          sigmaX: _blurSigma.value,
                          sigmaY: _blurSigma.value,
                        ),
                        child: FadeTransition(
                          opacity: _overlayOpacity,
                          child: Container(
                            color: Colors.black.withValues(alpha: 0.1),
                            alignment: Alignment.center,
                            child: Row(
                              mainAxisSize: MainAxisSize.min,
                              spacing: 8,
                              children: [
                                Icon(
                                  Icons.visibility_off,
                                  color: theme.colorScheme.onSurface,
                                ),
                                Text(
                                  'Tap to reveal address',
                                  style: theme.textTheme.bodyMedium?.copyWith(
                                    color: theme.colorScheme.onSurface,
                                  ),
                                ),
                              ],
                            ),
                          ),
                        ),
                      ),
                    ),
                  ],
                );
              },
              child: Padding(
                padding: const EdgeInsets.all(12),
                child: Text(
                  widget.address,
                  style: monospaceTextStyle.copyWith(
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                ),
              ),
            ),
          ),
        ),
        FadeTransition(
          opacity: _cautionOpacity,
          child: Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            spacing: 8,
            children: [
              Icon(Icons.warning_amber_rounded, color: cautionColor, size: 20),
              Expanded(
                child: Text(
                  "Don't trust this screen — check where you have scanned or pasted the address against the address shown on your device.",
                  style: theme.textTheme.bodySmall?.copyWith(
                    color: cautionColor,
                  ),
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }
}
