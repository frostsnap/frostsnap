import 'package:dynamic_color/dynamic_color.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/nostr_chat/chat_page.dart' show MessageStatus;
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_tx_details.dart';

/// Safely extract share indices from peer-supplied `ParticipantBinonces`,
/// returning an empty list instead of throwing during `build()` on malformed
/// wire input.
List<int> safeOfferShareIndices(List<ParticipantBinonces> binonces) {
  try {
    return offerShareIndices(binonces: binonces).toList();
  } catch (e) {
    debugPrint('Ignoring invalid offer share indices: $e');
    return const [];
  }
}

/// Safely extract the `u32` share index from a `ParticipantSignatureShares`
/// handle, returning null on out-of-range input.
int? safePartialShareIndex(ParticipantSignatureShares shares) {
  try {
    return partialShareIndex(shares: shares);
  } catch (e) {
    debugPrint('Ignoring invalid partial share index: $e');
    return null;
  }
}

/// Safely extract the committed signer share indices from a confirmed round.
Set<int> safeSealedSignerShareIndices(SealedSigningData sealed) {
  try {
    return sealed.signerShareIndices().toSet();
  } catch (e) {
    debugPrint('Ignoring invalid sealed signer share indices: $e');
    return const {};
  }
}

class SigningRequestState extends ChangeNotifier {
  final SigningEvent_Request request;

  /// Reads the share indices out of an offer's binonces. Tests pass their own, since the
  /// default needs the Rust library.
  final List<int> Function(List<ParticipantBinonces>) _shareIndicesOf;

  /// Every offer the round accepted, keyed by event id. One member can send several, for
  /// example one per device as they plug devices in.
  final Map<EventId, SigningEvent_Offer> offers = {};

  /// Verified partial signature events keyed by distinct `shareIndex` (1-based)
  /// so a single coordinator operating multiple local devices never overwrites
  /// device 1's partial with device 2's partial.
  final Map<int, SigningEvent_Partial> partials = {};
  final List<({int shareIndex, SigningEvent_Partial partial})>
  _pendingPreSealPartials = [];
  bool _cancelled = false;
  bool _roundChanged = false;

  SealedSigningData? _sealedData;
  List<EventId>? _sealedOfferSubset;
  Set<int>? _sealedSignerShareIndices;
  ({List<EventId> observed, int threshold})? _pending;

  bool get cancelled => _cancelled;
  set cancelled(bool value) {
    _cancelled = value;
    notifyListeners();
  }

  /// Set once a second, different round is confirmed for this request, or a round our devices
  /// can't join because they already signed another one. A device's nonces sign one round only,
  /// so the request can't finish with our shares. This member never signs it again, and the
  /// round must start again with a new request.
  bool get roundChanged => _roundChanged;

  SealedSigningData? get sealedData => _sealedData;
  List<EventId>? get sealedOfferSubset => _sealedOfferSubset;
  Set<int>? get sealedSignerShareIndices => _sealedSignerShareIndices;
  ({List<EventId> observed, int threshold})? get pending => _pending;

  /// Total number of offered shares across all observed offers.
  int get offeredShareCount =>
      offers.values.fold(0, (sum, offer) => sum + offer.binonces.length);

  /// Distinct share indices with a verified partial signature.
  int get signedShareCount => partials.length;

  /// Target number of partial signatures required for this round: the exact
  /// committed signer count once `RoundConfirmed`, or [threshold] beforehand.
  int targetShareCount(int threshold) {
    final sealed = _sealedSignerShareIndices;
    return sealed != null && sealed.isNotEmpty ? sealed.length : threshold;
  }

  /// Whether every share committed in the confirmed signing round has a
  /// verified partial signature. Never reports complete before confirmation,
  /// and requires the exact sealed signer set even when whole-offer selection
  /// exceeds [threshold] shares (matching `combine_signatures`).
  bool isCompleteForThreshold(int threshold) {
    final required = _sealedSignerShareIndices;
    if (required == null || required.isEmpty) return false;
    return required.every(partials.containsKey);
  }

  /// Whether every share index in [shareIndices] has a verified partial
  /// (optionally checking that each partial was authored by [expectedAuthor]).
  bool areAllSharesSigned(
    Iterable<int> shareIndices, {
    PublicKey? expectedAuthor,
  }) {
    var count = 0;
    for (final idx in shareIndices) {
      count += 1;
      final partial = partials[idx];
      if (partial == null) return false;
      if (expectedAuthor != null && partial.author != expectedAuthor) {
        return false;
      }
    }
    return count > 0;
  }

  /// Whether [offerEventId] was chosen in the confirmed `sealedOfferSubset`.
  bool isOfferSelected(EventId offerEventId) {
    final subset = _sealedOfferSubset;
    return subset != null && subset.contains(offerEventId);
  }

  /// The offers [author] sent, oldest first.
  List<SigningEvent_Offer> offersBy(PublicKey author) =>
      offers.values.where((o) => o.author == author).toList()
        ..sort((a, b) => a.timestamp.compareTo(b.timestamp));

  bool hasOffered(PublicKey author) =>
      offers.values.any((o) => o.author == author);

  /// The share indices [author] offered across all of their offers.
  Set<int> offeredShareIndicesBy(PublicKey author) => {
    for (final offer in offersBy(author)) ..._shareIndicesOf(offer.binonces),
  };

  /// The share indices [author] offered in offers the confirmed round chose.
  Set<int> selectedShareIndicesOf(PublicKey author) => {
    for (final offer in offersBy(author))
      if (isOfferSelected(offer.eventId)) ..._shareIndicesOf(offer.binonces),
  };

  /// Whether [member]'s nonce reservation for this request can go: the confirmed round picked
  /// none of [member]'s offers, and the round never changed. A changed round keeps every
  /// reservation, because one that began signing is how core knows the round after a restart.
  bool releasesReservationOf(PublicKey member) =>
      _sealedOfferSubset != null &&
      !_roundChanged &&
      !isParticipantOfferSelected(member);

  /// Whether any of [pubkey]'s offers was chosen in the confirmed `sealedOfferSubset`.
  bool isParticipantOfferSelected(PublicKey pubkey) =>
      offersBy(pubkey).any((offer) => isOfferSelected(offer.eventId));

  void addOffer(SigningEvent_Offer offer) {
    offers[offer.eventId] = offer;
    notifyListeners();
  }

  /// Drops an offer the round no longer counts, such as one that named another member's share.
  /// An offer the pinned round picked stays. A tree built after a reconnect can turn it away for
  /// an older offer it saw first, but the pinned round still signs with it.
  void removeOffer(EventId offerEventId) {
    if (isOfferSelected(offerEventId)) return;
    if (offers.remove(offerEventId) != null) notifyListeners();
  }

  static bool _sameOfferSubset(List<EventId> a, List<EventId> b) {
    if (a.length != b.length) return false;
    final setA = a.toSet();
    final setB = b.toSet();
    return setA.length == setB.length && setA.containsAll(setB);
  }

  bool _tryAcceptVerifiedPartial(
    int shareIndex,
    SigningEvent_Partial partial, {
    bool Function(SigningEvent_Partial)? verifyShare,
  }) {
    final sealed = _sealedData;
    final subset = _sealedOfferSubset;
    final required = _sealedSignerShareIndices;
    if (sealed == null || subset == null || required == null) {
      return false;
    }
    if (!required.contains(shareIndex)) return false;
    if (!_sameOfferSubset(partial.offerSubset, subset)) return false;
    if (partials.containsKey(shareIndex)) return false;
    bool verified;
    try {
      verified = verifyShare != null
          ? verifyShare(partial)
          : sealed.verifySignatureShares(shares: partial.signatureShares);
    } catch (e) {
      debugPrint(
        'Ignoring partial share $shareIndex that failed verification: $e',
      );
      return false;
    }
    if (!verified) return false;
    partials[shareIndex] = partial;
    return true;
  }

  /// Record a partial signature share once verified against the confirmed
  /// round's offer subset, committed signer set, and FROST verification
  /// equation. Partials arriving before `RoundConfirmed` are buffered and
  /// verified when [setRoundConfirmed] runs. Returns `true` if accepted.
  bool addPartial(
    int shareIndex,
    SigningEvent_Partial partial, {
    bool Function(SigningEvent_Partial)? verifyShare,
  }) {
    if (_sealedData == null) {
      _pendingPreSealPartials.add((shareIndex: shareIndex, partial: partial));
      return false;
    }
    final accepted = _tryAcceptVerifiedPartial(
      shareIndex,
      partial,
      verifyShare: verifyShare,
    );
    if (accepted) {
      notifyListeners();
    }
    return accepted;
  }

  /// Pins the first round confirmed for this request. The same round seen again, after a
  /// reconnect for example, changes nothing. A different set of offers never replaces the pinned
  /// one, because our devices may have signed the pinned round with nonces that sign one round
  /// only. It sets [roundChanged] instead, even when the offers carry the same nonces under new
  /// event ids, since a member whose tree kept the other copy can't resolve shares that name
  /// these. A first round that [signedAnotherRound] says our devices can't join sets it too.
  void setRoundConfirmed(
    SealedSigningData sealed,
    List<EventId> subsetEventIds, {
    Set<int>? signerShareIndices,
    bool signedAnotherRound = false,
    bool Function(SigningEvent_Partial)? verifyShare,
  }) {
    final pinned = _sealedOfferSubset;
    if (pinned != null) {
      if (_roundChanged || _sameOfferSubset(pinned, subsetEventIds)) return;
      _roundChanged = true;
      notifyListeners();
      return;
    }
    _sealedData = sealed;
    _sealedOfferSubset = List.unmodifiable(subsetEventIds);
    _sealedSignerShareIndices = Set.unmodifiable(
      signerShareIndices ?? safeSealedSignerShareIndices(sealed),
    );
    for (final entry in _pendingPreSealPartials) {
      _tryAcceptVerifiedPartial(
        entry.shareIndex,
        entry.partial,
        verifyShare: verifyShare,
      );
    }
    _pendingPreSealPartials.clear();
    _roundChanged = signedAnotherRound;
    notifyListeners();
  }

  void setRoundPending(List<EventId> observed, int threshold) {
    _pending = (observed: observed, threshold: threshold);
    notifyListeners();
  }

  SigningRequestState(
    this.request, {
    List<int> Function(List<ParticipantBinonces>) shareIndicesOf =
        safeOfferShareIndices,
  }) : _shareIndicesOf = shareIndicesOf;

  DateTime get timestamp =>
      DateTime.fromMillisecondsSinceEpoch(request.timestamp * 1000);
}

String signingDetailsText(SigningDetails details, {WalletContext? walletCtx}) =>
    switch (details) {
      SigningDetails_Message(:final message) => message,
      SigningDetails_Nostr(:final content) => content,
      SigningDetails_Transaction(:final transaction) => () {
        if (walletCtx == null) return 'Bitcoin Transaction';
        final recipients = transaction
            .recipients()
            .where((r) => !r.isMine)
            .toList();
        if (recipients.isEmpty) return 'Bitcoin Transaction';
        final r = recipients.first;
        final addr = r.address(network: walletCtx.network)?.toString() ?? '?';
        return 'Send ${r.amount} sats to $addr';
      }(),
    };

Widget _buildSigningDetails(
  BuildContext context,
  ThemeData theme,
  SigningDetails details, {
  VoidCallback? onTap,
}) {
  if (details is SigningDetails_Transaction) {
    final walletCtx = WalletContext.of(context);
    final tx = details.transaction;
    if (walletCtx != null) {
      final txDetails = TxDetailsModel(tx: tx, now: DateTime.now());
      final accentColor = txDetails.isSend
          ? Colors.redAccent.harmonizeWith(theme.colorScheme.primary)
          : Colors.green.harmonizeWith(theme.colorScheme.primary);
      return Container(
        decoration: BoxDecoration(
          color: theme.colorScheme.surface.withValues(alpha: 0.5),
          borderRadius: BorderRadius.circular(8),
        ),
        child: ListTile(
          shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
          contentPadding: const EdgeInsets.symmetric(horizontal: 16),
          leading: Icon(
            txDetails.isSend ? Icons.north_east : Icons.south_east,
            color: accentColor,
          ),
          title: Row(
            mainAxisAlignment: MainAxisAlignment.spaceBetween,
            children: [
              Text(txDetails.isSend ? 'Send' : 'Receive'),
              SatoshiText(
                value: txDetails.netValue.abs(),
                style: theme.textTheme.bodyLarge,
              ),
            ],
          ),
          onTap:
              onTap ??
              () {
                showBottomSheetOrDialog(
                  context,
                  title: const Text('Transaction Details'),
                  builder: (_, scrollController) => walletCtx.wrap(
                    Builder(
                      builder: (ctx) => SingleChildScrollView(
                        controller: scrollController,
                        child: buildDetailsColumn(ctx, txDetails: txDetails),
                      ),
                    ),
                  ),
                );
              },
        ),
      );
    }
  }

  final (IconData icon, String text) = switch (details) {
    SigningDetails_Message(:final message) => (Icons.message, message),
    SigningDetails_Nostr(:final content) => (Icons.tag, content),
    SigningDetails_Transaction() => (
      Icons.currency_bitcoin,
      'Bitcoin Transaction',
    ),
  };

  return Container(
    padding: const EdgeInsets.all(8),
    decoration: BoxDecoration(
      color: theme.colorScheme.surface.withValues(alpha: 0.5),
      borderRadius: BorderRadius.circular(8),
    ),
    child: Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Icon(icon, size: 16, color: theme.colorScheme.onSurfaceVariant),
        const SizedBox(width: 8),
        Flexible(child: Text(text, style: theme.textTheme.bodyMedium)),
      ],
    ),
  );
}

Widget _signingHeader(
  ThemeData theme, {
  required IconData icon,
  Color? iconColor,
  required String title,
}) {
  return Row(
    mainAxisSize: MainAxisSize.min,
    children: [
      Icon(icon, size: 18, color: iconColor ?? theme.colorScheme.primary),
      const SizedBox(width: 6),
      Text(
        title,
        style: theme.textTheme.titleSmall?.copyWith(
          fontWeight: FontWeight.w600,
        ),
      ),
    ],
  );
}

class _CardWrapper extends StatefulWidget {
  final Widget bubble;
  final bool isMe;
  final PublicKey? author;
  final NostrProfile? profile;
  final VoidCallback? onCopy;
  final VoidCallback? onReply;
  final VoidCallback? onTapAvatar;

  const _CardWrapper({
    required this.bubble,
    required this.isMe,
    this.author,
    this.profile,
    this.onCopy,
    this.onReply,
    this.onTapAvatar,
  });

  @override
  State<_CardWrapper> createState() => _CardWrapperState();
}

class _CardWrapperState extends State<_CardWrapper> {
  bool _isHovered = false;

  bool _isMobile(BuildContext context) =>
      MediaQuery.of(context).size.width < 600;

  void _showMobileActions(BuildContext context) {
    showAppBottomSheet(
      context,
      builder: (sheetContext) {
        return Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            if (widget.onCopy != null)
              ListTile(
                leading: const Icon(Icons.copy),
                title: const Text('Copy'),
                onTap: () {
                  Navigator.pop(sheetContext);
                  widget.onCopy!();
                },
              ),
            if (widget.onReply != null)
              ListTile(
                leading: const Icon(Icons.reply),
                title: const Text('Reply'),
                onTap: () {
                  Navigator.pop(sheetContext);
                  widget.onReply!();
                },
              ),
          ],
        );
      },
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final isMobile = _isMobile(context);
    final hasActions = widget.onCopy != null || widget.onReply != null;

    Widget? hoverActions;
    if (hasActions && !isMobile) {
      hoverActions = AnimatedOpacity(
        opacity: _isHovered ? 1.0 : 0.0,
        duration: const Duration(milliseconds: 150),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            if (widget.onCopy != null)
              IconButton(
                icon: Icon(
                  Icons.copy,
                  size: 18,
                  color: theme.colorScheme.onSurfaceVariant,
                ),
                onPressed: widget.onCopy,
                padding: EdgeInsets.zero,
                constraints: const BoxConstraints(),
                splashRadius: 14,
                tooltip: 'Copy',
              ),
            if (widget.onReply != null)
              IconButton(
                icon: Icon(
                  Icons.reply,
                  size: 18,
                  color: theme.colorScheme.onSurfaceVariant,
                ),
                onPressed: widget.onReply,
                padding: EdgeInsets.zero,
                constraints: const BoxConstraints(),
                splashRadius: 14,
                tooltip: 'Reply',
              ),
          ],
        ),
      );
    }

    return Align(
      alignment: widget.isMe ? Alignment.centerRight : Alignment.centerLeft,
      child: MouseRegion(
        onEnter: hasActions && !isMobile
            ? (_) => setState(() => _isHovered = true)
            : null,
        onExit: hasActions && !isMobile
            ? (_) => setState(() => _isHovered = false)
            : null,
        child: GestureDetector(
          onLongPress: hasActions && isMobile
              ? () => _showMobileActions(context)
              : null,
          child: Padding(
            padding: const EdgeInsets.symmetric(vertical: 4),
            child: Row(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: widget.isMe
                  ? [
                      if (hoverActions != null) ...[
                        hoverActions,
                        const SizedBox(width: 4),
                      ],
                      Flexible(child: widget.bubble),
                    ]
                  : [
                      if (widget.author != null) ...[
                        GestureDetector(
                          onTap: widget.onTapAvatar,
                          child: NostrAvatar.small(
                            profile: widget.profile,
                            pubkey: widget.author!,
                          ),
                        ),
                        const SizedBox(width: 8),
                      ],
                      Flexible(child: widget.bubble),
                      if (hoverActions != null) ...[
                        const SizedBox(width: 4),
                        hoverActions,
                      ],
                    ],
            ),
          ),
        ),
      ),
    );
  }
}

class SigningErrorCard extends StatelessWidget {
  final String text;
  final bool isMe;
  final PublicKey? author;
  final NostrProfile? profile;
  final VoidCallback? onCopy;
  final VoidCallback? onReply;
  final VoidCallback? onTapAvatar;

  const SigningErrorCard({
    super.key,
    required this.text,
    this.isMe = false,
    this.author,
    this.profile,
    this.onCopy,
    this.onReply,
    this.onTapAvatar,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final bubble = Container(
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      constraints: BoxConstraints(
        maxWidth: MediaQuery.of(context).size.width * 0.7,
      ),
      decoration: BoxDecoration(
        color: isMe
            ? theme.colorScheme.primaryContainer
            : theme.colorScheme.surfaceContainerHighest,
        borderRadius: BorderRadius.circular(16),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        mainAxisSize: MainAxisSize.min,
        children: [
          _signingHeader(
            theme,
            icon: Icons.error_outline,
            iconColor: Colors.red,
            title: 'Error',
          ),
          const SizedBox(height: 4),
          Text(
            text,
            style: theme.textTheme.bodyMedium?.copyWith(
              fontStyle: FontStyle.italic,
            ),
          ),
        ],
      ),
    );

    return _CardWrapper(
      bubble: bubble,
      isMe: isMe,
      author: author,
      profile: profile,
      onCopy: onCopy,
      onReply: onReply,
      onTapAvatar: onTapAvatar,
    );
  }
}

class SigningRequestCard extends StatelessWidget {
  final SigningRequestState state;
  final SigningDetails details;
  final int threshold;
  final bool isMe;
  final bool iOffered;
  final bool isHighlighted;
  final MessageStatus? sendStatus;
  final VoidCallback? onOfferToSign;
  final VoidCallback? onCancel;
  final String Function(PublicKey) getDisplayName;
  final NostrProfile? profile;
  final VoidCallback? onTap;
  final VoidCallback? onCopy;
  final VoidCallback? onReply;
  final VoidCallback? onTapAvatar;

  const SigningRequestCard({
    super.key,
    required this.state,
    required this.details,
    required this.threshold,
    required this.isMe,
    required this.iOffered,
    this.isHighlighted = false,
    this.sendStatus,
    required this.getDisplayName,
    this.profile,
    this.onOfferToSign,
    this.onCancel,
    this.onTap,
    this.onCopy,
    this.onReply,
    this.onTapAvatar,
  });

  String _formatTime(DateTime time) =>
      '${time.hour.toString().padLeft(2, '0')}:${time.minute.toString().padLeft(2, '0')}';

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: state,
      builder: (context, _) => _buildCard(context),
    );
  }

  Widget _buildCard(BuildContext context) {
    final theme = Theme.of(context);
    final request = state.request;
    final isCancelled = state.cancelled;
    final isComplete = state.isCompleteForThreshold(threshold);
    final time = DateTime.fromMillisecondsSinceEpoch(request.timestamp * 1000);

    final baseColor = isMe
        ? theme.colorScheme.primaryContainer
        : theme.colorScheme.surfaceContainerHighest;

    final bubble = GestureDetector(
      onTap: onTap,
      child: Opacity(
        opacity: isCancelled ? 0.5 : 1.0,
        child: Container(
          padding: const EdgeInsets.all(12),
          constraints: BoxConstraints(
            maxWidth: MediaQuery.of(context).size.width * 0.7,
          ),
          decoration: BoxDecoration(
            color: isHighlighted
                ? Color.lerp(baseColor, theme.colorScheme.primary, 0.2)
                : baseColor,
            borderRadius: BorderRadius.circular(16),
            boxShadow: isHighlighted
                ? [
                    BoxShadow(
                      color: theme.colorScheme.primary.withValues(alpha: 0.4),
                      blurRadius: 10,
                      spreadRadius: 1,
                    ),
                  ]
                : [],
          ),
          child: IntrinsicWidth(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              mainAxisSize: MainAxisSize.min,
              children: [
                _signingHeader(
                  theme,
                  icon: isCancelled ? Icons.cancel : Icons.draw,
                  iconColor: isCancelled ? theme.colorScheme.error : null,
                  title: isCancelled ? 'Cancelled' : 'Signing Request',
                ),
                if (!isMe) ...[
                  const SizedBox(height: 4),
                  Text(
                    getDisplayName(request.author),
                    style: theme.textTheme.labelSmall?.copyWith(
                      color: theme.colorScheme.primary,
                    ),
                  ),
                ],
                const SizedBox(height: 8),
                _buildSigningDetails(context, theme, details, onTap: onTap),
                if (request.message.isNotEmpty) ...[
                  const SizedBox(height: 6),
                  Text(request.message, style: theme.textTheme.bodyMedium),
                ],
                if (!isCancelled && !isComplete) ...[
                  const SizedBox(height: 10),
                  _SigningStatusStrip(
                    state: state,
                    threshold: threshold,
                    iOffered: iOffered,
                    onOfferToSign: onOfferToSign,
                  ),
                ],
                if (!isCancelled && !isComplete && onCancel != null) ...[
                  const SizedBox(height: 6),
                  OutlinedButton(
                    onPressed: onCancel,
                    child: const Text('Cancel'),
                  ),
                ],
                const SizedBox(height: 4),
                Row(
                  mainAxisAlignment: MainAxisAlignment.end,
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    if (isComplete) ...[
                      const Icon(
                        Icons.check_circle,
                        size: 12,
                        color: Colors.green,
                      ),
                      const SizedBox(width: 4),
                    ],
                    Text(
                      _formatTime(time),
                      style: theme.textTheme.labelSmall?.copyWith(
                        fontSize: 10,
                        color: theme.colorScheme.onSurfaceVariant,
                      ),
                    ),
                    if (isMe && sendStatus != null) ...[
                      const SizedBox(width: 4),
                      Icon(
                        switch (sendStatus!) {
                          MessageStatus.pending => Icons.access_time,
                          MessageStatus.sent => Icons.check,
                          MessageStatus.failed => Icons.error_outline,
                        },
                        size: 12,
                        color: sendStatus == MessageStatus.failed
                            ? theme.colorScheme.error
                            : theme.colorScheme.outline,
                      ),
                    ],
                  ],
                ),
              ],
            ),
          ),
        ),
      ),
    );

    return _CardWrapper(
      bubble: bubble,
      isMe: isMe,
      author: request.author,
      profile: profile,
      onCopy: onCopy,
      onReply: onReply,
      onTapAvatar: onTapAvatar,
    );
  }
}

class _SigningStatusStrip extends StatelessWidget {
  final SigningRequestState state;
  final int threshold;
  final bool iOffered;
  final VoidCallback? onOfferToSign;

  const _SigningStatusStrip({
    required this.state,
    required this.threshold,
    required this.iOffered,
    required this.onOfferToSign,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);

    if (state.roundChanged) {
      return Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(Icons.error_outline, size: 16, color: theme.colorScheme.error),
          const SizedBox(width: 8),
          Flexible(
            child: Text(
              'This round must start again',
              style: theme.textTheme.labelMedium?.copyWith(
                color: theme.colorScheme.error,
              ),
            ),
          ),
        ],
      );
    }

    if (!iOffered && onOfferToSign != null) {
      return FilledButton(
        onPressed: onOfferToSign,
        child: Text(
          state.offeredShareCount + 1 >= threshold ? 'Sign' : 'Offer to Sign',
        ),
      );
    }

    final offerCount = state.offeredShareCount;
    final sealed = state.sealedData;
    final pending = state.pending;
    final partialCount = state.signedShareCount;

    if (sealed != null) {
      final signedCount = partialCount;
      final target = state.targetShareCount(threshold);
      return _StatusRow(
        color: theme.colorScheme.primary,
        icon: const SizedBox(
          width: 14,
          height: 14,
          child: CircularProgressIndicator(strokeWidth: 2),
        ),
        label: signedCount == 0
            ? 'Signing — waiting for devices'
            : 'Signing — $signedCount of $target signed',
        progress: target > 0 ? (signedCount / target).clamp(0.0, 1.0) : null,
      );
    }

    if (offerCount >= threshold) {
      return _StatusRow(
        color: theme.colorScheme.primary,
        icon: const SizedBox(
          width: 14,
          height: 14,
          child: CircularProgressIndicator(strokeWidth: 2),
        ),
        label: 'Finalizing round…',
        progress: null,
      );
    }

    if (pending != null) {
      final myInPending = iOffered;
      final remaining = threshold - offerCount;
      return _StatusRow(
        color: theme.colorScheme.tertiary,
        icon: Icon(
          myInPending ? Icons.check_circle_outline : Icons.hourglass_top,
          size: 16,
          color: theme.colorScheme.tertiary,
        ),
        label: myInPending
            ? 'Your offer is held — waiting for ${_devicesWord(remaining)}'
            : '$offerCount of $threshold offered — waiting for ${_devicesWord(remaining)}',
        progress: threshold > 0 ? offerCount / threshold : null,
      );
    }

    if (iOffered) {
      return _StatusRow(
        color: theme.colorScheme.primary,
        icon: const SizedBox(
          width: 14,
          height: 14,
          child: CircularProgressIndicator(strokeWidth: 2),
        ),
        label: offerCount >= threshold
            ? 'Finalizing round…'
            : 'You offered — waiting for ${_devicesWord(threshold - offerCount)}',
        progress: threshold > 0 ? offerCount / threshold : null,
      );
    }

    return _StatusRow(
      color: theme.colorScheme.onSurfaceVariant,
      icon: Icon(
        Icons.hourglass_empty,
        size: 16,
        color: theme.colorScheme.onSurfaceVariant,
      ),
      label: '$offerCount of $threshold offered',
      progress: threshold > 0 ? offerCount / threshold : null,
    );
  }

  static String _devicesWord(int n) =>
      n == 1 ? '1 more device' : '$n more devices';
}

class _StatusRow extends StatelessWidget {
  final Color color;
  final Widget icon;
  final String label;
  final double? progress;

  const _StatusRow({
    required this.color,
    required this.icon,
    required this.label,
    required this.progress,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: [
        Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            SizedBox(width: 16, height: 16, child: Center(child: icon)),
            const SizedBox(width: 8),
            Flexible(
              child: Text(
                label,
                style: theme.textTheme.labelMedium?.copyWith(color: color),
              ),
            ),
          ],
        ),
        const SizedBox(height: 6),
        ClipRRect(
          borderRadius: BorderRadius.circular(2),
          child: LinearProgressIndicator(
            value: progress?.clamp(0.0, 1.0),
            minHeight: 3,
            backgroundColor: color.withValues(alpha: 0.15),
            valueColor: AlwaysStoppedAnimation<Color>(color),
          ),
        ),
      ],
    );
  }
}
