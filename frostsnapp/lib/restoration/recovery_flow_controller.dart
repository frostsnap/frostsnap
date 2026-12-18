import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/restoration/target_device.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/api/recovery.dart';
import 'package:rxdart/rxdart.dart';

class RecoveryProtocol {
  const RecoveryProtocol();

  bool noncesNeeded(DeviceId device) =>
      coord.createNonceRequest(devices: [device]).someNoncesRequested();

  Stream<NonceReplenishState> replenishNonces(DeviceId device) =>
      coord.replenishNonces(
        nonceRequest: coord.createNonceRequest(devices: [device]),
        devices: [device],
      );

  void cancelProtocol() => coord.cancelProtocol();

  /// A name the device can't take, like one past the length limit that an IME
  /// is still composing, isn't sent, so the device keeps the last name it was
  /// shown.
  void updateNamePreview(DeviceId device, String name) {
    try {
      coord.updateNamePreview(id: device, name: name);
    } on AnyhowException {
      // Nothing was sent.
    }
  }

  /// Takes the device off the name it was shown, back to its home screen.
  void cancelNamePreview(DeviceId device) => coord.sendCancel(id: device);

  Stream<EnterPhysicalBackupState> enterPhysicalBackup(
    DeviceId device,
    String deviceName,
  ) => coord.tellDeviceToEnterPhysicalBackup(
    deviceId: device,
    deviceName: deviceName,
  );

  /// Both this and [enterPhysicalBackup] run synchronously, so this always
  /// ends the entry the flow started, never one started after it.
  void leavePhysicalBackup(DeviceId device) =>
      coord.leavePhysicalBackupEntry(deviceId: device);

  Future<RestorationId> startRestoringWallet({
    required String name,
    required int? threshold,
    required BitcoinNetwork network,
  }) => coord.startRestoringWallet(
    name: name,
    threshold: threshold,
    network: network,
  );

  Future<RestorePhysicalBackupError?> checkPhysicalBackupForRestoration({
    required RestorationId restorationId,
    required PhysicalBackupPhase phase,
  }) async => coord.checkPhysicalBackupForRestoration(
    restorationId: restorationId,
    phase: phase,
    encryptionKey: await SecureKeyProvider.getEncryptionKey(),
  );

  /// Whether the device confirmed the save. If it went first it may still
  /// have saved the backup. Throws an [AnyhowException], having sent nothing,
  /// if the device was unplugged or reconnected after it entered the backup,
  /// or the restoration is gone.
  Future<bool> tellDeviceToSavePhysicalBackup({
    required PhysicalBackupPhase phase,
    required RestorationId restorationId,
    required String deviceName,
  }) => coord.tellDeviceToSavePhysicalBackup(
    phase: phase,
    restorationId: restorationId,
    deviceName: deviceName,
  );

  Future<void> cancelRestoration(RestorationId restorationId) =>
      coord.cancelRestoration(restorationId: restorationId);

  Future<bool> checkPhysicalBackup({
    required AccessStructureRef accessStructureRef,
    required PhysicalBackupPhase phase,
    required SymmetricKey encryptionKey,
  }) => coord.checkPhysicalBackup(
    accessStructureRef: accessStructureRef,
    phase: phase,
    encryptionKey: encryptionKey,
  );

  /// Whether the device confirmed the consolidation, as for
  /// [tellDeviceToSavePhysicalBackup].
  Future<bool> tellDeviceToConsolidatePhysicalBackup({
    required AccessStructureRef accessStructureRef,
    required PhysicalBackupPhase phase,
    required SymmetricKey encryptionKey,
    required String deviceName,
  }) => coord.tellDeviceToConsolidatePhysicalBackup(
    accessStructureRef: accessStructureRef,
    phase: phase,
    encryptionKey: encryptionKey,
    deviceName: deviceName,
  );

  // Continuing establishes the finished key rather than decrypting existing
  // data, so it uses the establish surface.
  Future<void> continueRestoringWalletFromDeviceShare({
    required RestorationId restorationId,
    required RecoverShare recoverShare,
  }) async => coord.continueRestoringWalletFromDeviceShare(
    restorationId: restorationId,
    recoverShare: recoverShare,
    encryptionKey: await SecureKeyProvider.getEncryptionKey(),
  );
}

/// Resolves the key of an existing wallet, or returns null once it has told
/// the user why it couldn't.
typedef ExistingWalletKey =
    Future<SymmetricKey?> Function(
      AccessStructureRef accessStructureRef,
      String action,
    );

sealed class RecoveryFlowOutcome {
  const RecoveryFlowOutcome();
}

final class RecoveryFlowFinished extends RecoveryFlowOutcome {
  const RecoveryFlowFinished(this.restorationId);
  final RestorationId? restorationId;
}

final class RecoveryFlowDismissed extends RecoveryFlowOutcome {
  const RecoveryFlowDismissed();
}

/// Start again from device discovery, in [recoveryContext].
final class RecoveryFlowRestart extends RecoveryFlowOutcome {
  const RecoveryFlowRestart(this.recoveryContext);
  final RecoveryContext recoveryContext;
}

sealed class BackupEntryResult {
  const BackupEntryResult();
}

final class BackupEntered extends BackupEntryResult {
  const BackupEntered(this.phase);
  final PhysicalBackupPhase phase;
}

final class BackupAborted extends BackupEntryResult {
  const BackupAborted(this.message);
  final String message;
}

/// Protocol work starts only on entering a stage and stops on leaving it. Once
/// [outcome] is set the flow is over and ignores every further call.
class RecoveryFlowController extends ChangeNotifier {
  RecoveryFlowController({
    required RecoveryContext recoveryContext,
    required this.targetDevice,
    required RecoveryFlowStage initialStage,
    required ExistingWalletKey existingWalletKey,
    RecoveryProtocol protocol = const RecoveryProtocol(),
  }) : _recoveryContext = recoveryContext,
       _stage = initialStage,
       _existingWalletKey = existingWalletKey,
       _protocol = protocol {
    _enterStage(initialStage);
  }

  final TargetDevice targetDevice;
  final ExistingWalletKey _existingWalletKey;
  final RecoveryProtocol _protocol;

  RecoveryContext _recoveryContext;
  RecoveryContext get recoveryContext => _recoveryContext;

  RecoveryFlowStage _stage;
  RecoveryFlowStage get stage => _stage;

  /// Bumped on every stage entry so async work started by an earlier entry
  /// can tell it no longer owns the flow.
  int _entry = 0;
  int get stageEntry => _entry;

  final List<RecoveryFlowStage> _backStack = [];

  bool _forward = true;
  bool get isAnimationForward => _forward;

  RecoveryFlowOutcome? _outcome;
  RecoveryFlowOutcome? get outcome => _outcome;

  /// Owned by the current stage entry and cancelled on leaving it, so an
  /// entry's device watches and protocol streams never outlive it.
  final List<StreamSubscription<Object?>> _entrySubscriptions = [];

  BehaviorSubject<NonceReplenishState>? _nonceStream;
  ValueStream<NonceReplenishState>? get nonceStream => _nonceStream;
  bool _nonceTerminalHandled = false;

  /// Set when the device reports the backup entry. The view must dismiss its
  /// root-navigator prompt before calling [completeBackupEntry], or popping
  /// this flow's dialog would pop the prompt instead.
  BackupEntryResult? _pendingBackupEntry;
  BackupEntryResult? get pendingBackupEntry => _pendingBackupEntry;
  bool _savingBackup = false;

  /// Set once the save or consolidation goes out. From then on the device's
  /// reply decides the outcome, so a later abort no longer ends the entry.
  bool _backupStoreSent = false;

  bool _firmwareUpgrading = false;
  bool get firmwareUpgrading => _firmwareUpgrading;

  bool _disposed = false;

  @override
  void notifyListeners() {
    if (_disposed) return;
    super.notifyListeners();
  }

  void _go(RecoveryFlowStage next, {required bool forward}) {
    if (_disposed || _outcome != null) return;
    _leaveStage(_stage);
    _forward = forward;
    _stage = next;
    _enterStage(next);
    notifyListeners();
  }

  void _push(RecoveryFlowStage next) {
    if (_disposed || _outcome != null) return;
    _backStack.add(_stage);
    _go(next, forward: true);
  }

  bool _pop() {
    if (_backStack.isEmpty) return false;
    // The name field, which cancels the preview when the flow closes, is gone
    // once the flow goes back. A submitted name is not cancelled: the device
    // saves the backup under it.
    if (!_disposed && _outcome == null && _stage is EnterDeviceNameStage) {
      _protocol.cancelNamePreview(targetDevice.id);
    }
    _go(_backStack.removeLast(), forward: false);
    return true;
  }

  void _end(RecoveryFlowOutcome outcome) {
    if (_disposed || _outcome != null) return;
    _leaveStage(_stage);
    _outcome = outcome;
    notifyListeners();
  }

  void _watchConnection({
    required bool connected,
    required void Function() action,
  }) {
    _entrySubscriptions.add(
      targetDevice.connected
          .where((c) => c == connected)
          .take(1)
          .listen((_) => action()),
    );
  }

  void _enterStage(RecoveryFlowStage stage) {
    _entry++;
    switch (stage) {
      case FirmwareUpgradeStage():
        _watchConnection(
          connected: false,
          action: () {
            // The upgrade reboots the device; DeviceActionUpgradeController
            // owns that disconnect.
            if (_firmwareUpgrading) return;
            _go(
              const RecoveryFlowStage.waitReconnectDevice(
                nextStage: RecoveryFlowStage.firmwareUpgrade(),
              ),
              forward: true,
            );
          },
        );
      case EnterDeviceNameStage():
        _watchConnection(
          connected: false,
          action: () => _go(
            const RecoveryFlowStage.waitReconnectDevice(
              nextStage: RecoveryFlowStage.enterDeviceName(),
            ),
            forward: true,
          ),
        );
      case GeneratingNoncesStage(:final nextStage):
        _nonceTerminalHandled = false;
        final nonceStream = BehaviorSubject<NonceReplenishState>();
        _nonceStream = nonceStream;
        _entrySubscriptions.add(
          _protocol
              .replenishNonces(targetDevice.id)
              .listen(nonceStream.add, onError: nonceStream.addError),
        );
        _watchConnection(
          connected: false,
          action: () => _go(
            RecoveryFlowStage.waitReconnectDevice(
              nextStage: RecoveryFlowStage.generatingNonces(
                nextStage: nextStage,
              ),
            ),
            forward: true,
          ),
        );
      case CompletingDeviceShareEnrollmentStage(:final candidate):
        unawaited(_completeDeviceShareEnrollment(candidate, _entry));
      case EnterBackupStage(:final deviceName):
        _entrySubscriptions.add(
          _protocol
              .enterPhysicalBackup(targetDevice.id, deviceName)
              .listen(_onBackupEvent),
        );
      case WaitReconnectDeviceStage(:final nextStage):
        _watchConnection(
          connected: true,
          action: () => _go(nextStage, forward: true),
        );
      case CandidateReadyStage():
      case StartRestorationWithPhysicalBackupStage():
      case EnterRestorationDetailsStage():
      case EnterThresholdStage():
      case PhysicalBackupSuccessStage():
      case SaveUnconfirmedStage():
      case ErrorStage():
        break;
    }
  }

  void _leaveStage(RecoveryFlowStage stage) {
    for (final subscription in _entrySubscriptions) {
      subscription.cancel();
    }
    _entrySubscriptions.clear();
    switch (stage) {
      case GeneratingNoncesStage():
        // Leaving before the replenish reached a terminal (back, a
        // disconnect, the dialog closing) must not leave the device's
        // protocol session open.
        if (!_nonceTerminalHandled) _protocol.cancelProtocol();
        _nonceStream?.close();
        _nonceStream = null;
      case EnterBackupStage():
        // Leaving before the save or consolidation goes out ends the entry,
        // or the device would stay on its entry screen. After that, the
        // coordinator ends the entry once the device confirms the save or
        // consolidation, and a leave's Cancel would race it on the device.
        if (!_backupStoreSent) _protocol.leavePhysicalBackup(targetDevice.id);
        _pendingBackupEntry = null;
        _savingBackup = false;
        _backupStoreSent = false;
      case FirmwareUpgradeStage():
        _firmwareUpgrading = false;
      default:
        break;
    }
  }

  /// Nothing confirmed the device saved the backup, yet it may have. Only
  /// device discovery can tell: a device holding the share is enrolled from
  /// it, and only a blank one is asked for the backup again. A new
  /// restoration exists by now, so trying again continues it rather than
  /// asking for its details and starting another.
  void _saveUnconfirmed(String deviceName) {
    if (_recoveryContext case NewRestorationContext(:final restorationId?)) {
      _recoveryContext = RecoveryContext.continuingRestoration(
        restorationId: restorationId,
      );
    }
    _backStack.clear();
    _go(
      RecoveryFlowStage.saveUnconfirmed(deviceName: deviceName),
      forward: true,
    );
  }

  void _popOnError({
    required String title,
    required String message,
    bool isException = false,
  }) {
    final returnStage = _backStack.isNotEmpty
        ? _backStack.removeLast()
        : _stage;
    _go(
      RecoveryFlowStage.error(
        title: title,
        message: message,
        isWarning: !isException,
        returnStage: returnStage,
      ),
      forward: false,
    );
  }

  RecoveryFlowStage get _afterFirmwareUpgrade => switch (_recoveryContext) {
    NewRestorationContext() =>
      const RecoveryFlowStage.enterRestorationDetails(),
    _ => const RecoveryFlowStage.enterDeviceName(),
  };

  /// The user's back gesture. Stages with protocol work in flight ignore it.
  void back() {
    switch (_stage) {
      case CompletingDeviceShareEnrollmentStage():
        return;
      case EnterBackupStage() when _savingBackup:
        return;
      case FirmwareUpgradeStage() when _firmwareUpgrading:
        return;
      case WaitReconnectDeviceStage():
        dismiss();
        return;
      case PhysicalBackupSuccessStage():
      case SaveUnconfirmedStage():
        finish();
        return;
      default:
        break;
    }
    if (!_pop()) dismiss();
  }

  void dismiss() => _end(const RecoveryFlowDismissed());

  void finish() =>
      _end(RecoveryFlowFinished(_recoveryContext.currentRestorationId));

  void confirmCandidate() {
    final stage = _stage;
    if (stage is! CandidateReadyStage) return;
    _push(
      RecoveryFlowStage.generatingNonces(
        nextStage: RecoveryFlowStage.completingDeviceShareEnrollment(
          candidate: stage.candidate,
        ),
      ),
    );
  }

  void confirmStartRestoration() {
    if (_stage is! StartRestorationWithPhysicalBackupStage) return;
    _push(
      targetDevice.needsFirmwareUpgrade()
          ? const RecoveryFlowStage.firmwareUpgrade()
          : _afterFirmwareUpgrade,
    );
  }

  void firmwareUpgradeStarted() {
    if (_stage is! FirmwareUpgradeStage) return;
    _firmwareUpgrading = true;
    notifyListeners();
  }

  void firmwareUpgradeFinished({required bool success}) {
    if (_stage is! FirmwareUpgradeStage) return;
    _firmwareUpgrading = false;
    if (success) {
      _go(_afterFirmwareUpgrade, forward: true);
    } else {
      dismiss();
    }
  }

  void submitWalletName(String walletName, BitcoinNetwork network) {
    if (_stage is! EnterRestorationDetailsStage) return;
    if (_recoveryContext case NewRestorationContext()) {
      _recoveryContext = RecoveryContext.newRestoration(
        walletName: walletName,
        network: network,
      );
    }
    _push(
      RecoveryFlowStage.enterThreshold(
        walletName: walletName,
        network: network,
      ),
    );
  }

  void submitThreshold(int? threshold) {
    if (_stage is! EnterThresholdStage) return;
    if (_recoveryContext case NewRestorationContext(
      :final walletName,
      :final network,
    )) {
      _recoveryContext = RecoveryContext.newRestoration(
        walletName: walletName,
        network: network,
        threshold: threshold,
      );
    }
    _push(const RecoveryFlowStage.enterDeviceName());
  }

  /// Shows the name being typed on the device, only while this flow is open
  /// and asking for it. The field stays on screen while the next stage, or the
  /// next flow, slides in, and a preview from it then would land after the
  /// request to enter the backup, replacing the device's backup screen and the
  /// name it saves.
  void previewDeviceName(String name) {
    if (!_disposed && _outcome == null && _stage is EnterDeviceNameStage) {
      _protocol.updateNamePreview(targetDevice.id, name);
    }
  }

  void submitDeviceName(String deviceName) {
    if (_stage is! EnterDeviceNameStage) return;
    final enterBackup = RecoveryFlowStage.enterBackup(deviceName: deviceName);
    _push(
      _protocol.noncesNeeded(targetDevice.id)
          ? RecoveryFlowStage.generatingNonces(nextStage: enterBackup)
          : enterBackup,
    );
  }

  void onNonceTerminal(NonceReplenishTerminal terminal) {
    final stage = _stage;
    if (stage is! GeneratingNoncesStage || _nonceTerminalHandled) return;
    _nonceTerminalHandled = true;
    switch (terminal) {
      case NonceReplenishCompleted():
        _go(stage.nextStage, forward: true);
      case NonceReplenishAborted():
        _popOnError(
          title: 'Nonce Generation Failed',
          message: 'Device disconnected during preparation',
        );
      case NonceReplenishFailed(:final error):
        _popOnError(
          title: 'Nonce Generation Failed',
          message: 'Failed to prepare device: $error',
        );
    }
  }

  /// From the unconfirmed save's warning: look for a device again.
  void restart() {
    if (_stage is! SaveUnconfirmedStage) return;
    _end(RecoveryFlowRestart(_recoveryContext));
  }

  void retryFromError() {
    final stage = _stage;
    if (stage is! ErrorStage) return;
    _go(stage.returnStage, forward: true);
  }

  void _onBackupEvent(EnterPhysicalBackupState state) {
    final abort = state.abort;
    if (abort != null &&
        !_backupStoreSent &&
        _pendingBackupEntry is BackupEntered) {
      _dropEnteredBackup(abort);
      return;
    }
    if (_pendingBackupEntry != null) return;
    final entered = state.entered;
    if (entered != null) {
      _pendingBackupEntry = BackupEntered(entered);
    } else if (abort != null) {
      _pendingBackupEntry = BackupAborted(abort);
    } else {
      return;
    }
    notifyListeners();
  }

  /// The device dropped the backup it entered (unplugged, or reset by a
  /// reconnect) before it was saved, so saving the phase now would send it a
  /// stale one. A save in progress stops at its next check once the stage
  /// changes.
  void _dropEnteredBackup(String reason) {
    if (_savingBackup) {
      _popOnError(title: 'Backup Entry Failed', message: reason);
    } else {
      _pendingBackupEntry = BackupAborted(reason);
      notifyListeners();
    }
  }

  Future<void> completeBackupEntry() async {
    final stage = _stage;
    final result = _pendingBackupEntry;
    if (stage is! EnterBackupStage || result == null || _savingBackup) return;
    switch (result) {
      case BackupAborted(:final message):
        _pendingBackupEntry = null;
        _popOnError(title: 'Backup Entry Failed', message: message);
      case BackupEntered(:final phase):
        _savingBackup = true;
        await _saveBackup(phase, stage.deviceName, _entry);
    }
  }

  Future<void> _saveBackup(
    PhysicalBackupPhase phase,
    String deviceName,
    int entry,
  ) async {
    bool current() => !_disposed && _outcome == null && entry == _entry;
    // Once the save or consolidation is invoked the device may hold the share,
    // whatever its future says. The coordinator refuses one, with an
    // AnyhowException, only before it goes out: the device was unplugged or
    // reconnected after it entered the backup, and dropped the backup.
    var sent = false;
    Future<bool> store(Future<bool> Function() send) async {
      sent = true;
      _backupStoreSent = true;
      try {
        return await send();
      } on AnyhowException {
        sent = false;
        rethrow;
      }
    }

    try {
      switch (_recoveryContext) {
        case AddingToWalletContext(:final accessStructureRef):
          final encryptionKey = await _existingWalletKey(
            accessStructureRef,
            'add this backup to the wallet',
          );
          if (!current()) return;
          if (encryptionKey == null) {
            dismiss();
            return;
          }
          final isValid = await _protocol.checkPhysicalBackup(
            accessStructureRef: accessStructureRef,
            phase: phase,
            encryptionKey: encryptionKey,
          );
          if (!current()) return;
          if (!isValid) {
            _popOnError(
              title: 'Cannot add backup',
              message: 'The backup is not compatible with this wallet',
            );
            return;
          }
          final consolidated = await store(
            () => _protocol.tellDeviceToConsolidatePhysicalBackup(
              accessStructureRef: accessStructureRef,
              phase: phase,
              encryptionKey: encryptionKey,
              deviceName: deviceName,
            ),
          );
          if (!current()) return;
          if (!consolidated) {
            _saveUnconfirmed(deviceName);
            return;
          }
          finish();

        case NewRestorationContext(
          :final walletName,
          :final network,
          :final threshold,
        ):
          final restorationId = await _protocol.startRestoringWallet(
            name: walletName!,
            threshold: threshold,
            network: network!,
          );
          // Only an exit before the save goes out cancels the restoration.
          final bool saved;
          try {
            final error = await _protocol.checkPhysicalBackupForRestoration(
              restorationId: restorationId,
              phase: phase,
            );
            if (error != null) {
              if (current()) {
                _popOnError(
                  title: 'Cannot add backup',
                  message: error.toString(),
                );
              }
              return;
            }
            if (!current()) return;
            final context = _recoveryContext as NewRestorationContext;
            _recoveryContext = context.copyWith(restorationId: restorationId);
            try {
              saved = await store(
                () => _protocol.tellDeviceToSavePhysicalBackup(
                  phase: phase,
                  restorationId: restorationId,
                  deviceName: deviceName,
                ),
              );
            } on AnyhowException {
              // Refused before it went out, so nothing holds a share in the
              // restoration. An open flow cancels the restoration below and
              // won't hand it back. A flow that closed meanwhile has handed
              // the restoration back already, so the restoration stays.
              if (current()) _recoveryContext = context;
              rethrow;
            }
          } finally {
            // Only a restoration the flow never handed out is cancelled.
            if (!sent &&
                _recoveryContext.currentRestorationId != restorationId) {
              await _protocol.cancelRestoration(restorationId);
            }
          }
          if (!current()) return;
          if (!saved) {
            _saveUnconfirmed(deviceName);
            return;
          }
          _go(
            RecoveryFlowStage.physicalBackupSuccess(deviceName: deviceName),
            forward: true,
          );

        case ContinuingRestorationContext(:final restorationId):
          final error = await _protocol.checkPhysicalBackupForRestoration(
            restorationId: restorationId,
            phase: phase,
          );
          if (!current()) return;
          if (error != null) {
            _popOnError(title: 'Cannot add backup', message: error.toString());
            return;
          }
          final saved = await store(
            () => _protocol.tellDeviceToSavePhysicalBackup(
              phase: phase,
              restorationId: restorationId,
              deviceName: deviceName,
            ),
          );
          if (!current()) return;
          if (!saved) {
            _saveUnconfirmed(deviceName);
            return;
          }
          _go(
            RecoveryFlowStage.physicalBackupSuccess(deviceName: deviceName),
            forward: true,
          );
      }
    } catch (e, stackTrace) {
      // Checked first, since a later entry of this flow owns the flag by now.
      if (!current()) return;
      if (sent) {
        _saveUnconfirmed(deviceName);
        return;
      }
      // Nothing went out, as the coordinator refuses a save or consolidation
      // only before it goes out, so the entry is still the flow's to end.
      _backupStoreSent = false;
      _popOnError(
        title: 'Failed to save backup',
        message: '$e\n\nStack trace:\n$stackTrace',
        isException: true,
      );
    }
  }

  Future<void> _completeDeviceShareEnrollment(
    RecoverShare candidate,
    int entry,
  ) async {
    bool current() => !_disposed && _outcome == null && entry == _entry;
    try {
      switch (_recoveryContext) {
        case ContinuingRestorationContext(:final restorationId):
          await _protocol.continueRestoringWalletFromDeviceShare(
            restorationId: restorationId,
            recoverShare: candidate,
          );
          if (current()) _end(RecoveryFlowFinished(restorationId));
        case AddingToWalletContext(:final accessStructureRef):
          final encryptionKey = await _existingWalletKey(
            accessStructureRef,
            'recover this key into the wallet',
          );
          if (!current()) return;
          if (encryptionKey == null) {
            dismiss();
            return;
          }
          await coord.recoverShare(
            accessStructureRef: accessStructureRef,
            recoverShare: candidate,
            encryptionKey: encryptionKey,
          );
          if (current()) _end(const RecoveryFlowFinished(null));
        case NewRestorationContext():
          final restorationId = await coord.startRestoringWalletFromDeviceShare(
            recoverShare: candidate,
          );
          if (current()) _end(RecoveryFlowFinished(restorationId));
      }
    } catch (e, stackTrace) {
      if (!current()) return;
      _popOnError(
        title: 'Unexpected error',
        message: '$e\n\nStack trace:\n$stackTrace',
        isException: true,
      );
    }
  }

  @override
  void dispose() {
    if (_outcome == null) _leaveStage(_stage);
    _disposed = true;
    super.dispose();
  }
}
