import 'dart:async';

import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/animated_gradient_card.dart';
import 'package:frostsnap/fullscreen_dialog_scaffold.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/restoration/error_view.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/theme.dart';

/// Opened by [show] when a restore can't finish straight away. Pops with the restored wallet, or
/// null if it wasn't restored.
class ConfirmRestoreDialog extends StatefulWidget {
  final RestorationId restorationId;
  final List<DeviceId> devices;
  final DeviceId? checkingWith;
  final Future<AccessStructureRef>? restoring;
  final String? failure;

  const ConfirmRestoreDialog._({
    required this.restorationId,
    required this.devices,
    this.checkingWith,
    this.restoring,
    this.failure,
  });

  /// Restores the wallet once one of [devices] has checked it against the backup entered on it,
  /// and returns it, or null if it wasn't restored. A plugged-in device usually answers at once,
  /// so the dialog opens only when no device is plugged in, the check fails, or there's no answer
  /// after two seconds. A device that refuses the wallet never answers, and the dialog tells the
  /// user to cancel.
  static Future<AccessStructureRef?> show(
    BuildContext context, {
    required RestorationId restorationId,
    required List<DeviceId> devices,
  }) async {
    final checkingWith = _firstConnected(devices, coord.deviceListState());
    Future<AccessStructureRef>? restoring;
    String? failure;
    if (checkingWith != null) {
      restoring = _finishRestoring(restorationId);
      final answered = await Future.any([
        restoring.then((_) => true, onError: (_) => true),
        Future.delayed(const Duration(seconds: 2), () => false),
      ]);
      if (answered) {
        try {
          return await restoring;
        } catch (e) {
          failure = displayExceptionMessage(e);
        }
      }
    }
    if (!context.mounted) return null;
    return MaybeFullscreenDialog.show<AccessStructureRef>(
      context: context,
      child: ConfirmRestoreDialog._(
        restorationId: restorationId,
        devices: devices,
        checkingWith: checkingWith,
        restoring: failure == null ? restoring : null,
        failure: failure,
      ),
    );
  }

  @override
  State<ConfirmRestoreDialog> createState() => _ConfirmRestoreDialogState();
}

DeviceId? _firstConnected(List<DeviceId> devices, DeviceListState state) {
  final connected = state.devices.map((device) => device.id).toSet();
  return devices.firstWhereOrNull(connected.contains);
}

Future<AccessStructureRef> _finishRestoring(RestorationId restorationId) async {
  final encryptionKey = await SecureKeyProvider.getEncryptionKey();
  return coord.finishRestoring(
    restorationId: restorationId,
    encryptionKey: encryptionKey,
  );
}

class _ConfirmRestoreDialogState extends State<ConfirmRestoreDialog> {
  late final StreamSubscription<DeviceListUpdate> _deviceListSubscription;
  late DeviceId? _checkingWith = widget.checkingWith;
  late String? _failure = widget.failure;

  @override
  void initState() {
    super.initState();
    final restoring = widget.restoring;
    if (restoring != null) _await(restoring);
    _deviceListSubscription = GlobalStreams.deviceListSubject.listen((update) {
      if (_checkingWith != null) return;
      final device = _firstConnected(widget.devices, update.state);
      if (device == null) return;
      setState(() => _checkingWith = device);
      _await(_finishRestoring(widget.restorationId));
    });
  }

  @override
  void dispose() {
    _deviceListSubscription.cancel();
    super.dispose();
  }

  String _name(DeviceId id) => coord.getDeviceName(id: id) ?? 'The device';

  Future<void> _await(Future<AccessStructureRef> restoring) async {
    try {
      final accessStructureRef = await restoring;
      if (mounted) Navigator.of(context).pop(accessStructureRef);
    } catch (e) {
      if (mounted) setState(() => _failure = displayExceptionMessage(e));
    }
  }

  void _cancel() {
    if (_failure != null || _checkingWith == null) {
      Navigator.of(context).pop();
    } else {
      // The wait ends with an error, which moves this to the failure step.
      coord.cancelProtocol();
    }
  }

  @override
  Widget build(BuildContext context) {
    final failure = _failure;
    final checkingWith = _checkingWith;
    final MultiStepDialogScaffold step;
    if (failure != null) {
      step = MultiStepDialogScaffold(
        stepKey: 'failed',
        title: const Text(''),
        body: SliverToBoxAdapter(
          child: ErrorView(title: 'Wallet not restored', message: failure),
        ),
        footer: Align(
          alignment: Alignment.centerRight,
          child: FilledButton(onPressed: _cancel, child: const Text('Close')),
        ),
      );
    } else if (checkingWith != null) {
      final name = _name(checkingWith);
      step = MultiStepDialogScaffold(
        stepKey: 'checking',
        title: const Text('Checking the wallet'),
        body: SliverToBoxAdapter(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              const Padding(
                padding: EdgeInsets.symmetric(vertical: 32),
                child: CircularProgressIndicator(),
              ),
              Text(
                'Keep $name plugged in while it checks the wallet against its backup. If $name shows an error, press Cancel.',
                textAlign: TextAlign.center,
              ),
            ],
          ),
        ),
        footer: Align(
          child: OutlinedButton(
            onPressed: _cancel,
            child: const Text('Cancel'),
          ),
        ),
      );
    } else {
      step = MultiStepDialogScaffold(
        stepKey: 'plugIn',
        title: const Text('Confirm with a device'),
        body: SliverToBoxAdapter(
          child: AnimatedGradientPrompt(
            icon: const Icon(Icons.usb_rounded),
            content: Text(
              'Plug in a device so this wallet can be checked against the restored backup.',
            ),
          ),
        ),
        footer: Align(
          child: OutlinedButton(
            onPressed: _cancel,
            child: const Text('Cancel'),
          ),
        ),
      );
    }
    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop) _cancel();
      },
      child: step,
    );
  }
}
