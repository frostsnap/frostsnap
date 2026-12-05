import 'dart:async';

import 'package:flutter/material.dart';
import 'package:frostsnap/animated_check.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nostr_chat/chat_page.dart' show declineRemoteSigning;
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/signing_card.dart';
import 'package:frostsnap/signing_driver.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:glowy_borders/glowy_borders.dart';

class NostrSigningPage extends StatefulWidget {
  final ScrollController? scrollController;

  /// The transaction being signed, or null when the request signs a message.
  final TxDetailsModel? txDetails;

  /// What a message request signs. Shown when [txDetails] is null.
  final String? messageText;
  final SigningRequestState signingState;
  final int threshold;
  final NostrProfile? Function(PublicKey) getProfile;
  final PublicKey myPubkey;
  final ChannelHandle handle;
  final AccessStructureRef accessStructureRef;

  const NostrSigningPage({
    super.key,
    this.scrollController,
    this.txDetails,
    this.messageText,
    required this.signingState,
    required this.threshold,
    required this.getProfile,
    required this.myPubkey,
    required this.handle,
    required this.accessStructureRef,
  });

  AccessStructureId get accessStructureId =>
      accessStructureRef.accessStructureId;

  @override
  State<NostrSigningPage> createState() => _NostrSigningPageState();
}

class _NostrSigningPageState extends State<NostrSigningPage> {
  Set<DeviceId> connectedDevices = {};
  StreamSubscription<DeviceListUpdate>? devicesSub;
  SigningDriver? _driver;
  SigningSessionHandle? _handle;
  SigningState? localSigningState;
  FullscreenActionDialogController<void>? actionDialogController;
  bool _cancelRequested = false;
  bool _remoteSessionComplete = false;
  bool _startingSession = false;

  /// Periodic re-publish of any shares that core has cached but the channel
  /// hasn't echoed back yet.
  Timer? _broadcastRetryTimer;
  bool _reconciling = false;

  static const margin = EdgeInsets.only(left: 16.0, right: 16.0, bottom: 16.0);

  /// Our shares in this round: the ones the confirmed round chose, or every share we offered
  /// before the round is confirmed.
  List<int> get _myOfferedShareIndices {
    final state = widget.signingState;
    final indices = state.sealedOfferSubset == null
        ? state.offeredShareIndicesBy(widget.myPubkey)
        : state.selectedShareIndicesOf(widget.myPubkey);
    return indices.toList()..sort();
  }

  bool get _iHaveSigned => widget.signingState.areAllSharesSigned(
    _myOfferedShareIndices,
    expectedAuthor: widget.myPubkey,
  );

  bool get _iHaveOffered => widget.signingState.hasOffered(widget.myPubkey);

  bool get _signsTransaction => widget.txDetails != null;

  bool get _myOfferIsSelected =>
      widget.signingState.isParticipantOfferSelected(widget.myPubkey);

  bool get _roundChanged => widget.signingState.roundChanged;

  /// A changed round shows its error until the pinned round completes anyway.
  bool get _showRoundChanged =>
      _roundChanged &&
      !widget.signingState.isCompleteForThreshold(widget.threshold);

  List<DeviceId> get _myDevices {
    final indices = _myOfferedShareIndices;
    if (indices.isEmpty) return [];
    final accessStruct = coord.getAccessStructure(
      asRef: widget.accessStructureRef,
    );
    if (accessStruct == null) return [];
    return indices
        .map((idx) {
          for (final deviceId in accessStruct.devices()) {
            if (accessStruct.getDeviceShortShareIndex(deviceId: deviceId) ==
                idx) {
              return deviceId;
            }
          }
          return null;
        })
        .whereType<DeviceId>()
        .toList();
  }

  @override
  void initState() {
    super.initState();

    devicesSub = GlobalStreams.deviceListSubject.listen(_onDeviceListData);
    widget.signingState.addListener(_onSigningRequestChanged);

    WidgetsBinding.instance.addPostFrameCallback((_) {
      _ensureDialogController();
    });

    _tryStartSigningSession();
    _reconcileUnbroadcastShares();
    if (!_roundChanged) {
      _broadcastRetryTimer = Timer.periodic(
        const Duration(seconds: 15),
        (_) => _reconcileUnbroadcastShares(),
      );
    }
  }

  Future<void> _reconcileUnbroadcastShares() async {
    if (!mounted ||
        _roundChanged ||
        _iHaveSigned ||
        _reconciling ||
        !_myOfferIsSelected) {
      return;
    }

    final offerSubset = widget.signingState.sealedOfferSubset;
    if (offerSubset == null) return;

    final reservationId = RemoteSignSessionId(
      field0: widget.signingState.request.eventId.field0,
    );
    final completed = coord.getCompletedSignatureShares(id: reservationId);
    if (completed.isEmpty) return;

    _reconciling = true;
    try {
      for (final entry in completed) {
        if (!mounted || _roundChanged || _iHaveSigned) break;
        final shareIndex = safePartialShareIndex(entry.$2);
        if (shareIndex != null &&
            widget.signingState.partials[shareIndex]?.author ==
                widget.myPubkey) {
          continue;
        }
        try {
          await widget.handle.sendSignPartial(
            requestId: widget.signingState.request.eventId,
            offerSubset: offerSubset,
            shares: entry.$2,
          );
        } catch (e) {
          debugPrint('[remote-signing] reconcile sendSignPartial failed: $e');
        }
      }
    } finally {
      _reconciling = false;
    }
  }

  void _ensureDialogController() {
    if (!mounted ||
        _roundChanged ||
        !_myOfferIsSelected ||
        _iHaveSigned ||
        actionDialogController != null) {
      return;
    }
    final devices = _myDevices;
    if (devices.isEmpty) return;

    actionDialogController = FullscreenActionDialogController<void>(
      context: context,
      devices: devices,
      title: _signsTransaction
          ? 'Sign transaction with connected device(s)'
          : 'Sign message with connected device(s)',
      actionButtons: [
        OutlinedButton(
          child: const Text('Cancel'),
          onPressed: () {
            _cancelRequested = true;
            actionDialogController?.enabled = false;
            unawaited(_decline());
          },
        ),
        const DeviceActionHint(),
      ],
      onDismissed: () {
        if (!_cancelRequested || !mounted) return;
        _cancelRequested = false;
        Navigator.of(context).pop();
      },
    );
  }

  Future<void> _tryStartSigningSession() async {
    if (_roundChanged ||
        !_iHaveOffered ||
        !_myOfferIsSelected ||
        _iHaveSigned ||
        _driver != null ||
        _startingSession) {
      return;
    }

    final sealed = widget.signingState.sealedData;
    if (sealed == null) return;

    final devices = _myDevices;
    if (devices.isEmpty) return;

    final reservationId = RemoteSignSessionId(
      field0: widget.signingState.request.eventId.field0,
    );

    final completedIds = coord
        .getCompletedSignatureShares(id: reservationId)
        .map((entry) => entry.$1)
        .toList();
    final hasOutstanding = devices.any((d) => !completedIds.contains(d));
    if (!hasOutstanding) return;

    _startingSession = true;
    final SigningSessionHandle handle;
    try {
      handle = await coord.subRemoteSignSession(
        remoteSignSessionId: reservationId,
        allBinonces: sealed.binonces(),
        randomness: sealed.randomness(),
        targets: devices,
        gotSignatures: completedIds,
      );
    } catch (e) {
      _startingSession = false;
      debugPrint('[remote-signing] subRemoteSignSession failed: $e');
      return;
    }
    _startingSession = false;

    if (!mounted || _roundChanged) {
      handle.cancel();
      return;
    }
    _handle = handle;
    _driver = SigningDriver(
      context: context,
      handle: handle,
      accessStructureRef: widget.accessStructureRef,
      action: _signsTransaction ? 'sign this transaction' : 'sign this message',
      onState: (state) async {
        if (!mounted) return;
        setState(() => localSigningState = state);
        final targetSet = devices.toSet();
        if (targetSet.isNotEmpty && targetSet.every(state.gotShares.contains)) {
          _remoteSessionComplete = true;
        }
        await actionDialogController?.batchRemoveActionNeeded(state.gotShares);
        await _reconcileUnbroadcastShares();
      },
    );
    unawaited(_reconcileUnbroadcastShares());
  }

  /// An explicit Cancel declines the request: our devices' nonces are released unless a device
  /// already signed. Closing the page without Cancel keeps them, so signing can resume from the
  /// chat.
  Future<void> _decline() async {
    final reservationId = RemoteSignSessionId(
      field0: widget.signingState.request.eventId.field0,
    );
    final handle = _handle;
    _handle = null;
    handle?.cancel();
    try {
      await declineRemoteSigning(
        reservationId,
        coord.remoteSignDevices(id: reservationId),
      );
    } catch (e) {
      debugPrint('[remote-signing] declining failed: $e');
    }
  }

  void _onSigningRequestChanged() {
    if (!mounted) return;
    setState(() {});
    if (_roundChanged) {
      _stopSigning();
      return;
    }
    _tryStartSigningSession();
    _reconcileUnbroadcastShares();
    _ensureDialogController();
  }

  /// A changed round can't finish, so the page stops for good. No device is asked to sign, no
  /// share is sent again, and the device prompt closes. Unlike Cancel, this releases no
  /// reservation. A device that began signing keeps the record of its round, which is how core
  /// still knows after a restart that the device can't join another round.
  void _stopSigning() {
    _broadcastRetryTimer?.cancel();
    _broadcastRetryTimer = null;
    final driver = _driver;
    _driver = null;
    if (driver != null) unawaited(driver.close());
    final handle = _handle;
    _handle = null;
    if (handle != null && !_remoteSessionComplete) handle.cancel();
    actionDialogController?.enabled = false;
  }

  @override
  void dispose() {
    widget.signingState.removeListener(_onSigningRequestChanged);
    devicesSub?.cancel();
    _broadcastRetryTimer?.cancel();
    _broadcastRetryTimer = null;
    final driver = _driver;
    _driver = null;
    if (driver != null) {
      unawaited(driver.close());
    }
    final handle = _handle;
    _handle = null;
    if (handle != null && !_remoteSessionComplete) {
      handle.cancel();
    }
    actionDialogController?.dispose();
    super.dispose();
  }

  void _onDeviceListData(DeviceListUpdate data) {
    if (mounted) {
      setState(() {
        connectedDevices.clear();
        connectedDevices.addAll(data.state.devices.map((dev) => dev.id));
      });
    }
  }

  Widget _buildSignersSection(BuildContext context, ThemeData theme) {
    final state = widget.signingState;
    final totalSigned = state.signedShareCount;
    final targetCount = state.targetShareCount(widget.threshold);
    final me = widget.myPubkey;
    final others = <PublicKey>[];
    for (final offer in state.offers.values) {
      if (offer.author != me && !others.contains(offer.author)) {
        others.add(offer.author);
      }
    }
    List<int> sharesOf(PublicKey author) =>
        (state.sealedOfferSubset == null
                ? state.offeredShareIndicesBy(author)
                : state.selectedShareIndicesOf(author))
            .toList()
          ..sort();

    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 16),
      child: Column(
        children: [
          Row(
            children: [
              Expanded(
                child: Text(
                  'Signers',
                  style: theme.textTheme.labelMedium?.copyWith(
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                ),
              ),
              Stack(
                alignment: AlignmentDirectional.center,
                children: [
                  SizedBox(
                    width: 40,
                    height: 40,
                    child: CircularProgressIndicator(
                      value: (totalSigned / (targetCount > 0 ? targetCount : 1))
                          .clamp(0.0, 1.0),
                      backgroundColor:
                          theme.colorScheme.surfaceContainerHighest,
                      strokeCap: StrokeCap.round,
                      strokeWidth: 3,
                    ),
                  ),
                  Text(
                    '$totalSigned/$targetCount',
                    style: theme.textTheme.labelSmall,
                  ),
                ],
              ),
            ],
          ),
          const SizedBox(height: 8),
          Wrap(
            spacing: 16,
            runSpacing: 8,
            alignment: WrapAlignment.center,
            children: [
              if (state.hasOffered(me))
                Builder(
                  builder: (_) {
                    final indices = sharesOf(me);
                    return _SignerChip(
                      profile: widget.getProfile(me),
                      pubkey: me,
                      name: 'You',
                      keyLabel: indices.map((i) => '#$i').join(', '),
                      signed: state.areAllSharesSigned(
                        indices,
                        expectedAuthor: me,
                      ),
                    );
                  },
                ),
              ...others.map((author) {
                final indices = sharesOf(author);
                final profile = widget.getProfile(author);
                return _SignerChip(
                  profile: profile,
                  pubkey: author,
                  name: getDisplayName(profile, author),
                  keyLabel: indices.map((i) => '#$i').join(', '),
                  signed: state.areAllSharesSigned(
                    indices,
                    expectedAuthor: author,
                  ),
                );
              }),
            ],
          ),
        ],
      ),
    );
  }

  List<Widget> _buildRequestCards(BuildContext context, ThemeData theme) {
    final txDetails = widget.txDetails;
    if (txDetails == null) {
      return [
        Card.filled(
          color: theme.colorScheme.surfaceContainer,
          margin: margin,
          child: ListTile(
            leading: const Icon(Icons.message),
            title: Text(widget.messageText ?? ''),
          ),
        ),
      ];
    }
    return [
      Card.filled(
        color: theme.colorScheme.surfaceContainer,
        shape: const RoundedRectangleBorder(
          borderRadius: BorderRadius.vertical(
            top: Radius.circular(24),
            bottom: Radius.circular(4),
          ),
        ),
        margin: margin.copyWith(bottom: 2),
        child: Padding(
          padding: const EdgeInsets.symmetric(vertical: 8.0),
          child: TxSentOrReceivedTile(txDetails: txDetails, hideSubtitle: true),
        ),
      ),
      Card.filled(
        color: theme.colorScheme.surfaceContainer,
        margin: margin,
        clipBehavior: Clip.hardEdge,
        shape: const RoundedRectangleBorder(
          borderRadius: BorderRadius.vertical(
            top: Radius.circular(4),
            bottom: Radius.circular(24),
          ),
        ),
        child: Padding(
          padding: const EdgeInsets.symmetric(vertical: 8.0),
          child: buildDetailsColumn(
            context,
            txDetails: txDetails,
            dense: true,
            showConfirmations: false,
          ),
        ),
      ),
    ];
  }

  List<Widget> _buildDeviceContent(BuildContext context, ThemeData theme) {
    if (_showRoundChanged) {
      return [
        Padding(
          padding: const EdgeInsets.fromLTRB(16, 12, 16, 8),
          child: Text(
            "This signing round can't finish because its signers changed after it was confirmed. The round must start again with a new request.",
            style: theme.textTheme.bodyMedium?.copyWith(
              color: theme.colorScheme.error,
            ),
            textAlign: TextAlign.center,
          ),
        ),
      ];
    }

    if (widget.signingState.sealedData != null && !_myOfferIsSelected) {
      return [
        Padding(
          padding: const EdgeInsets.fromLTRB(16, 12, 16, 8),
          child: Text(
            'Other co-signers were selected for this round — your devices are not needed.',
            style: theme.textTheme.bodyMedium?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
            textAlign: TextAlign.center,
          ),
        ),
      ];
    }

    final devices = _myDevices;
    if (devices.isEmpty) return [];

    final accessStruct = coord.getAccessStructure(
      asRef: widget.accessStructureRef,
    );

    final reservationId = RemoteSignSessionId(
      field0: widget.signingState.request.eventId.field0,
    );
    final coreSignedIds = coord
        .getCompletedSignatureShares(id: reservationId)
        .map((entry) => entry.$1)
        .toSet();
    bool coreSigned(DeviceId id) => coreSignedIds.contains(id);
    final confirmedOnGroup = _iHaveSigned;
    final anyCoreSigned = devices.any(coreSigned);
    final sendingAny = anyCoreSigned && !confirmedOnGroup;

    final headerText = confirmedOnGroup
        ? 'Signed!'
        : sendingAny
        ? 'Sending signatures…'
        : devices.length == 1
        ? 'Plug in ${coord.getDeviceName(id: devices.first) ?? "device"} to sign'
        : 'Plug in your devices to sign';

    return [
      Padding(
        padding: const EdgeInsets.fromLTRB(16, 12, 16, 8),
        child: Text(
          headerText,
          style: theme.textTheme.titleSmall,
          textAlign: TextAlign.center,
        ),
      ),
      ...devices.map((deviceId) {
        final deviceName = coord.getDeviceName(id: deviceId) ?? '<no-name>';
        final shareIndex = accessStruct?.getDeviceShortShareIndex(
          deviceId: deviceId,
        );
        final label = shareIndex != null
            ? '#$shareIndex $deviceName'
            : deviceName;
        final isConnected = connectedDevices.contains(deviceId);
        final deviceConfirmedOnGroup =
            shareIndex != null &&
            widget.signingState.partials[shareIndex]?.author == widget.myPubkey;
        final deviceCoreSigned = coreSigned(deviceId);
        final Widget trailing;
        if (deviceConfirmedOnGroup) {
          trailing = const AnimatedCheckCircle();
        } else if (deviceCoreSigned) {
          trailing = Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              SizedBox(
                width: 14,
                height: 14,
                child: CircularProgressIndicator(
                  strokeWidth: 2,
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
              const SizedBox(width: 8),
              Text(
                'Sending',
                style: TextStyle(color: theme.colorScheme.onSurfaceVariant),
              ),
            ],
          );
        } else {
          trailing = Text(
            isConnected ? 'Requesting Signature' : '',
            style: TextStyle(
              color: isConnected ? theme.colorScheme.primary : null,
            ),
          );
        }
        return ListTile(
          dense: true,
          enabled: isConnected || deviceCoreSigned || confirmedOnGroup,
          leading: const Icon(Icons.key, size: 20),
          title: Text(label),
          trailing: trailing,
        );
      }),
    ];
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final needsAction = _iHaveOffered && !_iHaveSigned && !_showRoundChanged;

    final deviceContent = _buildDeviceContent(context, theme);

    final deviceCard = deviceContent.isNotEmpty
        ? Card.filled(
            margin: EdgeInsets.zero,
            shape: RoundedRectangleBorder(
              borderRadius: BorderRadius.circular(12.0),
            ),
            color: theme.colorScheme.surfaceContainerHigh,
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                ...deviceContent,
                const Divider(height: 0.0),
                Align(
                  alignment: AlignmentDirectional.centerStart,
                  child: Padding(
                    padding: const EdgeInsets.symmetric(
                      vertical: 4.0,
                      horizontal: 12.0,
                    ),
                    child: TextButton(
                      onPressed: () => Navigator.pop(context),
                      child: Text(
                        _iHaveSigned || _showRoundChanged ? 'Done' : 'Cancel',
                      ),
                    ),
                  ),
                ),
              ],
            ),
          )
        : null;

    return CustomScrollView(
      controller: widget.scrollController,
      shrinkWrap: true,
      physics: const ClampingScrollPhysics(),
      slivers: [
        SliverSafeArea(
          sliver: SliverList(
            delegate: SliverChildListDelegate.fixed([
              ..._buildRequestCards(context, theme),
              _buildSignersSection(context, theme),
              if (deviceCard != null) ...[
                const SizedBox(height: 8),
                AnimatedGradientBorder(
                  stretchAlongAxis: true,
                  borderSize: 1.0,
                  glowSize: 5.0,
                  animationTime: 6,
                  borderRadius: BorderRadius.circular(12.0),
                  gradientColors: needsAction
                      ? [
                          theme.colorScheme.outlineVariant,
                          theme.colorScheme.primary,
                          theme.colorScheme.secondary,
                          theme.colorScheme.tertiary,
                        ]
                      : [Colors.transparent, Colors.transparent],
                  child: deviceCard,
                ),
              ],
            ]),
          ),
        ),
      ],
    );
  }
}

class _SignerChip extends StatelessWidget {
  final NostrProfile? profile;
  final PublicKey pubkey;
  final String name;
  final String keyLabel;
  final bool signed;

  const _SignerChip({
    required this.profile,
    required this.pubkey,
    required this.name,
    required this.keyLabel,
    required this.signed,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Stack(
          children: [
            NostrAvatar.small(profile: profile, pubkey: pubkey),
            if (signed)
              Positioned(
                right: -2,
                bottom: -2,
                child: Container(
                  decoration: BoxDecoration(
                    color: theme.colorScheme.surface,
                    shape: BoxShape.circle,
                  ),
                  padding: const EdgeInsets.all(1),
                  child: const Icon(
                    Icons.check_circle,
                    size: 16,
                    color: Colors.green,
                  ),
                ),
              ),
            if (!signed)
              Positioned(
                right: -2,
                bottom: -2,
                child: Container(
                  decoration: BoxDecoration(
                    color: theme.colorScheme.surface,
                    shape: BoxShape.circle,
                  ),
                  padding: const EdgeInsets.all(1),
                  child: Icon(
                    Icons.hourglass_empty,
                    size: 14,
                    color: theme.colorScheme.outline,
                  ),
                ),
              ),
          ],
        ),
        const SizedBox(height: 4),
        Text.rich(
          TextSpan(
            children: [
              TextSpan(text: '$keyLabel ', style: theme.textTheme.labelSmall),
              TextSpan(
                text: name,
                style: theme.textTheme.labelSmall?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
            ],
          ),
          overflow: TextOverflow.ellipsis,
        ),
      ],
    );
  }
}
