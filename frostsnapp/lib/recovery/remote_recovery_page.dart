import 'dart:async';

import 'package:flutter/material.dart';
import 'package:frostsnap/fullscreen_dialog_scaffold.dart';
import 'package:frostsnap/join_link.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/nostr_chat/channel_setup.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/recovery/remote_recovery_lobby_page.dart';
import 'package:frostsnap/restoration/device_discovery.dart';
import 'package:frostsnap/restoration/enter_threshold_view.dart';
import 'package:frostsnap/restoration/enter_wallet_name_view.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_recovery.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:frostsnap/theme.dart';

/// Devices to prepare after a remote recovery persists: only the
/// recovered access structure's devices that are physically present.
List<DeviceId> nonceTopUpDevices({
  required List<DeviceId> accessStructureDevices,
  required Set<DeviceId> locallyConnected,
}) => accessStructureDevices.where(locallyConnected.contains).toList();

/// The remote-recovery ceremony as one stepped dialog: the leader's
/// create form hands off to the lobby inside the same
/// `MaybeFullscreenDialog`; joiners enter directly at the lobby step
/// (via [dispatchJoin]). When the leader finishes, the page shows the
/// wallet code and the devices it would be saved with, and saves only
/// after the user taps Save. Pops the recovered [AccessStructureRef]
/// once the save lands.
class RemoteRecoveryPage extends StatefulWidget {
  final Coordinator coord;
  final NostrClient nostrClient;
  final RemoteRecoveryLobbyHandle? initialHandle;
  final SymmetricKey? initialEncryptionKey;

  /// Lets the user pick a share to post. Tests replace it, since the real flow talks to
  /// devices.
  @visibleForTesting
  final Future<RemoteShareResult?> Function(BuildContext context)? pickShare;

  const RemoteRecoveryPage.create({
    super.key,
    required this.coord,
    required this.nostrClient,
  }) : initialHandle = null,
       initialEncryptionKey = null,
       pickShare = null,
       joinedAsLeader = false;

  const RemoteRecoveryPage.joined({
    super.key,
    required this.coord,
    required this.nostrClient,
    required RemoteRecoveryLobbyHandle handle,
    required SymmetricKey encryptionKey,
    this.pickShare,
    this.joinedAsLeader = false,
  }) : initialHandle = handle,
       initialEncryptionKey = encryptionKey;

  /// Treats the given handle as one this app created. Tests use it to reach the leader's side
  /// without creating a lobby on relays.
  @visibleForTesting
  final bool joinedAsLeader;

  @override
  State<RemoteRecoveryPage> createState() => _RemoteRecoveryPageState();

  @visibleForTesting
  static Future<RemoteRecoveryLobbyHandle> dispatchCreate({
    required NostrClient client,
    required NostrIdentity identity,
    required CreateLobbyResult result,
  }) {
    return client.createRemoteRecoveryLobby(
      identity: identity,
      keyName: result.keyName,
      purpose: keyPurposeBitcoin(network: result.network),
      thresholdHint: result.thresholdHint,
    );
  }

  /// Joiner entrypoint used by `JoinLinkPage` in `wallet_add.dart`.
  static Future<AccessStructureRef?> dispatchJoin({
    required BuildContext context,
    required Coordinator coord,
    required NostrClient nostrClient,
    required String link,
  }) async {
    final nostr = NostrContext.of(context);
    final identity = await nostr.ensureIdentity(context);
    if (identity == null || !context.mounted) return null;
    final handle = await nostrClient.joinRemoteRecoveryLobby(
      identity: identity,
      invite: parseRecoveryLink(link: link),
    );
    if (handle == null) throw const LobbyNotFound();
    if (!context.mounted) {
      handle.close();
      return null;
    }
    final SymmetricKey encryptionKey;
    try {
      encryptionKey = await SecureKeyProvider.getEncryptionKey();
    } catch (_) {
      handle.close();
      rethrow;
    }
    if (!context.mounted) {
      handle.close();
      return null;
    }
    return MaybeFullscreenDialog.show<AccessStructureRef>(
      context: context,
      barrierDismissible: false,
      child: RemoteRecoveryPage.joined(
        coord: coord,
        nostrClient: nostrClient,
        handle: handle,
        encryptionKey: encryptionKey,
      ),
    );
  }
}

enum _CreateStep { walletName, threshold }

const _leaderTakenOver =
    'Another key claimed this recovery as its leader, so the recovery has to '
    'stop. Start a new recovery.';

class _RemoteRecoveryPageState extends State<RemoteRecoveryPage> {
  bool _creating = false;
  String? _createError;
  _CreateStep _createStep = _CreateStep.walletName;
  bool _createForward = true;
  String? _pendingName;
  BitcoinNetwork? _pendingNetwork;
  bool _nameCanSubmit = false;
  final _nameKey = GlobalKey<EnterWalletNameViewState>();
  final _thresholdKey = GlobalKey<EnterThresholdViewState>();

  RemoteRecoveryLobbyHandle? _handle;
  SymmetricKey? _encryptionKey;
  bool _isLeader = true;
  PublicKey? _myPubkey;
  StreamSubscription<RecoveryLobbySnapshot>? _sub;
  StreamSubscription<bool>? _finishFailedSub;
  RecoveryLobbySnapshot? _snapshot;
  bool _finishing = false;
  bool _persisting = false;
  String? _error;
  AccessStructureRef? _recoveredRef;
  bool _finishFailed = false;
  bool _postedThisSession = false;
  List<SharePost>? _sharesToSave;
  String? _saveBlockedReason;

  /// Shares picked on this page whose posts haven't settled. The Rust side counts a post only
  /// once its task starts, a moment after the pick, so the page counts it from the pick.
  int _postsPending = 0;

  @override
  void initState() {
    super.initState();
    final handle = widget.initialHandle;
    if (handle != null) {
      _attachHandle(
        handle,
        widget.initialEncryptionKey!,
        isLeader: widget.joinedAsLeader,
      );
    }
  }

  void _attachHandle(
    RemoteRecoveryLobbyHandle handle,
    SymmetricKey encryptionKey, {
    required bool isLeader,
  }) {
    _handle = handle;
    _encryptionKey = encryptionKey;
    _isLeader = isLeader;
    _myPubkey = handle.myPubkey();
    _sub = handle.subState().watch().listen(_onState);
    // A failed Finish comes on its own stream, right after the state that goes with it, so the
    // page never reads the flag before the bridge has set it.
    _finishFailedSub = handle.subFinishFailed().watch().listen((failed) {
      if (mounted) setState(() => _finishFailed = failed);
    });
    unawaited(
      handle.announcePresence().catchError((Object e) {
        debugPrint('announcePresence failed: $e');
      }),
    );
    unawaited(_watchFinished(handle));
  }

  @override
  void dispose() {
    _sub?.cancel();
    _finishFailedSub?.cancel();
    _handle?.close();
    super.dispose();
  }

  void _submitWalletName(String walletName, BitcoinNetwork network) {
    setState(() {
      _pendingName = walletName;
      _pendingNetwork = network;
      _createForward = true;
      _createStep = _CreateStep.threshold;
    });
  }

  void _submitThreshold(int? threshold) {
    final name = _pendingName;
    final network = _pendingNetwork;
    if (name == null || network == null) return;
    unawaited(
      _submitCreate(
        CreateLobbyResult(
          keyName: name,
          thresholdHint: threshold,
          network: network,
        ),
      ),
    );
  }

  void _createStepBack() {
    setState(() {
      _createForward = false;
      _createStep = _CreateStep.walletName;
    });
  }

  Future<void> _submitCreate(CreateLobbyResult result) async {
    setState(() {
      _creating = true;
      _createError = null;
    });
    RemoteRecoveryLobbyHandle? unattached;
    try {
      final nostr = NostrContext.of(context);
      final identity = await nostr.ensureIdentity(context);
      if (identity == null || !mounted) return;
      final handle = await RemoteRecoveryPage.dispatchCreate(
        client: widget.nostrClient,
        identity: identity,
        result: result,
      );
      unattached = handle;
      if (!mounted) return;
      final encryptionKey = await SecureKeyProvider.getEncryptionKey();
      if (!mounted) return;
      setState(() => _attachHandle(handle, encryptionKey, isLeader: true));
      unattached = null;
    } catch (e) {
      if (!mounted) return;
      setState(() => _createError = '$e');
    } finally {
      // A lobby that never reached the page, because the unlock prompt was cancelled for
      // example, is closed here so it doesn't stay connected.
      unattached?.close();
      if (mounted) setState(() => _creating = false);
    }
  }

  Future<void> _watchFinished(RemoteRecoveryLobbyHandle handle) async {
    final outcome = await handle.awaitFinished();
    switch (outcome) {
      case RecoveryAwaitOutcome_Finished():
        if (!mounted) return;
        setState(() {
          _finishFailed = false;
          if (_sharesToSave == null && _saveBlockedReason == null) {
            _checkSave();
          }
        });
      case RecoveryAwaitOutcome_Cancelled():
      case RecoveryAwaitOutcome_Closed():
        return;
    }
  }

  void _onState(RecoveryLobbySnapshot snapshot) {
    if (!mounted) return;
    if (_isLeader && snapshot.state.leader != _myPubkey) {
      // Someone with the link published an earlier creation event naming another leader.
      // Nobody would accept this app's finish, so the recovery stops here.
      if (!_takenOver) {
        _takenOver = true;
        unawaited(_stopAfterTakeover());
      }
      return;
    }
    setState(() {
      _snapshot = snapshot;
      if (snapshot.state.finished != null &&
          _sharesToSave == null &&
          _saveBlockedReason == null) {
        _checkSave();
      }
    });
  }

  /// Works out, without saving anything, which of our shares the finished
  /// recovery would be saved with or why it must not be saved.
  void _checkSave() {
    // A share picked a moment ago changes which shares count, so the check waits for its post.
    if (_postsPending > 0) return;
    try {
      _sharesToSave = _handle!.sharesToSave();
    } catch (e) {
      final message = displayExceptionMessage(e);
      // The leader's finish can reach us a moment before the lobby has
      // recorded it, or while one of our shares is still being posted.
      // Both cases are checked again once they settle.
      if (message.contains('not finished yet') ||
          message.contains('still being posted')) {
        return;
      }
      _saveBlockedReason = message;
    }
  }

  bool _takenOver = false;

  Future<void> _stopAfterTakeover() async {
    _sub?.cancel();
    _finishFailedSub?.cancel();
    _handle?.close();
    await showDialog<void>(
      context: context,
      barrierDismissible: false,
      builder: (ctx) => AlertDialog(
        icon: const Icon(Icons.error_outline),
        title: const Text('Recovery taken over'),
        content: const Text(_leaderTakenOver),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(ctx).pop(),
            child: const Text('OK'),
          ),
        ],
      ),
    );
    if (mounted) Navigator.of(context).pop();
  }

  Future<void> _persist() async {
    if (_postsPending > 0) return;
    setState(() {
      _persisting = true;
      _error = null;
    });
    try {
      final finished = _snapshot?.state.finished;
      // Only a recovery of a wallet that's new to this app may replace the saved owner list.
      // For a wallet this app already had, the list may come from its keygen.
      final walletIsNew =
          finished != null &&
          widget.coord.getFrostKey(keyId: finished.accessStructureRef.keyId) ==
              null;
      final asref = await _handle!.persistRecovered(
        coord: widget.coord,
        encryptionKey: _encryptionKey!,
      );
      if (!mounted) return;
      setState(() => _recoveredRef = asref);
      await _topUpNonces(asref);
      if (!mounted) return;
      final accessStruct = widget.coord.getAccessStructure(asRef: asref);
      await setupCoordinationChannel(
        context,
        asRef: asref,
        participants: channelShareOwners(
          saved: _handle!.channelParticipants(),
          localShareIndices: [
            if (accessStruct != null)
              for (final d in accessStruct.devices())
                ?accessStruct.getDeviceShortShareIndex(deviceId: d),
          ],
          me: _myPubkey!,
        ),
        fromTranscript: walletIsNew,
      );
      if (!mounted) return;
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (!mounted) return;
        Navigator.of(context).pop(asref);
      });
    } catch (e) {
      if (!mounted) return;
      setState(() => _error = displayExceptionMessage(e));
    } finally {
      if (mounted) setState(() => _persisting = false);
    }
  }

  Future<void> _topUpNonces(AccessStructureRef asref) async {
    final accessStructure = widget.coord.getAccessStructure(asRef: asref);
    if (accessStructure == null) return;
    final devices = nonceTopUpDevices(
      accessStructureDevices: accessStructure.devices(),
      locallyConnected: widget.coord
          .deviceListState()
          .devices
          .map((d) => d.id)
          .toSet(),
    );
    if (devices.isEmpty) return;
    final nonceRequest = widget.coord.createNonceRequest(devices: devices);
    if (!nonceRequest.someNoncesRequested()) return;
    if (!mounted) return;
    await MaybeFullscreenDialog.show<bool>(
      context: context,
      child: NonceReplenishDialog(
        stream: widget.coord
            .replenishNonces(nonceRequest: nonceRequest, devices: devices)
            .toBehaviorSubject(),
        onCancel: () {
          widget.coord.cancelProtocol();
          Navigator.pop(context, false);
        },
      ),
    );
  }

  Future<void> _finish() async {
    final winning = _snapshot?.state.currentRecovery?.winningShareRefs;
    if (winning == null || winning.isEmpty) return;
    setState(() {
      _finishing = true;
      _error = null;
    });
    try {
      await _handle!.finish(shareRefs: winning);
    } catch (e) {
      if (!mounted) return;
      setState(() => _error = '$e');
    } finally {
      if (mounted) setState(() => _finishing = false);
    }
  }

  Future<void> _cancel() async {
    try {
      await _handle!.cancel();
    } catch (e) {
      if (mounted) setState(() => _error = '$e');
    }
  }

  Future<void> _leave() async {
    await _handle!.leave();
    if (!mounted) return;
    Navigator.of(context).pop();
  }

  Future<void> _loadShare() async {
    final pickShare = widget.pickShare;
    final result = pickShare != null
        ? await pickShare(context)
        : await MaybeFullscreenDialog.show<RemoteShareResult>(
            context: context,
            barrierDismissible: true,
            child: const RecoveryFlowWithDiscovery(
              recoveryContext: RecoveryContext.remoteLobby(),
            ),
          );
    if (result == null || !mounted) return;
    // The device holds the picked share from now on, so a save result worked out for its
    // earlier post no longer holds. Save stays hidden until the new post settles.
    setState(() {
      _postsPending += 1;
      _sharesToSave = null;
      _saveBlockedReason = null;
    });
    try {
      final post = sharePostFromRemoteResult(
        result,
        deviceNameOf: (id) => widget.coord.getDeviceName(id: id),
      );
      await _handle!.postShare(
        post: post,
        heldShare: switch (result) {
          RemoteShareResultDeviceShare(:final share) => share.heldShare,
          RemoteShareResultPhysicalBackup() => null,
        },
      );
      if (!mounted) return;
      setState(() {
        _error = null;
        _postedThisSession = true;
      });
    } catch (e) {
      if (!mounted) return;
      setState(() => _error = '$e');
    } finally {
      _postsPending -= 1;
    }
    // The leader may have finished while this share was being posted, and a post that failed
    // still replaced the device's older one. Check again now that the post has settled.
    if (_snapshot?.state.finished != null && _recoveredRef == null) {
      setState(() {
        _sharesToSave = null;
        _saveBlockedReason = null;
        _checkSave();
      });
    }
  }

  bool get _lobbyLive {
    if (_handle == null) return false;
    final s = _snapshot?.state;
    if (s != null && (s.cancelled || s.finished != null)) return false;
    return true;
  }

  MultiStepDialogScaffold _buildCreateStep(BuildContext context) {
    final theme = Theme.of(context);
    final errorText = _createError == null
        ? null
        : Padding(
            padding: const EdgeInsets.only(top: 16),
            child: Text(
              _createError!,
              style: TextStyle(color: theme.colorScheme.error),
            ),
          );
    switch (_createStep) {
      case _CreateStep.walletName:
        return MultiStepDialogScaffold(
          stepKey: 'recoveryWalletName',
          title: const Text('Wallet name'),
          showClose: true,
          forward: _createForward,
          reverseDuration: Duration.zero,
          body: SliverToBoxAdapter(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                EnterWalletNameView(
                  key: _nameKey,
                  initialWalletName: _pendingName,
                  initialBitcoinNetwork: _pendingNetwork,
                  intro:
                      'Enter the name of the wallet being recovered. '
                      "It's written on physical backups — if it's missing "
                      'or unreadable, choose another name.',
                  onChanged: (canSubmit) {
                    if (canSubmit != _nameCanSubmit) {
                      setState(() => _nameCanSubmit = canSubmit);
                    }
                  },
                  onSubmit: _submitWalletName,
                ),
                if (errorText != null) errorText,
              ],
            ),
          ),
          footer: Align(
            alignment: Alignment.centerRight,
            child: FilledButton(
              onPressed: _nameCanSubmit
                  ? () => _nameKey.currentState?.submit()
                  : null,
              child: const Text('Continue'),
            ),
          ),
        );
      case _CreateStep.threshold:
        return MultiStepDialogScaffold(
          stepKey: 'recoveryThreshold',
          title: const Text('Wallet Threshold (Optional)'),
          leading: IconButton(
            icon: const Icon(Icons.arrow_back_rounded),
            onPressed: _creating ? null : _createStepBack,
            tooltip: 'Back',
          ),
          forward: _createForward,
          reverseDuration: Duration.zero,
          body: SliverToBoxAdapter(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                EnterThresholdView(
                  key: _thresholdKey,
                  onSubmit: _submitThreshold,
                ),
                if (errorText != null) errorText,
              ],
            ),
          ),
          footer: Align(
            alignment: Alignment.centerRight,
            child: FilledButton.icon(
              onPressed: _creating
                  ? null
                  : () => _thresholdKey.currentState?.submit(),
              icon: _creating
                  ? const SizedBox(
                      width: 18,
                      height: 18,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Icon(Icons.arrow_forward_rounded),
              iconAlignment: IconAlignment.end,
              label: const Text('Create'),
            ),
          ),
        );
    }
  }

  @override
  Widget build(BuildContext context) {
    final handle = _handle;
    final onThresholdStep =
        handle == null && _createStep == _CreateStep.threshold;
    return PopScope(
      canPop:
          !_creating &&
          !_finishing &&
          !_persisting &&
          !_lobbyLive &&
          !onThresholdStep,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop && onThresholdStep && !_creating) {
          _createStepBack();
        }
      },
      child: SafeArea(
        child: AnimatedSwitcher(
          duration: Durations.medium2,
          child: handle == null
              ? KeyedSubtree(
                  key: const ValueKey('createStep'),
                  child: _buildCreateStep(context),
                )
              : KeyedSubtree(
                  key: const ValueKey('lobbyStep'),
                  child: RecoveryLobbyView(
                    snapshot: _snapshot,
                    isLeader: _isLeader,
                    myPubkey: _myPubkey!,
                    inviteLink: handle.inviteLink(),
                    finishing: _finishing,
                    persisting: _persisting,
                    error: _error,
                    recoveredRef: _recoveredRef,
                    finishFailed: _finishFailed,
                    cancelReason: handle.cancelReason(),
                    onFinish: _finish,
                    onCancel: _cancel,
                    onLeave: _leave,
                    onLoadShare: _loadShare,
                    onSave: _persist,
                    sharesToSave: _sharesToSave,
                    saveBlockedReason: _saveBlockedReason,
                    postedThisSession: _postedThisSession,
                  ),
                ),
        ),
      ),
    );
  }
}

class CreateLobbyResult {
  final String keyName;
  final int? thresholdHint;
  final BitcoinNetwork network;

  const CreateLobbyResult({
    required this.keyName,
    required this.thresholdHint,
    required this.network,
  });
}
