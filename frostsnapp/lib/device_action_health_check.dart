import 'dart:async';

import 'package:flutter/material.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/health_check.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_key_mismatch.dart';

class DeviceActionHealthCheckController with ChangeNotifier {
  final AccessStructure accessStructure;

  FullscreenActionDialogController<HealthCheckState>? _dialogController;

  void Function()? _cancelRun;
  bool _disposed = false;

  DeviceActionHealthCheckController({required this.accessStructure});

  /// Ends a check in progress, including preparing the device's nonces, so nothing carries on
  /// after the page that asked for it has gone.
  @override
  void dispose() {
    _disposed = true;
    _cancelRun?.call();
    final active = _dialogController;
    if (active != null) {
      // Dismissing notifies the dialog, which can't rebuild while the tree is tearing down.
      scheduleMicrotask(active.clearAllActionsNeeded);
    }
    super.dispose();
  }

  /// Prepares the connected device [id] if it is short of nonces, runs a health check on it and
  /// records a pass. Returns the outcome, or null if it was cancelled or interrupted, or couldn't
  /// start, which it reports itself. Throws if recording a pass fails, after the dialog has closed.
  Future<HealthCheckState?> show(BuildContext context, DeviceId id) async {
    final exists = accessStructure.devices().contains(id);
    if (!exists) return null;
    final connected =
        (await GlobalStreams.deviceListSubject.first).state.getDevice(id: id) !=
        null;
    if (!connected) return null;

    final accessStructureRef = accessStructure.accessStructureRef();
    final encryptionKey = await existingWalletKey(
      context: context.mounted ? context : null,
      accessStructureRef: accessStructureRef,
      action: 'check this device',
    );
    if (encryptionKey == null || _disposed || !context.mounted) return null;

    final nonceRequest = coord.createNonceRequest(devices: [id]);
    final preparing = ValueNotifier<double?>(
      nonceRequest.someNoncesRequested() ? 0.0 : null,
    );

    // Latched the moment the user cancels, the device goes away or the page does. Closing the
    // dialog takes a route pop, and a protocol event must not win the race against it.
    final cancelled = Completer<void>();
    void cancel() {
      if (cancelled.isCompleted) return;
      cancelled.complete();
      if (preparing.value != null) coord.cancelProtocol();
    }

    late final FullscreenActionDialogController<HealthCheckState> controller;
    controller = FullscreenActionDialogController<HealthCheckState>(
      context: context,
      devices: [id],
      title: 'Health check on device',
      body: (context) {
        final theme = Theme.of(context);
        final style = theme.textTheme.bodyMedium?.copyWith(
          color: theme.colorScheme.onSurfaceVariant,
        );
        return ValueListenableBuilder(
          valueListenable: preparing,
          builder: (context, progress, _) => progress == null
              ? Text(
                  'Confirm the health check on your device. It signs a test that can never be spent.',
                  style: style,
                )
              : Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  spacing: 12,
                  children: [
                    Text('Preparing your device…', style: style),
                    LinearProgressIndicator(value: progress),
                  ],
                ),
        );
      },
      actionButtons: [
        OutlinedButton(
          child: Text('Cancel'),
          onPressed: () {
            cancel();
            controller.clearAllActionsNeeded();
          },
        ),
        ValueListenableBuilder(
          valueListenable: preparing,
          builder: (context, progress, _) => progress == null
              ? DeviceActionHint(label: 'Hold to confirm on device')
              : const SizedBox.shrink(),
        ),
      ],
    );
    _dialogController = controller;
    _cancelRun = cancel;
    controller.awaitDismissed().then((_) => cancel());

    try {
      if (preparing.value != null) {
        final prepared = await select<bool>([
          _replenishNonces(nonceRequest, id, preparing),
          cancelled.future.then((_) => false),
        ], catchError: (_) => false);
        if (!prepared || cancelled.isCompleted) {
          cancel();
          await controller.clearAllActionsNeeded();
          return null;
        }
        preparing.value = null;
      }

      final HealthCheckHandle handle;
      try {
        handle = await coord.startHealthCheck(
          deviceId: id,
          accessStructureRef: accessStructureRef,
          encryptionKey: encryptionKey,
        );
      } catch (e) {
        await controller.clearAllActionsNeeded();
        if (context.mounted) {
          showErrorSnackbar(
            context,
            "Couldn't start the health check: ${displayExceptionMessage(e)}",
          );
        }
        return null;
      }
      Future<HealthCheckState> ended() => handle.subState().watch().firstWhere(
        (state) => state != HealthCheckState.waitingForDevice,
      );
      try {
        final outcome = await select<HealthCheckState?>([
          ended(),
          cancelled.future.then((_) => null),
        ], catchError: (_) => null);

        if (outcome == null ||
            outcome == HealthCheckState.cancelled ||
            cancelled.isCompleted) {
          cancel();
          handle.cancel();
          // The coordinator ends a cancelled check, and tells the device, the next time it
          // polls. Returning only after that keeps the page from starting another check, whose
          // request would reach the device just ahead of that cancel.
          await ended().then<void>((_) {}, onError: (_) {});
          return null;
        }

        if (outcome == HealthCheckState.healthy) {
          await coord.healthCheckDone(
            deviceId: id,
            accessStructureRef: accessStructureRef,
          );
        }
        await controller.removeActionNeeded(id);
        return outcome;
      } finally {
        handle.dispose();
      }
    } finally {
      // Also on error: a disposed controller can no longer close its own dialog.
      await controller.clearAllActionsNeeded();
      if (_dialogController == controller) {
        _dialogController = null;
        _cancelRun = null;
      }
      controller.dispose();
      preparing.dispose();
    }
  }

  Future<bool> _replenishNonces(
    NonceRequest nonceRequest,
    DeviceId id,
    ValueNotifier<double?> progress,
  ) async {
    try {
      final last = await coord
          .replenishNonces(nonceRequest: nonceRequest, devices: [id])
          .map((state) {
            if (state.totalStreams > 0) {
              progress.value = state.completedStreams / state.totalStreams;
            }
            return state;
          })
          .firstWhere((state) => state.abort || state.isFinished());
      return !last.abort;
    } on StateError {
      return false;
    }
  }
}
