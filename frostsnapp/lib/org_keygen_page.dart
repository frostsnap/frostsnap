import 'dart:async';
import 'dart:math';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/async_action_button.dart';
import 'package:frostsnap/choice_card.dart';
import 'package:frostsnap/join_link.dart';
import 'package:frostsnap/nostr_chat/channel_setup.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/invite_widgets.dart';
import 'package:frostsnap/device_setup_step.dart';
import 'package:frostsnap/fullscreen_dialog_scaffold.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/hex.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/network_advanced_options.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/keygen.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/keygen_run.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_keygen.dart';
import 'package:frostsnap/threshold_selector.dart';
import 'package:frostsnap/wallet_create.dart'
    show LargeCircularProgressIndicator;
import 'package:sliver_tools/sliver_tools.dart';

extension _ResolvedKeygenDeviceCount on ResolvedKeygen {
  int totalDeviceCount() =>
      participants.fold(0, (sum, p) => sum + p.devices.length);
}

// =============================================================================
// Steps
// =============================================================================

enum OrgKeygenStep { walletType, nameWallet }

enum LobbyAndKeygenStep {
  lobby,
  review,
  acceptKeygenDecision,
  acceptKeygenAwaiting,
  acceptKeygenVerify,
}

/// Result popped by `OrgKeygenPage`; `null` means cancelled/backed out.
sealed class WalletTypeChoice {
  const WalletTypeChoice();
}

final class WalletTypeChoicePersonal extends WalletTypeChoice {
  const WalletTypeChoicePersonal();
}

final class WalletTypeChoiceOrganisation extends WalletTypeChoice {
  const WalletTypeChoiceOrganisation(this.accessStructureRef);
  final AccessStructureRef accessStructureRef;
}

/// Pre-lobby controller. Host-only after the joiner path moved to
/// the universal `JoinLinkPage` in `wallet_add.dart` — participants
/// enter via that page, not through this one.
class OrgKeygenController extends ChangeNotifier {
  OrgKeygenController({required this.connect});

  /// Reaches the relays. Called only for a group wallet, so a personal wallet never depends
  /// on relay settings or a connection.
  final Future<NostrClient> Function() connect;

  OrgKeygenStep _step = OrgKeygenStep.walletType;
  OrgKeygenStep get step => _step;

  bool _isAnimationForward = true;
  bool get isAnimationForward => _isAnimationForward;

  final nameController = TextEditingController();

  String get walletName => nameController.text.trim();
  bool get nameValid => walletName.isNotEmpty && walletName.length <= 15;

  /// Host-side network selection (developer-mode only). Defaults to
  /// mainnet; feeds into `key_purpose_bitcoin(network)` when creating
  /// the lobby.
  BitcoinNetwork _network = BitcoinNetwork.bitcoin;
  BitcoinNetwork get network => _network;
  void setNetwork(BitcoinNetwork n) {
    _network = n;
    notifyListeners();
  }

  void chosePersonal(BuildContext context) {
    Navigator.of(context).pop(const WalletTypeChoicePersonal());
  }

  void choseOrganisation() {
    _isAnimationForward = true;
    _step = OrgKeygenStep.nameWallet;
    notifyListeners();
  }

  /// Awaits `createRemoteLobby`. Returns the handle on success; null
  /// on failure (caller decides whether to surface the error).
  Future<RemoteLobbyHandle?> openLobbyAsHost({
    required NostrIdentity identity,
  }) async {
    if (!nameValid) return null;
    try {
      final nostrClient = await connect();
      return await nostrClient.createRemoteLobby(
        identity: identity,
        keyName: walletName,
        purpose: keyPurposeBitcoin(network: _network),
      );
    } catch (_) {
      return null;
    }
  }

  void back(BuildContext context) {
    switch (_step) {
      case OrgKeygenStep.walletType:
        Navigator.of(context).pop();
        return;
      case OrgKeygenStep.nameWallet:
        _step = OrgKeygenStep.walletType;
    }
    _isAnimationForward = false;
    notifyListeners();
  }

  @override
  void dispose() {
    nameController.dispose();
    super.dispose();
  }
}

/// Owns a live lobby and its remote keygen sub-flow.
class LobbyAndKeygenController extends ChangeNotifier {
  LobbyAndKeygenController({
    required this.handle,
    required this.isHost,
    required this.walletName,
    DeviceSetupController? deviceSetup,
    Stream<LobbySnapshot>? stateStream,
  }) : _myPubkey = handle.myPubkey(),
       deviceSetup = deviceSetup ?? DeviceSetupController() {
    this.deviceSetup.addListener(notifyListeners);
    _stateSub = (stateStream ?? handle.subState().watch()).listen(
      applyLobbySnapshot,
    );
  }

  final RemoteLobbyHandle handle;
  final bool isHost;
  final String walletName;

  final PublicKey _myPubkey;
  PublicKey get myPubkey => _myPubkey;

  LobbyAndKeygenStep _step = LobbyAndKeygenStep.lobby;
  LobbyAndKeygenStep get step => _step;

  bool _isAnimationForward = true;
  bool get isAnimationForward => _isAnimationForward;

  /// Async keygen work can resume after the page has been dismissed.
  bool _disposed = false;

  LobbySnapshot? _snapshot;
  LobbyState? get lobbyState => _snapshot?.state;
  StreamSubscription<LobbySnapshot>? _stateSub;

  String? _thresholdNotice;
  String? get thresholdNotice => _thresholdNotice;

  void clearThresholdNotice() {
    if (_thresholdNotice != null) {
      _thresholdNotice = null;
      notifyListeners();
    }
  }

  @visibleForTesting
  void applyLobbySnapshot(LobbySnapshot snapshot) {
    final prevPending = _pendingThreshold;
    _snapshot = snapshot;
    final total = totalDevices;
    final reviewedGroupChanged =
        _reviewedGroup != null && _signingGroup != _reviewedGroup;
    final thresholdExceeded = prevPending != null && total < prevPending;
    if (_step == LobbyAndKeygenStep.review &&
        (reviewedGroupChanged || thresholdExceeded)) {
      _clampPendingThreshold();
      _reviewedGroup = null;
      _isAnimationForward = false;
      _step = LobbyAndKeygenStep.lobby;
      _thresholdNotice =
          'Participants changed. Review the signing group and threshold '
          'again before you start.';
    } else {
      _clampPendingThreshold();
    }
    notifyListeners();
  }

  /// Names/avatars from the snapshot's runner-owned member block —
  /// the lobby state deliberately carries no profiles.
  NostrProfile? profileOf(PublicKey pk) => _snapshot?.profileOf(pk);

  /// Shared with `_DeviceSetupDialog` so typed names + upgrade state
  /// survive across dialog close / reopen. Owned by this controller —
  /// the dialog merely subscribes for rebuilds.
  final DeviceSetupController deviceSetup;

  /// Host-side local threshold choice. Never published on its own —
  /// only put on the wire as part of `StartKeygen`.
  int? _pendingThreshold;

  /// [_signingGroup] as it was when the host opened the review step.
  String? _reviewedGroup;

  /// Who is in the signing group and with which devices. A member who
  /// swaps a device registers again, which changes their register event,
  /// so a same-sized group with different devices still counts as changed.
  String get _signingGroup {
    final s = _snapshot?.state;
    if (s == null) return '';
    String hexOf(List<int> bytes) =>
        bytes.map((b) => b.toRadixString(16).padLeft(2, '0')).join();
    final entries = [
      for (final p in s.participants.values)
        if (!_excluded.contains(p.pubkey))
          '${hexOf(p.pubkey.field0)}:'
              '${p.registerEventId == null ? '' : hexOf(p.registerEventId!.field0)}:'
              '${p.devices.map((d) => hexOf(d.deviceId.field0)).join(',')}',
    ]..sort();
    return entries.join('|');
  }

  /// Host-side deselection set; self-exclusion is rejected.
  final Set<PublicKey> _excluded = {};

  bool isExcluded(PublicKey pk) => _excluded.contains(pk);

  void setIncluded(PublicKey pk, bool included) {
    if (pk == _myPubkey) return;
    final changed = included ? _excluded.remove(pk) : _excluded.add(pk);
    if (changed) {
      _clampPendingThreshold();
      notifyListeners();
    }
  }

  void _clampPendingThreshold() {
    final total = totalDevices;
    if (_pendingThreshold == null) return;
    if (total <= 0) {
      _pendingThreshold = 1;
    } else {
      _pendingThreshold = _pendingThreshold!.clamp(1, total);
    }
  }

  int get totalDevices {
    final s = _snapshot?.state;
    if (s == null) return 0;
    return s.participants.values.fold(0, (sum, p) {
      if (_excluded.contains(p.pubkey)) return sum;
      return sum + p.devices.length;
    });
  }

  int get recommendedThreshold {
    final total = totalDevices;
    if (total <= 1) return 1;
    return max((total * 2 / 3).ceil(), 1).clamp(1, total);
  }

  int get displayThreshold => (_pendingThreshold ?? recommendedThreshold).clamp(
    1,
    max(totalDevices, 1),
  );

  void setPendingThreshold(int v) {
    _pendingThreshold = v.clamp(1, max(totalDevices, 1));
    notifyListeners();
  }

  /// Every member the host still includes has registered their devices. A member the host
  /// excluded doesn't count, so someone who only announced themselves can't hold the lobby up.
  bool get includedAllReady {
    final s = _snapshot?.state;
    if (s == null) return false;
    final included = s.participants.values
        .where((p) => !_excluded.contains(p.pubkey))
        .toList();
    return included.isNotEmpty &&
        included.every((p) => p.status == ParticipantStatus.ready);
  }

  /// Set when this app created the lobby but the lobby names another key as its host. That
  /// happens when someone with the link published an earlier creation event. Nobody else
  /// would accept this app's start, so the lobby has to stop.
  bool get hostTakenOver {
    final initiator = _snapshot?.state.initiator;
    return isHost && initiator != null && initiator != _myPubkey;
  }

  bool get meIsReady {
    final s = _snapshot?.state;
    if (s == null) return false;
    return s.participants.values.any(
      (p) => p.pubkey == _myPubkey && p.status == ParticipantStatus.ready,
    );
  }

  Future<void> markReady(List<({DeviceId id, String name})> devices) async {
    final regs = devices
        .map(
          (d) => DeviceRegistration(
            deviceId: d.id,
            name: d.name,
            kind: DeviceKind.frostsnap,
          ),
        )
        .toList();
    await handle.markReady(devices: regs);
  }

  void goToReview() {
    if (!includedAllReady) return;
    _thresholdNotice = null;
    _pendingThreshold ??= recommendedThreshold;
    _reviewedGroup = _signingGroup;
    _isAnimationForward = true;
    _step = LobbyAndKeygenStep.review;
    notifyListeners();
  }

  void goToAcceptKeygenDecision() {
    _ensureLocalDevicesComputed();
    if (_step == LobbyAndKeygenStep.acceptKeygenDecision) return;
    _isAnimationForward = true;
    _step = LobbyAndKeygenStep.acceptKeygenDecision;
    notifyListeners();
  }

  /// Local transition after ack publish or when relay state already has our ack.
  void goToAcceptKeygenAwaiting() {
    _ensureLocalDevicesComputed();
    if (_step == LobbyAndKeygenStep.acceptKeygenAwaiting) return;
    _isAnimationForward = true;
    _step = LobbyAndKeygenStep.acceptKeygenAwaiting;
    notifyListeners();
  }

  void _ensureLocalDevicesComputed() {
    if (_localDevices.isEmpty) {
      _localDevices = _computeLocalDevices();
    }
  }

  void goToAcceptKeygenVerify() {
    if (_step == LobbyAndKeygenStep.acceptKeygenVerify) return;
    _isAnimationForward = true;
    _step = LobbyAndKeygenStep.acceptKeygenVerify;
    notifyListeners();
  }

  bool get isOnAcceptKeygenStep =>
      _step == LobbyAndKeygenStep.acceptKeygenDecision ||
      _step == LobbyAndKeygenStep.acceptKeygenAwaiting ||
      _step == LobbyAndKeygenStep.acceptKeygenVerify;

  final Set<PublicKey> _verified = {};
  Set<PublicKey> get verifiedParticipants => _verified;

  void toggleVerified(PublicKey pk, bool ok) {
    final changed = ok ? _verified.add(pk) : _verified.remove(pk);
    if (changed) notifyListeners();
  }

  bool _confirming = false;
  bool get confirming => _confirming;

  List<DeviceId> _localDevices = const [];
  List<DeviceId> get localDevices => _localDevices;

  List<DeviceId> _computeLocalDevices() {
    final s = _snapshot?.state;
    final pending = s?.keygen;
    if (pending == null) return const [];
    for (final p in pending.participants) {
      if (p.pubkey == _myPubkey) {
        return p.devices.map((d) => d.deviceId).toList(growable: false);
      }
    }
    return const [];
  }

  Future<RemoteKeygenResult?> confirmMatch({
    required SymmetricKey encryptionKey,
  }) async {
    final session = _keygenSession;
    if (session == null || _confirming) return null;
    _confirming = true;
    notifyListeners();
    try {
      return await session.confirmMatch(encryptionKey: encryptionKey);
    } finally {
      _confirming = false;
      notifyListeners();
    }
  }

  bool _keygenCancelled = false;
  bool get keygenCancelled => _keygenCancelled;
  String? _keygenError;
  String? get keygenError => _keygenError;

  /// Local-only teardown; no protocol message is published. Cancels both an
  /// active keygen session and any pending `awaitKeygenReady()` wait.
  void cancelKeygen() {
    _keygenCancelled = true;
    _keygenSession?.cancel();
    handle.close();
    notifyListeners();
  }

  /// Host-only. Publish `StartKeygen`.
  Future<void> startKeygen() async {
    final s = _snapshot?.state;
    if (s == null) throw StateError('no lobby state yet');
    final selected = <SelectedCoordinator>[];
    var selectedDeviceCount = 0;
    for (final p in s.participants.values) {
      if (p.status != ParticipantStatus.ready) continue;
      if (_excluded.contains(p.pubkey)) continue;
      final regId = p.registerEventId;
      if (regId == null) continue;
      if (p.devices.isEmpty) continue;
      selected.add(
        SelectedCoordinator(pubkey: p.pubkey, registerEventId: regId),
      );
      selectedDeviceCount += p.devices.length;
    }
    if (selected.isEmpty || selectedDeviceCount < 1) {
      throw StateError('no Ready participants to include');
    }
    final threshold = (_pendingThreshold ?? recommendedThreshold).clamp(
      1,
      selectedDeviceCount,
    );
    _pendingThreshold = threshold;
    await handle.startKeygen(threshold: threshold, selected: selected);
  }

  Future<void> ackKeygen() async {
    final s = _snapshot?.state;
    if (s == null || s.keygen == null) {
      throw StateError('no pending keygen to ack');
    }
    await handle.ackKeygen(startKeygenEventId: s.keygen!.keygenEventId);
    goToAcceptKeygenAwaiting();
  }

  Future<void> cancelLobby() => handle.cancel();

  bool _left = false;

  Future<void> leaveLobby() {
    _left = true;
    return handle.leave();
  }

  bool back() {
    switch (_step) {
      case LobbyAndKeygenStep.lobby:
      case LobbyAndKeygenStep.acceptKeygenDecision:
      case LobbyAndKeygenStep.acceptKeygenAwaiting:
      case LobbyAndKeygenStep.acceptKeygenVerify:
        return false;
      case LobbyAndKeygenStep.review:
        _reviewedGroup = null;
        _isAnimationForward = false;
        _step = LobbyAndKeygenStep.lobby;
        notifyListeners();
        return true;
    }
  }

  RemoteKeygenSessionHandle? _keygenSession;
  RemoteKeygenSessionHandle? get keygenSession => _keygenSession;

  KeyGenState? _keygenState;
  KeyGenState? get keygenState => _keygenState;

  StreamSubscription<KeyGenState>? _keygenStateSub;

  bool _keygenStarting = false;

  Future<void> startKeygenCeremony() async {
    if (_keygenStarting || _keygenSession != null || _disposed) return;
    _keygenStarting = true;
    _keygenCancelled = false;
    _keygenError = null;
    notifyListeners();
    try {
      final args = await handle.awaitKeygenReady();
      if (_disposed || _keygenCancelled) return;
      final session = await coord.startRemoteKeygen(args: args);
      if (_disposed || _keygenCancelled) {
        session.cancel();
        return;
      }
      _keygenSession = session;
      _keygenStateSub = session.subState().watch().listen((state) {
        if (_disposed) return;
        _keygenState = state;
        notifyListeners();
      });
      notifyListeners();
    } catch (e) {
      if (!_disposed && !_keygenCancelled) {
        _keygenError = '$e';
        notifyListeners();
      }
    } finally {
      _keygenStarting = false;
    }
  }

  @override
  void notifyListeners() {
    if (_disposed) return;
    super.notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    _keygenCancelled = true;
    _keygenStateSub?.cancel();
    _keygenSession?.cancel();
    _stateSub?.cancel();
    if (!isHost && !_left && keygenState?.finished == null) {
      // A joiner who closes the page leaves, so the host doesn't wait on them.
      unawaited(
        handle.leave().then((_) {}, onError: (_) {}).whenComplete(handle.close),
      );
    } else {
      handle.close();
    }
    deviceSetup.removeListener(notifyListeners);
    deviceSetup.dispose();
    super.dispose();
  }
}

// =============================================================================
// Page
// =============================================================================

class OrgKeygenPage extends StatefulWidget {
  const OrgKeygenPage({super.key, required this.connect});

  /// See [OrgKeygenController.connect].
  final Future<NostrClient> Function() connect;

  @override
  State<OrgKeygenPage> createState() => _OrgKeygenPageState();

  /// Joiner entrypoint used by the universal `JoinLinkPage` dispatcher
  /// in `wallet_add.dart`. Handles the identity gate, keygen
  /// link parse, `NostrClient.joinRemoteLobby`, and pushes
  /// [LobbyAndKeygenPage] as joiner. Returns the popped
  /// [AccessStructureRef], or null on cancellation.
  ///
  /// Progress state (spinner / error text) stays on the caller's
  /// `JoinLinkPage`; this method only owns the ceremony wiring.
  static Future<AccessStructureRef?> dispatchKeygenJoin({
    required BuildContext context,
    required NostrClient nostrClient,
    required String link,
  }) async {
    final nostr = NostrContext.of(context);
    final identity = await nostr.ensureIdentity(context);
    if (identity == null || !context.mounted) return null;
    final handle = await nostrClient.joinRemoteLobby(
      identity: identity,
      invite: parseKeygenLink(link: link),
    );
    if (handle == null) throw const LobbyNotFound();
    if (!context.mounted) {
      handle.close();
      return null;
    }
    return MaybeFullscreenDialog.show<AccessStructureRef>(
      context: context,
      barrierDismissible: false,
      child: LobbyAndKeygenPage(handle: handle, isHost: false, walletName: ''),
    );
  }
}

class _OrgKeygenPageState extends State<OrgKeygenPage> {
  late final OrgKeygenController _ctrl;

  @override
  void initState() {
    super.initState();
    _ctrl = OrgKeygenController(connect: widget.connect);
    _ctrl.addListener(_onUpdate);
  }

  @override
  void dispose() {
    _ctrl.removeListener(_onUpdate);
    _ctrl.dispose();
    super.dispose();
  }

  void _onUpdate() {
    if (mounted) setState(() {});
  }

  Future<void> _submitName() async {
    final nostr = NostrContext.of(context);
    final identity = await nostr.ensureIdentity(context);
    if (identity == null || !mounted) return;
    final handle = await _ctrl.openLobbyAsHost(identity: identity);
    if (handle == null) return;
    if (!mounted) {
      handle.close();
      return;
    }
    final asRef = await MaybeFullscreenDialog.show<AccessStructureRef>(
      context: context,
      barrierDismissible: false,
      child: LobbyAndKeygenPage(
        handle: handle,
        isHost: true,
        walletName: _ctrl.walletName,
      ),
    );
    if (!mounted) return;
    Navigator.of(
      context,
    ).pop(asRef == null ? null : WalletTypeChoiceOrganisation(asRef));
  }

  @override
  Widget build(BuildContext context) {
    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop) _ctrl.back(context);
      },
      child: SafeArea(child: _buildStep(context)),
    );
  }

  MultiStepDialogScaffold _buildStep(BuildContext context) {
    switch (_ctrl.step) {
      case OrgKeygenStep.walletType:
        return _buildWalletTypeStep(context);
      case OrgKeygenStep.nameWallet:
        return _buildNameStep(context);
    }
  }

  Widget _backLeading() => IconButton(
    icon: const Icon(Icons.arrow_back_rounded),
    onPressed: () => _ctrl.back(context),
    tooltip: 'Back',
  );

  MultiStepDialogScaffold _buildWalletTypeStep(BuildContext context) {
    return MultiStepDialogScaffold(
      stepKey: OrgKeygenStep.walletType,
      title: const Text('Who is this for?'),
      leading: _backLeading(),
      forward: _ctrl.isAnimationForward,
      body: SliverToBoxAdapter(
        child: Column(
          spacing: 12,
          children: [
            ChoiceCard(
              icon: Icons.person_rounded,
              title: 'Just me',
              subtitle:
                  'A personal wallet. You visit your devices in person to sign.',
              onTap: () => _ctrl.chosePersonal(context),
            ),
            ChoiceCard(
              icon: Icons.groups_rounded,
              title: 'A group of us',
              subtitle:
                  'A shared wallet with other participants. You can each be in a different place.',
              emphasized: true,
              onTap: () => _ctrl.choseOrganisation(),
            ),
          ],
        ),
      ),
    );
  }

  MultiStepDialogScaffold _buildNameStep(BuildContext context) {
    final devMode =
        SettingsContext.of(context)?.settings.isInDeveloperMode() ?? false;
    final canSubmit = _ctrl.nameValid;
    return MultiStepDialogScaffold(
      stepKey: OrgKeygenStep.nameWallet,
      title: const Text('Name this wallet'),
      subtitle: 'All wallet participants will see this name.',
      leading: _backLeading(),
      forward: _ctrl.isAnimationForward,
      body: SliverToBoxAdapter(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            TextField(
              autofocus: true,
              controller: _ctrl.nameController,
              decoration: const InputDecoration(
                border: OutlineInputBorder(),
                hintText: 'e.g. Acme Treasury',
                errorMaxLines: 2,
              ),
              maxLength: 15,
              textCapitalization: TextCapitalization.words,
              onChanged: (_) => _ctrl.bump(),
              onSubmitted: (_) {
                if (canSubmit) unawaited(_submitName());
              },
            ),
            if (devMode)
              NetworkAdvancedOptions(
                selected: _ctrl.network,
                onChanged: _ctrl.setNetwork,
              ),
          ],
        ),
      ),
      footer: Align(
        alignment: Alignment.centerRight,
        child: FilledButton.icon(
          onPressed: canSubmit ? () => unawaited(_submitName()) : null,
          icon: const Icon(Icons.arrow_forward_rounded),
          iconAlignment: IconAlignment.end,
          label: const Text('Next'),
        ),
      ),
    );
  }
}

// =============================================================================
// Lobby + Keygen page (post-handle-acquisition)
// =============================================================================

/// What a member hears when the keygen lobby stops, for each reason the lobby gives.
String lobbyCancelledMessage(CancelReason? reason) {
  const next = 'You can start a new session or join a different invite.';
  return switch (reason) {
    CancelReason.hostCancelled =>
      'The host cancelled this keygen session. $next',
    CancelReason.selectedMemberLeft =>
      'A member the host chose left after the keygen started, so this keygen '
          'session stopped. $next',
    CancelReason.hostEquivocated =>
      'The host sent two conflicting starts, so this keygen session stopped '
          'to keep every member on the same keygen. $next',
    null => 'This keygen session stopped. $next',
  };
}

/// Lobby/review/accept-keygen flow. Pops with [AccessStructureRef] on success.
class LobbyAndKeygenPage extends StatefulWidget {
  const LobbyAndKeygenPage({
    super.key,
    required this.handle,
    required this.isHost,
    required this.walletName,
    @visibleForTesting this.deviceSetup,
    @visibleForTesting this.stateStream,
  });

  final RemoteLobbyHandle handle;
  final bool isHost;
  final String walletName;
  final DeviceSetupController? deviceSetup;
  final Stream<LobbySnapshot>? stateStream;

  @override
  State<LobbyAndKeygenPage> createState() => _LobbyAndKeygenPageState();
}

class _LobbyAndKeygenPageState extends State<LobbyAndKeygenPage> {
  late final LobbyAndKeygenController _ctrl;
  bool _reactedToCancel = false;
  bool _reactedToPendingKeygen = false;

  FullscreenActionDialogController? _fullscreenController;

  /// `keygenState.sessionAcks` grows monotonically; this set dedupes
  /// per-ack `removeActionNeeded` calls.
  final Set<DeviceId> _ackedForwardedToDialog = <DeviceId>{};

  bool _popped = false;
  bool _popping = false;

  bool _verifyTransitionInFlight = false;

  bool _remoteFinalizeInFlight = false;

  bool _ceremonyStarted = false;

  @override
  void initState() {
    super.initState();
    _ctrl = LobbyAndKeygenController(
      handle: widget.handle,
      isHost: widget.isHost,
      walletName: widget.walletName,
      deviceSetup: widget.deviceSetup,
      stateStream: widget.stateStream,
    );
    _ctrl.addListener(_onUpdate);
    _ctrl.addListener(_watchForCancellation);
    _ctrl.addListener(_watchForPendingKeygen);
    _ctrl.addListener(_onAcceptKeygenChanged);
  }

  void _onUpdate() {
    if (mounted) setState(() {});
  }

  void _watchForCancellation() {
    if (_reactedToCancel) return;
    if (_ctrl.hostTakenOver) {
      _reactedToCancel = true;
      WidgetsBinding.instance.addPostFrameCallback((_) async {
        if (!mounted) return;
        await showDialog<void>(
          context: context,
          barrierDismissible: false,
          builder: (ctx) => AlertDialog(
            icon: const Icon(Icons.error_outline),
            title: const Text('Lobby taken over'),
            content: const Text(
              'Another key claimed this lobby as its host, so the lobby has '
              'to stop. Start a new lobby.',
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.of(ctx).pop(),
                child: const Text('OK'),
              ),
            ],
          ),
        );
        if (mounted) Navigator.of(context).pop();
      });
      return;
    }
    final state = _ctrl.lobbyState;
    if (state == null || !state.cancelled) return;
    _reactedToCancel = true;
    WidgetsBinding.instance.addPostFrameCallback((_) async {
      if (!mounted) return;
      final reason = widget.handle.cancelReason();
      // A host who cancelled knows why. A member leaving is news to the host too.
      if (!_ctrl.isHost || reason == CancelReason.selectedMemberLeft) {
        await showDialog<void>(
          context: context,
          barrierDismissible: false,
          builder: (ctx) => AlertDialog(
            icon: const Icon(Icons.cancel_outlined),
            title: const Text('Lobby cancelled'),
            content: Text(lobbyCancelledMessage(reason)),
            actions: [
              TextButton(
                onPressed: () => Navigator.of(ctx).pop(),
                child: const Text('OK'),
              ),
            ],
          ),
        );
      }
      if (!mounted) return;
      Navigator.of(context).pop();
    });
  }

  void _watchForPendingKeygen() {
    if (_reactedToPendingKeygen) return;
    final state = _ctrl.lobbyState;
    final pending = state?.keygen;
    if (pending == null) return;
    if (!pending.includes(pubkey: _ctrl.myPubkey)) return;
    _reactedToPendingKeygen = true;
    // If we've already acked (e.g. page rebuilt after relay-echo of our
    // own AckKeygen), skip the decision step and go straight to awaiting.
    final iAmAcked = pending.acked.any((pk) => pk == _ctrl.myPubkey);
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      if (iAmAcked) {
        _ctrl.goToAcceptKeygenAwaiting();
      } else {
        _ctrl.goToAcceptKeygenDecision();
      }
    });
  }

  void _onAcceptKeygenChanged() {
    if (!mounted || _popped) return;
    final ctrl = _ctrl;

    if (ctrl.keygenCancelled) {
      _popped = true;
      unawaited(_dismissOverlayThenPop(null, null));
      return;
    }

    if (ctrl.step == LobbyAndKeygenStep.acceptKeygenAwaiting &&
        !_ceremonyStarted) {
      _ceremonyStarted = true;
      unawaited(ctrl.startKeygenCeremony());
    }

    // Edge-detect "should overlay be up?" against a predicate (NOT
    // stage equality), so a redundant notify doesn't reinstantiate.
    final shouldShowOverlay =
        ctrl.step == LobbyAndKeygenStep.acceptKeygenAwaiting &&
        ctrl.keygenState != null;
    final overlayUp = _fullscreenController != null;
    if (shouldShowOverlay && !overlayUp) {
      _fullscreenController = _buildFullscreenController(context);
    } else if (!shouldShowOverlay && overlayUp) {
      _maybeDisposeFullscreen();
    }

    final kgState = ctrl.keygenState;
    if (kgState == null) return;

    final fc = _fullscreenController;
    if (fc != null) {
      for (final id in kgState.sessionAcks) {
        if (_ackedForwardedToDialog.add(id)) {
          unawaited(fc.removeActionNeeded(id));
        }
      }
    }

    if (kgState.aborted != null) {
      _popped = true;
      unawaited(
        _dismissOverlayThenPop(null, null, stoppedBecause: kgState.aborted),
      );
      return;
    }

    if (kgState.finished != null && !_popped && !_remoteFinalizeInFlight) {
      unawaited(_dismissOverlayThenPop(kgState.finished, null));
      return;
    }

    final localDevices = ctrl.localDevices;
    final ackedSet = kgState.sessionAcks.toSet();
    final allLocalAcked =
        localDevices.isNotEmpty && localDevices.every(ackedSet.contains);
    if (kgState.sessionHash != null &&
        allLocalAcked &&
        ctrl.step == LobbyAndKeygenStep.acceptKeygenAwaiting &&
        !_verifyTransitionInFlight) {
      _verifyTransitionInFlight = true;
      unawaited(_transitionToVerify());
    }
  }

  Future<void> _transitionToVerify() async {
    await _fullscreenController?.awaitDismissed();
    if (!mounted || _popped) return;
    _ctrl.goToAcceptKeygenVerify();
  }

  void _maybeDisposeFullscreen() {
    final fc = _fullscreenController;
    if (fc == null) return;
    _fullscreenController = null;
    fc.dispose();
  }

  /// Overlay route lives on the root navigator and would orphan
  /// above a popped child dialog. `dispose()` alone doesn't dismiss
  /// it — must `clearAllActionsNeeded` first.
  Future<void> _dismissOverlayThenPop(
    AccessStructureRef? result,
    List<ChannelParticipant>? participants, {
    String? stoppedBecause,
  }) async {
    // Abort, finish and finalize can each get here. Only the first one pops.
    if (_popping) return;
    _popping = true;
    _popped = true;
    final fc = _fullscreenController;
    if (fc != null) {
      await fc.clearAllActionsNeeded();
      _maybeDisposeFullscreen();
    }
    if (!mounted) return;
    if (result != null && participants != null) {
      await _connectSigningChannel(result, participants);
      if (!mounted) return;
    }
    if (stoppedBecause != null) {
      // Tell the user why the ceremony ended, such as a save that failed and can't be retried.
      await showDialog<void>(
        context: context,
        builder: (ctx) => AlertDialog(
          icon: const Icon(Icons.error_outline),
          title: const Text('Key generation stopped'),
          content: Text(stoppedBecause),
          actions: [
            TextButton(
              onPressed: () => Navigator.of(ctx).pop(),
              child: const Text('OK'),
            ),
          ],
        ),
      );
      if (!mounted) return;
    }
    Navigator.of(context).pop(result);
  }

  Future<void> _connectSigningChannel(
    AccessStructureRef asRef,
    List<ChannelParticipant> participants,
  ) => setupCoordinationChannel(
    context,
    asRef: asRef,
    participants: participants,
    fromTranscript: true,
  );

  Future<void> _declineKeygen() async {
    final confirm = await showDialog<bool>(
      context: context,
      builder: (ctx) {
        final theme = Theme.of(ctx);
        return AlertDialog(
          icon: Icon(Icons.cancel_outlined, color: theme.colorScheme.error),
          title: const Text('Decline this keygen?'),
          content: const Text(
            'Declining is final. If the host wants to try again they '
            'will have to start a new session.',
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.of(ctx).pop(false),
              child: const Text('Back'),
            ),
            FilledButton(
              style: FilledButton.styleFrom(
                backgroundColor: theme.colorScheme.error,
                foregroundColor: theme.colorScheme.onError,
              ),
              onPressed: () => Navigator.of(ctx).pop(true),
              child: const Text('Decline'),
            ),
          ],
        );
      },
    );
    if (confirm != true || !mounted) return;
    try {
      await _ctrl.leaveLobby();
    } catch (_) {
      // Best-effort: if the publish failed (no relay reachable), still
      // pop the page so the user isn't stuck on the decision screen.
    }
    // Pop on both success and failure paths — `Leave` doesn't flip
    // `state.cancelled` for non-selected participants, so unlike the
    // host's CancelLobby we can't rely on `_watchForCancellation` to
    // unwind us. Same pattern as the lobby Leave button.
    if (mounted) Navigator.of(context).pop();
  }

  Future<void> _onCancelKeygenTapped() async {
    final confirm = await showDialog<bool>(
      context: context,
      builder: (ctx) {
        final theme = Theme.of(ctx);
        return AlertDialog(
          icon: const Icon(Icons.cancel_outlined),
          title: const Text('Cancel this keygen?'),
          content: const Text(
            'This stops the keygen on your side. Other participants will '
            'sit waiting until you tell them out-of-band.',
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.of(ctx).pop(false),
              child: const Text('Keep going'),
            ),
            FilledButton(
              style: FilledButton.styleFrom(
                backgroundColor: theme.colorScheme.error,
                foregroundColor: theme.colorScheme.onError,
              ),
              onPressed: () => Navigator.of(ctx).pop(true),
              child: const Text('Cancel keygen'),
            ),
          ],
        );
      },
    );
    if (confirm != true || !mounted) return;
    _ctrl.cancelKeygen();
  }

  Future<void> _confirmAndFinalize() async {
    _remoteFinalizeInFlight = true;
    try {
      final encryptionKey = await SecureKeyProvider.getEncryptionKey();
      final result = await _ctrl.confirmMatch(encryptionKey: encryptionKey);
      if (result != null) {
        await _dismissOverlayThenPop(
          result.accessStructureRef,
          result.participants,
        );
      }
    } catch (e) {
      _remoteFinalizeInFlight = false;
      if (!mounted) return;
      // A ceremony that ended explains itself in the dialog that closes the page.
      if (_ctrl.keygenState?.aborted != null) return;
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(
          content: Text(
            "The wallet couldn't be saved. ${displayExceptionMessage(e)}",
          ),
        ),
      );
    }
  }

  @override
  void dispose() {
    _ctrl.removeListener(_onUpdate);
    _ctrl.removeListener(_watchForCancellation);
    _ctrl.removeListener(_watchForPendingKeygen);
    _ctrl.removeListener(_onAcceptKeygenChanged);
    _maybeDisposeFullscreen();
    _ctrl.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) {
        if (didPop) return;
        _ctrl.back();
      },
      child: SafeArea(child: _buildStep(context)),
    );
  }

  MultiStepDialogScaffold _buildStep(BuildContext context) {
    switch (_ctrl.step) {
      case LobbyAndKeygenStep.lobby:
        return _buildLobbyStep(context);
      case LobbyAndKeygenStep.review:
        return _buildReviewStep(context);
      case LobbyAndKeygenStep.acceptKeygenDecision:
        return _buildAcceptDecisionStep(context);
      case LobbyAndKeygenStep.acceptKeygenAwaiting:
        return _buildAcceptAwaitingStep(context);
      case LobbyAndKeygenStep.acceptKeygenVerify:
        return _buildAcceptVerifyStep(context);
    }
  }

  MultiStepDialogScaffold _buildLobbyStep(BuildContext context) {
    final theme = Theme.of(context);
    final state = _ctrl.lobbyState;
    final channelReady = state != null && state.initiator != null;

    return MultiStepDialogScaffold(
      stepKey: LobbyAndKeygenStep.lobby,
      title: Text(state?.keyName ?? _ctrl.walletName),
      forward: _ctrl.isAnimationForward,
      // Exit must publish Cancel/Leave.
      subtitle: channelReady
          ? 'Add your devices while you wait for others to join.'
          : null,
      body: SliverToBoxAdapter(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (state != null &&
                state.keygen != null &&
                !state.keygen!.includes(pubkey: _ctrl.myPubkey))
              Card.filled(
                color: theme.colorScheme.surfaceContainerHighest,
                child: ListTile(
                  leading: Icon(
                    Icons.info_outline_rounded,
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                  title: Text(
                    'This round started without you',
                    style: theme.textTheme.titleSmall,
                  ),
                  subtitle: Text(
                    'The host chose a different set of participants. '
                    'You can close this lobby — there\'s nothing more to do here.',
                    style: theme.textTheme.bodySmall?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
                  trailing: TextButton(
                    onPressed: () => Navigator.of(context).pop(),
                    child: const Text('Close'),
                  ),
                ),
              ),
            if (_ctrl.thresholdNotice != null)
              Card.filled(
                margin: const EdgeInsets.only(bottom: 12),
                color: theme.colorScheme.secondaryContainer,
                child: ListTile(
                  leading: Icon(
                    Icons.warning_amber_rounded,
                    color: theme.colorScheme.onSecondaryContainer,
                  ),
                  title: Text(
                    _ctrl.thresholdNotice!,
                    style: theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onSecondaryContainer,
                    ),
                  ),
                  trailing: IconButton(
                    icon: const Icon(Icons.close, size: 18),
                    onPressed: _ctrl.clearThresholdNotice,
                    tooltip: 'Dismiss',
                  ),
                ),
              ),
            if (!channelReady)
              Padding(
                padding: const EdgeInsets.symmetric(vertical: 48),
                child: Column(
                  children: [
                    const CircularProgressIndicator(),
                    const SizedBox(height: 16),
                    Text(
                      'Connecting…',
                      style: theme.textTheme.bodyMedium?.copyWith(
                        color: theme.colorScheme.onSurfaceVariant,
                      ),
                    ),
                  ],
                ),
              )
            else ...[
              Row(
                children: [
                  Expanded(
                    child: Text(
                      'Participants',
                      style: theme.textTheme.labelLarge,
                    ),
                  ),
                  Text(
                    _ctrl.includedAllReady
                        ? 'All ready'
                        : '${state.participants.values.where((p) => p.status != ParticipantStatus.joining).length} of ${state.participants.length} ready',
                    style: theme.textTheme.labelLarge,
                  ),
                ],
              ),
              const SizedBox(height: 4),
              ..._participantRows(ctrl: _ctrl, state: state, readOnly: false),
              const SizedBox(height: 12),
              if (_ctrl.isHost)
                InviteTile(
                  onTap: () =>
                      showInviteDialog(context, _ctrl.handle.inviteLink()),
                ),
            ],
          ],
        ),
      ),
      footer: Row(
        children: [
          AsyncActionButton(
            onPressed: _ctrl.isHost
                ? _ctrl.cancelLobby
                : () async {
                    await _ctrl.leaveLobby();
                    if (context.mounted) Navigator.of(context).pop();
                  },
            style: FilledButton.styleFrom(
              backgroundColor: theme.colorScheme.error,
              foregroundColor: theme.colorScheme.onError,
            ),
            child: Text(_ctrl.isHost ? 'Cancel lobby' : 'Leave lobby'),
          ),
          const Spacer(),
          _LobbyPrimaryButton(ctrl: _ctrl),
        ],
      ),
    );
  }

  MultiStepDialogScaffold _buildReviewStep(BuildContext context) {
    final state = _ctrl.lobbyState;
    final total = _ctrl.totalDevices;
    return MultiStepDialogScaffold(
      stepKey: LobbyAndKeygenStep.review,
      title: const Text('Choose threshold'),
      leading: IconButton(
        icon: const Icon(Icons.arrow_back_rounded),
        onPressed: () => _ctrl.back(),
        tooltip: 'Back',
      ),
      forward: _ctrl.isAnimationForward,
      body: SliverToBoxAdapter(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            IgnorePointer(
              ignoring: !_ctrl.isHost,
              child: Opacity(
                opacity: _ctrl.isHost ? 1.0 : 0.75,
                child: ThresholdSelector(
                  threshold: _ctrl.displayThreshold.clamp(1, max(total, 1)),
                  totalDevices: max(total, 1),
                  recommendedThreshold: _ctrl.recommendedThreshold,
                  onChanged: (v) => _ctrl.setPendingThreshold(v),
                ),
              ),
            ),
            const SizedBox(height: 16),
            if (state != null)
              ..._participantRows(ctrl: _ctrl, state: state, readOnly: true),
          ],
        ),
      ),
      footer: Align(
        alignment: Alignment.centerRight,
        child: _ReviewPrimaryButton(ctrl: _ctrl),
      ),
    );
  }

  MultiStepDialogScaffold _buildAcceptDecisionStep(BuildContext context) {
    final theme = Theme.of(context);
    final state = _ctrl.lobbyState;
    final pending = state?.keygen;
    final keyName = state?.keyName ?? '';
    final purpose = state?.purpose;
    final network = purpose?.bitcoinNetwork();
    final showNetwork = network != null && !network.isMainnet();

    return MultiStepDialogScaffold(
      stepKey: LobbyAndKeygenStep.acceptKeygenDecision,
      title: const Text('Generate this key?'),
      forward: _ctrl.isAnimationForward,
      body: SliverToBoxAdapter(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            _AcceptInfoRow(
              icon: Icons.account_balance_wallet_rounded,
              label: 'Wallet',
              value: keyName,
            ),
            const SizedBox(height: 12),
            if (pending != null)
              _AcceptInfoRow(
                icon: Icons.security_rounded,
                label: 'Threshold',
                value:
                    '${pending.threshold} of ${pending.totalDeviceCount()} required to spend',
              ),
            if (showNetwork)
              Padding(
                padding: const EdgeInsets.only(top: 12),
                child: _AcceptInfoRow(
                  icon: Icons.dns_rounded,
                  label: 'Network',
                  value: network.name(),
                  valueColor: theme.colorScheme.error,
                ),
              ),
            const SizedBox(height: 24),
            Text('Participants', style: theme.textTheme.labelLarge),
            const SizedBox(height: 8),
            if (_ctrl.keygenError != null) ...[
              Card.filled(
                margin: const EdgeInsets.only(bottom: 12),
                color: theme.colorScheme.errorContainer,
                child: Padding(
                  padding: const EdgeInsets.all(12),
                  child: Text(
                    _ctrl.keygenError!,
                    style: theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onErrorContainer,
                    ),
                  ),
                ),
              ),
            ],
            if (state != null && pending != null)
              ..._ackParticipantRows(
                ctrl: _ctrl,
                state: state,
                pending: pending,
              ),
          ],
        ),
      ),
      footer: Row(
        children: [
          TextButton(
            onPressed: () => _declineKeygen(),
            style: TextButton.styleFrom(
              foregroundColor: theme.colorScheme.error,
            ),
            child: const Text('Decline'),
          ),
          const Spacer(),
          AsyncActionButton(
            onPressed: _ctrl.ackKeygen,
            icon: Icons.arrow_forward_rounded,
            child: const Text('Accept'),
          ),
        ],
      ),
    );
  }

  MultiStepDialogScaffold _buildAcceptAwaitingStep(BuildContext context) {
    final theme = Theme.of(context);
    final state = _ctrl.lobbyState;
    final pending = state?.keygen;
    final ackedCount = pending?.acked.length ?? 0;
    final total = pending?.participants.length ?? 0;
    final allAcked = total > 0 && ackedCount == total;
    final kg = _ctrl.keygenState;

    return MultiStepDialogScaffold(
      stepKey: LobbyAndKeygenStep.acceptKeygenAwaiting,
      title: const Text('Waiting on keygen'),
      subtitle: _statusLine(allAcked, ackedCount, total, kg),
      forward: _ctrl.isAnimationForward,
      body: SliverToBoxAdapter(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (pending != null)
              _ThresholdHero(
                threshold: pending.threshold,
                total: pending.totalDeviceCount(),
              ),
            const SizedBox(height: 12),
            if (_ctrl.keygenError != null) ...[
              Card.filled(
                margin: const EdgeInsets.only(bottom: 12),
                color: theme.colorScheme.errorContainer,
                child: Padding(
                  padding: const EdgeInsets.all(12),
                  child: Text(
                    _ctrl.keygenError!,
                    style: theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onErrorContainer,
                    ),
                  ),
                ),
              ),
            ],
            if (state != null && pending != null)
              ..._ackParticipantRows(
                ctrl: _ctrl,
                state: state,
                pending: pending,
              ),
          ],
        ),
      ),
      footer: Row(
        children: [
          TextButton(
            onPressed: _onCancelKeygenTapped,
            style: TextButton.styleFrom(
              foregroundColor: theme.colorScheme.error,
            ),
            child: const Text('Cancel keygen'),
          ),
          const Spacer(),
          if (allAcked && (kg == null || !kg.allAcks))
            Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: theme.colorScheme.primary,
                  ),
                ),
                const SizedBox(width: 12),
                Text(_spinnerLabel(kg), style: theme.textTheme.labelLarge),
              ],
            ),
        ],
      ),
    );
  }

  MultiStepDialogScaffold _buildAcceptVerifyStep(BuildContext context) {
    final theme = Theme.of(context);
    final state = _ctrl.lobbyState;
    final pending = state?.keygen;
    final me = _ctrl.myPubkey;
    final others = pending == null
        ? const <SelectedParticipant>[]
        : pending.participants.where((p) => p.pubkey != me).toList();
    final verified = _ctrl.verifiedParticipants;
    final allManuallyVerified = verified.length == others.length;
    final confirming = _ctrl.confirming;

    final ackedSet = (_ctrl.keygenState?.sessionAcks ?? const <DeviceId>[])
        .toSet();
    final readiness = <PublicKey, bool>{};
    if (pending != null) {
      for (final selected in pending.participants) {
        readiness[selected.pubkey] = selected.devices.every(
          (d) => ackedSet.contains(d.deviceId),
        );
      }
    }
    final allParticipantDevicesAcked = others.every(
      (p) => readiness[p.pubkey] == true,
    );
    final canContinue =
        allParticipantDevicesAcked && allManuallyVerified && !confirming;

    return MultiStepDialogScaffold(
      stepKey: LobbyAndKeygenStep.acceptKeygenVerify,
      title: const Text('Verify the security code'),
      subtitle:
          'Read the code below to each participant. Tick when their '
          'device shows the same.',
      forward: _ctrl.isAnimationForward,
      body: SliverToBoxAdapter(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (pending != null)
              Card.filled(
                child: Padding(
                  padding: const EdgeInsets.symmetric(
                    vertical: 12,
                    horizontal: 16,
                  ),
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Text(
                        '${pending.threshold}-of-${pending.totalDeviceCount()}',
                        style: theme.textTheme.labelLarge,
                      ),
                      Text(
                        _formatChecksum(_ctrl.keygenState?.sessionHash?.field0),
                        style: theme.textTheme.headlineLarge?.copyWith(
                          fontFamily: monospaceTextStyle.fontFamily,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            const SizedBox(height: 12),
            if (state != null && pending != null)
              ..._verifyChecklistRows(
                ctrl: _ctrl,
                state: state,
                pending: pending,
                verified: verified,
                readiness: readiness,
                enabled: !confirming,
                onToggle: _ctrl.toggleVerified,
              ),
          ],
        ),
      ),
      footer: Row(
        children: [
          TextButton(
            onPressed: confirming ? null : _onCancelKeygenTapped,
            style: TextButton.styleFrom(
              foregroundColor: theme.colorScheme.error,
            ),
            child: const Text('Cancel keygen'),
          ),
          const Spacer(),
          FilledButton.icon(
            onPressed: canContinue ? _confirmAndFinalize : null,
            icon: confirming
                ? const SizedBox(
                    width: 18,
                    height: 18,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Icon(Icons.check_rounded),
            label: const Text('Continue'),
          ),
        ],
      ),
    );
  }

  String _statusLine(
    bool allAcked,
    int ackedCount,
    int total,
    KeyGenState? kg,
  ) {
    if (!allAcked) return '$ackedCount of $total accepted';
    if (kg == null) return 'Everyone is in. Starting keygen…';
    if (kg.aborted != null) return 'Aborted';
    if (kg.finished != null) return 'Finalized.';
    if (kg.allAcks) return 'Confirm the code on this device.';
    if (kg.sessionHash != null) {
      return 'Verify the security code on every device, then confirm.';
    }
    if (!kg.allShares) {
      return 'Awaiting shares (${kg.gotShares.length}/${kg.devices.length})…';
    }
    return 'Verifying with all participants…';
  }

  String _spinnerLabel(KeyGenState? kg) {
    if (kg == null) return 'Starting keygen…';
    if (!kg.allShares) return 'Awaiting shares…';
    if (kg.sessionHash == null) return 'Verifying…';
    return 'Awaiting acks…';
  }

  String _formatChecksum(List<int>? sessionHashBytes) {
    final bytes = sessionHashBytes != null && sessionHashBytes.length >= 4
        ? sessionHashBytes.sublist(0, 4)
        : <int>[0, 0, 0, 0];
    return toSpacedHex(Uint8List.fromList(bytes));
  }

  FullscreenActionDialogController _buildFullscreenController(
    BuildContext context,
  ) {
    final localDevices = _ctrl.localDevices;
    return FullscreenActionDialogController(
      context: context,
      devices: localDevices,
      title: 'Security Check',
      body: (context) => ListenableBuilder(
        listenable: _ctrl,
        builder: (context, _) {
          final theme = Theme.of(context);
          final pending = _ctrl.lobbyState?.keygen;
          final sessionHash = _ctrl.keygenState?.sessionHash;
          return Column(
            crossAxisAlignment: CrossAxisAlignment.center,
            spacing: 12,
            children: [
              const Text(
                'Check that this code is identical and matches on every device',
                textAlign: TextAlign.center,
              ),
              Card.filled(
                child: Padding(
                  padding: const EdgeInsets.all(16),
                  child: AnimatedCrossFade(
                    firstChild: const Padding(
                      padding: EdgeInsets.all(8),
                      child: Column(
                        mainAxisSize: MainAxisSize.min,
                        spacing: 12,
                        children: [
                          CircularProgressIndicator(),
                          Text('This can take a few seconds...'),
                        ],
                      ),
                    ),
                    secondChild: pending == null
                        ? const SizedBox.shrink()
                        : Column(
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Text(
                                '${pending.threshold}-of-${pending.totalDeviceCount()}',
                                style: theme.textTheme.labelLarge,
                              ),
                              Text(
                                _formatChecksum(sessionHash?.field0),
                                style: theme.textTheme.headlineLarge?.copyWith(
                                  fontFamily: monospaceTextStyle.fontFamily,
                                ),
                              ),
                            ],
                          ),
                    crossFadeState: sessionHash == null
                        ? CrossFadeState.showFirst
                        : CrossFadeState.showSecond,
                    duration: Durations.medium1,
                  ),
                ),
              ),
              Text(
                'The security check code confirms that all devices have behaved honestly during key generation.',
                textAlign: TextAlign.center,
                style: theme.textTheme.bodySmall?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
            ],
          );
        },
      ),
      actionButtons: [
        OutlinedButton(
          onPressed: () => _ctrl.cancelKeygen(),
          child: const Text('Cancel'),
        ),
        ListenableBuilder(
          listenable: _ctrl,
          builder: (context, _) {
            final theme = Theme.of(context);
            final state = _ctrl.keygenState;
            return Row(
              mainAxisSize: MainAxisSize.min,
              spacing: 12,
              children: [
                Text(
                  'Confirm on device',
                  style: theme.textTheme.labelMedium?.copyWith(
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                ),
                LargeCircularProgressIndicator(
                  size: 36,
                  progress: state == null
                      ? 0
                      : state.sessionAcks.where(localDevices.contains).length,
                  total: localDevices.length,
                ),
              ],
            );
          },
        ),
      ],
    );
  }
}

class _LobbyPrimaryButton extends StatelessWidget {
  const _LobbyPrimaryButton({required this.ctrl});
  final LobbyAndKeygenController ctrl;

  @override
  Widget build(BuildContext context) {
    final state = ctrl.lobbyState;
    if (state == null || state.initiator == null) {
      return const FilledButton(onPressed: null, child: Text('Connecting…'));
    }
    if (!ctrl.meIsReady) {
      return FilledButton.icon(
        icon: const Icon(Icons.add_rounded),
        label: const Text('Add your devices'),
        onPressed: () => _showDeviceSetupDialog(context, ctrl),
      );
    }
    if (!ctrl.includedAllReady) {
      return const FilledButton(
        onPressed: null,
        child: Text('Waiting for participants'),
      );
    }
    if (ctrl.totalDevices < 2) {
      return const FilledButton(
        onPressed: null,
        child: Text('Need at least 2 devices total'),
      );
    }
    if (!ctrl.isHost) {
      return const _WaitingForHostStatus();
    }
    return FilledButton.icon(
      icon: const Icon(Icons.arrow_forward_rounded),
      iconAlignment: IconAlignment.end,
      onPressed: ctrl.goToReview,
      label: Text('Continue with ${ctrl.totalDevices} devices'),
    );
  }
}

class _ParticipantRow extends StatefulWidget {
  const _ParticipantRow({
    required this.ctrl,
    required this.participant,
    required this.isMe,
    required this.isInitiator,
    required this.keyOffset,
    this.readOnly = false,
    this.trailingOverride,
  });

  final LobbyAndKeygenController ctrl;
  final ParticipantInfo participant;
  final bool isMe;

  final bool isInitiator;

  final int keyOffset;

  /// In review/readonly mode, the trailing slot is a phase-aware label
  /// instead of an edit icon, and the row starts expanded.
  final bool readOnly;

  /// If provided, replaces the entire status portion of the trailing
  /// slot (e.g. the Ready/Joining pill or the ack-status indicator on
  /// the accept screen). The expand chevron is still appended after.
  final Widget? trailingOverride;

  @override
  State<_ParticipantRow> createState() => _ParticipantRowState();
}

class _ParticipantRowState extends State<_ParticipantRow> {
  bool _expanded = false;

  /// Render the participant's name. For self, prefer the locally-known
  /// identity name (read directly from settings — shows immediately,
  /// without waiting for the in-channel publish to round-trip).
  /// For peers, read the folded profile from `ParticipantInfo.profile`;
  /// fall back to a short pubkey until that arrives.
  String _displayTitle(BuildContext context, ParticipantInfo p) {
    if (widget.isMe) {
      final info = NostrContext.maybeOf(context)?.nostrSettings.identityInfo();
      final name = switch (info) {
        IdentityInfo_Generated(:final name) => name,
        IdentityInfo_Imported(:final cachedProfile) =>
          cachedProfile.displayName ?? cachedProfile.name,
        null => null,
      };
      if (name != null && name.isNotEmpty) return '$name (You)';
      return 'You';
    }
    final profile = widget.ctrl.profileOf(p.pubkey);
    final peerName = profile?.displayName ?? profile?.name;
    if (peerName != null && peerName.isNotEmpty) return peerName;
    return _shortPubkey(p.pubkey);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final p = widget.participant;
    final isReady = p.status == ParticipantStatus.ready;
    final excluded = widget.ctrl.isExcluded(p.pubkey);
    // Host-only exclusion toggle for everyone but the host. A member who
    // joined but never registered devices can be excluded too, so they
    // can't hold the lobby up. Lives at the start of the trailing slot,
    // before whichever status/action widgets the row renders.
    final showExclusionToggle = widget.ctrl.isHost && !widget.isMe;
    final exclusionToggle = showExclusionToggle
        ? Tooltip(
            message: excluded ? 'Include in keygen' : 'Exclude from keygen',
            child: Checkbox(
              value: !excluded,
              onChanged: (v) => widget.ctrl.setIncluded(p.pubkey, v ?? true),
              visualDensity: VisualDensity.compact,
            ),
          )
        : null;

    final Widget trailing;
    if (widget.trailingOverride != null) {
      trailing = Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 8,
        children: [
          widget.trailingOverride!,
          AnimatedRotation(
            turns: _expanded ? 0.5 : 0.0,
            duration: Durations.short3,
            child: Icon(
              Icons.keyboard_arrow_down_rounded,
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ],
      );
    } else if (widget.readOnly) {
      trailing = Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 8,
        children: [
          _reviewStatusLabel(context, p),
          AnimatedRotation(
            turns: _expanded ? 0.5 : 0.0,
            duration: Durations.short3,
            child: Icon(
              Icons.keyboard_arrow_down_rounded,
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ],
      );
    } else {
      // Trailing slot fills with whichever control applies — the edit
      // button (own row, ready) or the inclusion checkbox (host view of
      // another ready participant). They're mutually exclusive, and
      // sharing the same fixed 36x36 slot keeps every row's right edge
      // aligned regardless of which control renders.
      final Widget? trailingAction;
      if (widget.isMe && isReady) {
        trailingAction = IconButton(
          icon: const Icon(Icons.edit_rounded, size: 18),
          tooltip: 'Edit your devices',
          visualDensity: VisualDensity.compact,
          padding: EdgeInsets.zero,
          color: theme.colorScheme.onSurfaceVariant,
          onPressed: () => _showDeviceSetupDialog(context, widget.ctrl),
        );
      } else {
        trailingAction = exclusionToggle;
      }

      final statusLabel = switch (p.status) {
        ParticipantStatus.joining => Text(
          widget.isMe ? 'Waiting for you' : 'Joined',
          style: theme.textTheme.bodySmall?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        ParticipantStatus.ready => Row(
          mainAxisSize: MainAxisSize.min,
          spacing: 4,
          children: [
            Text(
              'Ready',
              style: theme.textTheme.labelMedium?.copyWith(color: Colors.green),
            ),
            const Icon(Icons.verified_rounded, size: 18, color: Colors.green),
          ],
        ),
      };

      trailing = Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4,
        children: [
          statusLabel,
          SizedBox(
            width: 36,
            height: 36,
            child: trailingAction ?? const SizedBox.shrink(),
          ),
        ],
      );
    }

    return AnimatedOpacity(
      duration: Durations.short3,
      opacity: excluded ? 0.55 : 1.0,
      child: Card.filled(
        margin: const EdgeInsets.symmetric(vertical: 3),
        color: theme.colorScheme.surfaceContainerHigh,
        clipBehavior: Clip.hardEdge,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            ListTile(
              leading: Stack(
                clipBehavior: Clip.none,
                children: [
                  NostrAvatar(
                    pubkey: p.pubkey,
                    profile: widget.ctrl.profileOf(p.pubkey),
                  ),
                  if (widget.isInitiator)
                    Positioned(
                      right: -2,
                      bottom: -2,
                      child: Tooltip(
                        message: 'Host',
                        child: Container(
                          padding: const EdgeInsets.all(2),
                          decoration: BoxDecoration(
                            color: theme.colorScheme.surfaceContainerHigh,
                            shape: BoxShape.circle,
                          ),
                          child: const Icon(
                            Icons.star_rounded,
                            size: 14,
                            color: Color(0xFFFFC107),
                          ),
                        ),
                      ),
                    ),
                ],
              ),
              title: Text(
                _displayTitle(context, p),
                style: theme.textTheme.titleSmall,
                overflow: TextOverflow.ellipsis,
              ),
              subtitle: Text(
                isReady
                    ? '${p.devices.length} ${p.devices.length == 1 ? "device" : "devices"}'
                    : '',
                style: theme.textTheme.bodySmall?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
              trailing: trailing,
              onTap: (isReady && p.devices.isNotEmpty)
                  ? () => setState(() => _expanded = !_expanded)
                  : null,
            ),
            AnimatedCrossFade(
              duration: Durations.short4,
              crossFadeState: (isReady && _expanded)
                  ? CrossFadeState.showSecond
                  : CrossFadeState.showFirst,
              firstChild: const SizedBox(width: double.infinity, height: 0),
              secondChild: _DeviceList(
                devices: p.devices,
                keyOffset: widget.keyOffset,
              ),
            ),
          ],
        ),
      ),
    );
  }

  /// Status label for the (host-only) review step. Since threshold
  /// no longer has its own negotiation round-trip, any Ready
  /// participant is green "Ready"; anyone still Joining is muted.
  Widget _reviewStatusLabel(BuildContext context, ParticipantInfo p) {
    final theme = Theme.of(context);
    if (p.status == ParticipantStatus.ready) {
      return Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4,
        children: [
          Text(
            'Ready',
            style: theme.textTheme.labelMedium?.copyWith(color: Colors.green),
          ),
          const Icon(Icons.verified_rounded, size: 18, color: Colors.green),
        ],
      );
    }
    return Text(
      'Joining',
      style: theme.textTheme.bodySmall?.copyWith(
        color: theme.colorScheme.onSurfaceVariant,
      ),
    );
  }
}

class _DeviceList extends StatelessWidget {
  const _DeviceList({required this.devices, required this.keyOffset});
  final List<DeviceRegistration> devices;
  final int keyOffset;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Container(
      width: double.infinity,
      color: theme.colorScheme.surfaceContainerHighest,
      padding: const EdgeInsets.fromLTRB(72, 4, 16, 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          for (int i = 0; i < devices.length; i++)
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 4),
              child: Row(
                children: [
                  Icon(
                    Icons.key,
                    size: 16,
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                  const SizedBox(width: 8),
                  Text(
                    'Key #${keyOffset + i}',
                    style: theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      devices[i].name,
                      style: theme.textTheme.bodyMedium,
                      overflow: TextOverflow.ellipsis,
                    ),
                  ),
                ],
              ),
            ),
        ],
      ),
    );
  }
}

String _shortPubkey(PublicKey pk) {
  final hex = pubkeyHex(pk);
  return hex.substring(0, 8);
}

/// Build `_ParticipantRow` widgets with cumulative key-number offsets
/// so each participant's device list can render "Key #N" in a single
/// global numbering (Key #1 is the first device across all participants).
List<Widget> _participantRows({
  required LobbyAndKeygenController ctrl,
  required LobbyState state,
  required bool readOnly,
}) {
  final rows = <Widget>[];
  int keyNumber = 1;
  for (final p in state.participants.values) {
    final offset = keyNumber;
    keyNumber += p.devices.length;
    final isInitiator = state.initiator != null && state.initiator! == p.pubkey;
    rows.add(
      _ParticipantRow(
        ctrl: ctrl,
        participant: p,
        isMe: p.pubkey == ctrl.myPubkey,
        isInitiator: isInitiator,
        keyOffset: offset,
        readOnly: readOnly,
      ),
    );
  }
  return rows;
}

// =============================================================================
// Device setup dialog
// =============================================================================

void _showDeviceSetupDialog(
  BuildContext context,
  LobbyAndKeygenController ctrl,
) {
  MaybeFullscreenDialog.show<void>(
    context: context,
    barrierDismissible: false,
    child: _DeviceSetupDialog(ctrl: ctrl),
  );
}

class _DeviceSetupDialog extends StatefulWidget {
  const _DeviceSetupDialog({required this.ctrl});
  final LobbyAndKeygenController ctrl;

  @override
  State<_DeviceSetupDialog> createState() => _DeviceSetupDialogState();
}

class _DeviceSetupDialogState extends State<_DeviceSetupDialog> {
  // The controller is owned by `OrgKeygenController` so typed names
  // and name previews survive dialog close/reopen. We only subscribe
  // here for rebuilds — ownership (including dispose) stays upstream.
  DeviceSetupController get _setup => widget.ctrl.deviceSetup;

  bool _submitting = false;
  String? _submitError;

  /// Non-null while the "Preparing devices" (nonce top-up) step runs;
  /// holds the device snapshot that will be posted as ready once the
  /// devices have their signing nonces.
  List<({DeviceId id, String name})>? _preparing;

  @override
  void initState() {
    super.initState();
    _setup.addListener(_onChanged);
  }

  @override
  void dispose() {
    _setup.removeListener(_onChanged);
    super.dispose();
  }

  void _onChanged() {
    if (mounted) setState(() {});
  }

  Future<void> _submit() async {
    // Leaving an earlier nonce step cancelled it on the devices, which cleared their name
    // previews. Without a preview, a device finishes the keygen with no name. The resend waits
    // for that cancel, or the cancel would clear the previews again.
    await _setup.resendNamePreviews();
    if (!mounted || !_setup.ready) return;
    // Snapshot synchronously so a device plug/unplug during the nonce
    // step can't desync the list from the names we just validated via
    // `_setup.ready`.
    final devices = _setup.devices
        .map((d) => (id: d.id, name: _setup.names[d.id]!))
        .toList();
    setState(() {
      _submitError = null;
      _preparing = devices;
    });
  }

  Future<void> _postReady() async {
    final devices = _preparing!;
    setState(() => _submitting = true);
    try {
      await widget.ctrl.markReady(devices);
      if (!mounted) return;
      Navigator.of(context).pop();
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _submitting = false;
        _preparing = null;
        _submitError = '$e';
      });
    }
  }

  void _prepFailed(String message) {
    setState(() {
      _preparing = null;
      _submitError = message;
    });
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final count = _setup.connectedDeviceCount;

    final errorBanner = _submitError == null
        ? null
        : SliverToBoxAdapter(
            child: Padding(
              padding: const EdgeInsets.only(bottom: 12),
              child: Card.filled(
                margin: EdgeInsets.zero,
                color: theme.colorScheme.errorContainer,
                child: ListTile(
                  leading: Icon(
                    Icons.error_outline,
                    color: theme.colorScheme.onErrorContainer,
                  ),
                  title: Text(
                    _submitError!,
                    style: TextStyle(color: theme.colorScheme.onErrorContainer),
                  ),
                ),
              ),
            ),
          );

    final preparing = _preparing;
    final busy = preparing != null || _submitting;

    return FullscreenDialogScaffold(
      title: Text(preparing == null ? 'Add your devices' : 'Preparing devices'),
      subtitle: preparing == null
          ? 'Each device you add will hold one key in the wallet.'
          : 'Generating signing material on your devices.',
      leading: IconButton(
        icon: const Icon(Icons.arrow_back_rounded),
        // Back during the nonce step returns to the device list;
        // unmounting the step cancels the running protocol.
        onPressed: _submitting
            ? null
            : () {
                if (_preparing != null) {
                  setState(() => _preparing = null);
                } else {
                  Navigator.of(context).pop();
                }
              },
        tooltip: 'Back',
      ),
      body: preparing != null
          ? SliverToBoxAdapter(
              child: PreparingDevicesStep(
                devices: [for (final d in preparing) d.id],
                onComplete: _postReady,
                onFailed: _prepFailed,
                cancelProtocol: () => _setup.cancelling(coord.cancelProtocol()),
              ),
            )
          : MultiSliver(
              children: [
                if (errorBanner != null) errorBanner,
                DeviceSetupView(controller: _setup),
              ],
            ),
      footer: Row(
        children: [
          if (preparing != null && !_submitting)
            TextButton(
              onPressed: () => setState(() => _preparing = null),
              child: const Text('Cancel'),
            ),
          const Spacer(),
          FilledButton.icon(
            onPressed: (_setup.ready && !busy) ? _submit : null,
            icon: busy
                ? const SizedBox(
                    width: 18,
                    height: 18,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Icon(Icons.arrow_forward_rounded),
            iconAlignment: IconAlignment.end,
            label: Text(
              busy
                  ? 'Please wait…'
                  : 'Continue with $count ${count == 1 ? "device" : "devices"}',
            ),
          ),
        ],
      ),
    );
  }
}

class _ReviewPrimaryButton extends StatelessWidget {
  const _ReviewPrimaryButton({required this.ctrl});
  final LobbyAndKeygenController ctrl;

  @override
  Widget build(BuildContext context) {
    // Host-only screen now: the review step is never reached by
    // joiners (they see the accept-modal triggered by
    // `state.keygen`). The only action here is terminal —
    // publishing `StartKeygen`.
    final state = ctrl.lobbyState;
    if (state == null) {
      return const FilledButton(onPressed: null, child: Text('Connecting…'));
    }
    if (!ctrl.includedAllReady) {
      return const FilledButton(
        onPressed: null,
        child: Text('Waiting for participants'),
      );
    }
    return AsyncActionButton(
      onPressed: ctrl.startKeygen,
      child: const Text('Generate keys'),
    );
  }
}

// =============================================================================
// Step 6: accept keygen (joiner) — see _LobbyAndKeygenPageState's
// `_buildAcceptDecisionStep` / `_buildAcceptAwaitingStep` /
// `_buildAcceptVerifyStep` builder methods. Helpers below
// (`_AckStatusPill`, `_ThresholdHero`, `_AcceptInfoRow`,
// `_ackParticipantRows`, `_verifyChecklistRows`) are reused by those
// builders.
// =============================================================================

/// Small ack-status pill — `Accepted ✓` (primary) or `Waiting` with
/// a spinner. Passed as `_ParticipantRow.trailingOverride` on the
/// accept screens so the lobby's accordion-style row is reused.
class _AckStatusPill extends StatelessWidget {
  const _AckStatusPill({required this.isAcked});
  final bool isAcked;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    if (isAcked) {
      return Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(
            Icons.check_circle_rounded,
            size: 18,
            color: theme.colorScheme.primary,
          ),
          const SizedBox(width: 6),
          Text(
            'Accepted',
            style: theme.textTheme.labelMedium?.copyWith(
              color: theme.colorScheme.primary,
            ),
          ),
        ],
      );
    }
    return Row(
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
          'Waiting',
          style: theme.textTheme.labelMedium?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
      ],
    );
  }
}

/// Build the accept-screen participant accordion rows. Each
/// `SelectedParticipant` is looked up in `state.participants` (where
/// they must exist — they registered before being selected) so the
/// lobby's `_ParticipantRow` widget can reuse its existing
/// device-list expansion.
List<Widget> _ackParticipantRows({
  required LobbyAndKeygenController ctrl,
  required LobbyState state,
  required ResolvedKeygen pending,
}) {
  final me = ctrl.myPubkey;
  final initiator = state.initiator;
  final ackedSet = pending.acked.toSet();
  final rows = <Widget>[];
  int keyNumber = 1;
  for (final selected in pending.participants) {
    final info = state.participants[selected.pubkey];
    if (info == null) continue;
    final offset = keyNumber;
    keyNumber += info.devices.length;
    rows.add(
      _ParticipantRow(
        ctrl: ctrl,
        participant: info,
        isMe: info.pubkey == me,
        isInitiator: initiator != null && initiator == info.pubkey,
        keyOffset: offset,
        readOnly: true,
        trailingOverride: _AckStatusPill(
          isAcked: ackedSet.contains(info.pubkey),
        ),
      ),
    );
  }
  return rows;
}

/// Build the verify-out-of-band checklist rows. One per *other*
/// participant (self is filtered out — you don't verify with yourself).
/// `readiness[pubkey] == true` means all of that participant's selected
/// devices have acked; until then the row shows a spinner instead of
/// the checkbox.
List<Widget> _verifyChecklistRows({
  required LobbyAndKeygenController ctrl,
  required LobbyState state,
  required ResolvedKeygen pending,
  required Set<PublicKey> verified,
  required Map<PublicKey, bool> readiness,
  required bool enabled,
  required void Function(PublicKey, bool) onToggle,
}) {
  final me = ctrl.myPubkey;
  final initiator = state.initiator;
  final rows = <Widget>[];
  int keyNumber = 1;
  for (final selected in pending.participants) {
    final info = state.participants[selected.pubkey];
    if (info == null) {
      keyNumber += selected.devices.length;
      continue;
    }
    final offset = keyNumber;
    keyNumber += info.devices.length;
    if (info.pubkey == me) continue;
    rows.add(
      _VerifyParticipantRow(
        key: ValueKey(info.pubkey),
        ctrl: ctrl,
        participant: info,
        isInitiator: initiator != null && initiator == info.pubkey,
        keyOffset: offset,
        isReady: readiness[info.pubkey] ?? false,
        isVerified: verified.contains(info.pubkey),
        enabled: enabled,
        onToggle: (v) => onToggle(info.pubkey, v),
      ),
    );
  }
  return rows;
}

/// Verify-screen row that pulses primary tint for 200ms when its
/// participant transitions from waiting to ready.
class _VerifyParticipantRow extends StatefulWidget {
  const _VerifyParticipantRow({
    super.key,
    required this.ctrl,
    required this.participant,
    required this.isInitiator,
    required this.keyOffset,
    required this.isReady,
    required this.isVerified,
    required this.enabled,
    required this.onToggle,
  });

  final LobbyAndKeygenController ctrl;
  final ParticipantInfo participant;
  final bool isInitiator;
  final int keyOffset;
  final bool isReady;
  final bool isVerified;
  final bool enabled;
  final void Function(bool) onToggle;

  @override
  State<_VerifyParticipantRow> createState() => _VerifyParticipantRowState();
}

class _VerifyParticipantRowState extends State<_VerifyParticipantRow>
    with SingleTickerProviderStateMixin {
  late final AnimationController _pulse;

  @override
  void initState() {
    super.initState();
    _pulse = AnimationController(
      vsync: this,
      duration: const Duration(milliseconds: 200),
    );
  }

  @override
  void didUpdateWidget(_VerifyParticipantRow old) {
    super.didUpdateWidget(old);
    if (!old.isReady && widget.isReady) {
      _pulse.forward(from: 0);
    }
  }

  @override
  void dispose() {
    _pulse.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final trailing = widget.isReady
        ? Checkbox(
            value: widget.isVerified,
            onChanged: widget.enabled
                ? (v) => widget.onToggle(v ?? false)
                : null,
            visualDensity: VisualDensity.compact,
          )
        : SizedBox(
            width: 18,
            height: 18,
            child: CircularProgressIndicator(
              strokeWidth: 2,
              color: theme.colorScheme.onSurfaceVariant,
            ),
          );
    final row = _ParticipantRow(
      ctrl: widget.ctrl,
      participant: widget.participant,
      isMe: false,
      isInitiator: widget.isInitiator,
      keyOffset: widget.keyOffset,
      readOnly: true,
      trailingOverride: trailing,
    );
    return AnimatedBuilder(
      animation: _pulse,
      child: row,
      builder: (context, child) {
        if (_pulse.value == 0) return child!;
        final fade = 1 - _pulse.value;
        return DecoratedBox(
          decoration: BoxDecoration(
            color: theme.colorScheme.primary.withValues(alpha: fade * 0.18),
            borderRadius: BorderRadius.circular(12),
          ),
          child: child,
        );
      },
    );
  }
}

class _ThresholdHero extends StatelessWidget {
  const _ThresholdHero({required this.threshold, required this.total});
  final int threshold;
  final int total;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 16),
      child: Column(
        children: [
          RichText(
            textAlign: TextAlign.center,
            text: TextSpan(
              style: theme.textTheme.displayMedium?.copyWith(
                color: theme.colorScheme.onSurface,
                fontFeatures: const [FontFeature.tabularFigures()],
              ),
              children: [
                TextSpan(text: '$threshold'),
                TextSpan(
                  text: '  of  ',
                  style: theme.textTheme.titleMedium?.copyWith(
                    color: theme.colorScheme.onSurfaceVariant,
                    letterSpacing: 1.4,
                  ),
                ),
                TextSpan(text: '$total'),
              ],
            ),
          ),
          const SizedBox(height: 4),
          Text(
            'signatures required to spend',
            style: theme.textTheme.bodySmall?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
              letterSpacing: 0.3,
            ),
          ),
        ],
      ),
    );
  }
}

class _AcceptInfoRow extends StatelessWidget {
  const _AcceptInfoRow({
    required this.icon,
    required this.label,
    required this.value,
    this.valueColor,
  });
  final IconData icon;
  final String label;
  final String value;
  final Color? valueColor;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Row(
      children: [
        Icon(icon, size: 20, color: theme.colorScheme.onSurfaceVariant),
        const SizedBox(width: 12),
        Text(
          label,
          style: theme.textTheme.bodyMedium?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        const Spacer(),
        Flexible(
          child: Text(
            value,
            textAlign: TextAlign.right,
            overflow: TextOverflow.ellipsis,
            style: theme.textTheme.titleSmall?.copyWith(
              color: valueColor ?? theme.colorScheme.onSurface,
            ),
          ),
        ),
      ],
    );
  }
}

// =============================================================================
// Shared pieces
// =============================================================================

class _WaitingForHostStatus extends StatelessWidget {
  const _WaitingForHostStatus();

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 10),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          SizedBox(
            width: 16,
            height: 16,
            child: CircularProgressIndicator(
              strokeWidth: 2,
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
          const SizedBox(width: 12),
          Text(
            'Waiting for host…',
            style: theme.textTheme.labelLarge?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ],
      ),
    );
  }
}

// =============================================================================
// Controller helpers
// =============================================================================

extension on OrgKeygenController {
  /// Public-facing alias for the protected `notifyListeners`. Used by
  /// name-view `onChanged` when a bare TextField edit needs to nudge
  /// the bottom-button enabled state.
  void bump() {
    // ignore: invalid_use_of_visible_for_testing_member, invalid_use_of_protected_member
    notifyListeners();
  }
}
