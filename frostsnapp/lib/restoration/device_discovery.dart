import 'dart:async';
import 'package:flutter/material.dart';
import 'package:frostsnap/animated_gradient_card.dart';
import 'package:frostsnap/fullscreen_dialog_scaffold.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/restoration/recovery_flow.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/restoration/target_device.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/recovery.dart';
import 'package:frostsnap/wallet_key_mismatch.dart';

class RecoveryFlowWithDiscovery extends StatefulWidget {
  final RecoveryContext recoveryContext;

  const RecoveryFlowWithDiscovery({super.key, required this.recoveryContext});

  @override
  State<RecoveryFlowWithDiscovery> createState() =>
      _RecoveryFlowWithDiscoveryState();
}

class _RecoveryFlowWithDiscoveryState extends State<RecoveryFlowWithDiscovery> {
  /// Outlives each flow: once a save may have reached a device, the flow
  /// restarts in a context that continues where the save went.
  late RecoveryContext _recoveryContext = widget.recoveryContext;
  TargetDevice? _targetDevice;
  RecoverShare? _recoverShare;

  /// The device whose save the last flow couldn't confirm.
  DeviceId? _unconfirmedSaveOn;

  /// Counts restarts. After one, discovery can pick a device that is still
  /// plugged in while the previous flow is animating out. A new flow under
  /// that flow's key would take over its state, so each attempt keys its
  /// children apart.
  int _attempt = 0;

  void _restart(RecoveryContext recoveryContext) {
    setState(() {
      _recoveryContext = recoveryContext;
      // A flow restarts only from its unconfirmed save's warning, and its
      // device is the one the save went to.
      _unconfirmedSaveOn = _targetDevice?.id;
      _targetDevice = null;
      _recoverShare = null;
      _attempt++;
    });
  }

  @override
  Widget build(BuildContext context) {
    final targetDevice = _targetDevice;
    // Back is handled once, by whichever child is current. Once a device is
    // picked, the flow's controller alone decides what Back does, so this
    // stays out of it, even while discovery is still animating out. Leaving
    // discovery hands back the restoration, so the wallet list can show it.
    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) {
        if (didPop || _targetDevice != null) return;
        Navigator.of(context).pop(_recoveryContext.currentRestorationId);
      },
      child: _buildChild(targetDevice),
    );
  }

  Widget _buildChild(TargetDevice? targetDevice) {
    return AnimatedSwitcher(
      duration: Durations.medium4,
      child: targetDevice != null
          ? WalletRecoveryFlow(
              key: ValueKey(('recovery_flow', _attempt)),
              recoveryContext: _recoveryContext,
              targetDevice: targetDevice,
              recoverShare: _recoverShare,
              onRestart: _restart,
            )
          : DeviceDiscoveryWidget(
              key: ValueKey(('device_discovery', _attempt)),
              recoveryContext: _recoveryContext,
              unconfirmedSaveOn: _unconfirmedSaveOn,
              onDeviceReady: (targetDevice, recoverShare) {
                setState(() {
                  _targetDevice = targetDevice;
                  _recoverShare = recoverShare;
                });
              },
            ),
    );
  }
}

class DeviceDiscoveryWidget extends StatefulWidget {
  final RecoveryContext recoveryContext;
  final Function(TargetDevice targetDevice, RecoverShare? recoverShare)
  onDeviceReady;

  /// The device whose save the app couldn't confirm, when Try Again brought
  /// the user here. Only its share can have reached where it was going
  /// unseen.
  final DeviceId? unconfirmedSaveOn;

  const DeviceDiscoveryWidget({
    super.key,
    required this.recoveryContext,
    required this.onDeviceReady,
    this.unconfirmedSaveOn,
  });

  @override
  State<DeviceDiscoveryWidget> createState() => _DeviceDiscoveryWidgetState();
}

class _DeviceDiscoveryWidgetState extends State<DeviceDiscoveryWidget> {
  StreamSubscription<WaitForSingleDeviceState>? _stateSubscription;
  WaitForSingleDeviceState? _currentState;
  String? _errorMessage;

  @override
  void initState() {
    super.initState();
    startSubscription();
  }

  void startSubscription() {
    _stateSubscription?.cancel();
    _stateSubscription = coord.waitForSingleDevice().listen((state) {
      if (mounted) {
        setState(() {
          _currentState = state;
        });

        switch (state) {
          case WaitForSingleDeviceState_BlankDevice(:final deviceId):
            _handleBlankDevice(deviceId);
            break;
          case WaitForSingleDeviceState_DeviceWithShare(
            :final deviceId,
            :final share,
          ):
            _handleDeviceWithShare(deviceId, share);
            break;
          case WaitForSingleDeviceState_NoDevice():
          case WaitForSingleDeviceState_TooManyDevices():
          case WaitForSingleDeviceState_WaitingForDevice():
            break;
        }
      }
    });
  }

  @override
  void dispose() {
    _stateSubscription?.cancel();
    super.dispose();
  }

  void _leave() => Navigator.of(context).maybePop();

  void _handleBlankDevice(deviceId) {
    final targetDevice = TargetDevice(deviceId);
    widget.onDeviceReady(targetDevice, null);
  }

  Future<void> _handleDeviceWithShare(deviceId, RecoverShare share) async {
    // Any other device's share is checked as usual, even one already added.
    if (share.heldBy == widget.unconfirmedSaveOn && _alreadyAdded(share)) {
      _leave();
      return;
    }
    final error = await _validateShare(share);

    if (error != null) {
      setState(() {
        _errorMessage = error;
      });
      return;
    }

    final targetDevice = TargetDevice(deviceId);
    widget.onDeviceReady(targetDevice, share);
  }

  /// A save the app reported unconfirmed may still have been confirmed just
  /// after, so the share can already be where it was going: nothing is left
  /// to do with it.
  bool _alreadyAdded(RecoverShare share) => switch (widget.recoveryContext) {
    ContinuingRestorationContext(:final restorationId) =>
      coord
              .getRestorationState(restorationId: restorationId)
              ?.accessStructure
              .hasGotShare(
                deviceId: share.heldBy,
                shareImage: share.heldShare.shareImage,
              ) ??
          false,
    AddingToWalletContext(:final accessStructureRef) => coord.walletHasShare(
      accessStructureRef: accessStructureRef,
      recoverShare: share,
    ),
    NewRestorationContext() => false,
  };

  Future<String?> _validateShare(RecoverShare share) async {
    switch (widget.recoveryContext) {
      case NewRestorationContext():
        final encryptionKey = await SecureKeyProvider.getEncryptionKey();
        final error = await coord.checkStartRestoringKeyFromDeviceShare(
          recoverShare: share,
          encryptionKey: encryptionKey,
        );
        return error?.toString();

      case ContinuingRestorationContext(:final restorationId):
        final encryptionKey = await SecureKeyProvider.getEncryptionKey();
        final error = await coord.checkContinueRestoringWalletFromDeviceShare(
          restorationId: restorationId,
          recoverShare: share,
          encryptionKey: encryptionKey,
        );
        return error?.toString();

      case AddingToWalletContext(:final accessStructureRef):
        final encryptionKey = await existingWalletKey(
          context: mounted ? context : null,
          accessStructureRef: accessStructureRef,
          action: 'recover this key into the wallet',
        );
        if (encryptionKey == null) {
          // existingWalletKey has already surfaced the specific outcome (the
          // recovery dialog, or an ordinary error for a transient/unknown
          // failure). Only that dialog may assert recovery is required, so keep
          // this inline result neutral and retryable.
          return 'Could not verify this share right now.';
        }
        final error = await coord.checkRecoverShare(
          accessStructureRef: accessStructureRef,
          recoverShare: share,
          encryptionKey: encryptionKey,
        );
        return error?.toString();
    }
  }

  String _getPromptText() {
    return switch (widget.recoveryContext) {
      ContinuingRestorationContext(:final restorationId) => () {
        final name = coord
            .getRestorationState(restorationId: restorationId)!
            .keyName;
        return 'Plug in a Frostsnap to continue restoring "$name".';
      }(),
      AddingToWalletContext(:final accessStructureRef) => () {
        final name = coord
            .getFrostKey(keyId: accessStructureRef.keyId)!
            .keyName();
        return 'Plug in a Frostsnap to add it to "$name".';
      }(),
      NewRestorationContext() =>
        'Plug in a Frostsnap device to begin wallet restoration.',
    };
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return FullscreenDialogScaffold(
      title: Text(
        _errorMessage != null ? 'Incompatible Device' : 'Restore from device',
      ),
      leading: IconButton(
        icon: Icon(Icons.arrow_back_rounded),
        onPressed: _leave,
        tooltip: 'Cancel',
      ),
      // Closing leaves as Cancel does, through the PopScope that hands back
      // the restoration.
      onClose: _leave,
      body: SliverToBoxAdapter(child: Center(child: _buildContent(theme))),
    );
  }

  Widget _buildContent(ThemeData theme) {
    if (_errorMessage != null) {
      return _buildErrorCard(theme);
    }

    return switch (_currentState) {
      WaitForSingleDeviceState_NoDevice() => _buildWaitingCard(theme),
      WaitForSingleDeviceState_WaitingForDevice() => _buildDetectedCard(theme),
      WaitForSingleDeviceState_TooManyDevices() => _buildWaitingCard(theme),
      _ => _buildWaitingCard(theme),
    };
  }

  Widget _buildErrorCard(ThemeData theme) {
    return ConstrainedBox(
      constraints: const BoxConstraints(maxWidth: 400),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(Icons.error_outline, size: 64, color: theme.colorScheme.error),
          const SizedBox(height: 16),
          Text('Incompatible Device', style: theme.textTheme.headlineSmall),
          const SizedBox(height: 12),
          Text(_errorMessage!, textAlign: TextAlign.center),
          const SizedBox(height: 24),
          Row(
            mainAxisAlignment: MainAxisAlignment.center,
            spacing: 12,
            children: [
              TextButton(
                onPressed: () {
                  setState(() {
                    startSubscription();
                    _errorMessage = null;
                  });
                },
                child: const Text('Try Another Device'),
              ),
              FilledButton(onPressed: _leave, child: const Text('Cancel')),
            ],
          ),
        ],
      ),
    );
  }

  Widget _buildWaitingCard(ThemeData theme) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        Icon(Icons.usb_rounded, size: 64, color: theme.colorScheme.primary),
        const SizedBox(height: 16),
        IntrinsicWidth(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              ListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                leading: ImageIcon(
                  AssetImage('assets/icons/device2.png'),
                  size: 24,
                ),
                title: Text('To restore from a device with a key: plug it in'),
              ),
              ListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                leading: Icon(Icons.description_outlined, size: 24),
                title: Text(
                  'To enter a seed word backup: plug in a blank device',
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 16),
        Builder(
          builder: (context) {
            final isTooManyDevices =
                _currentState is WaitForSingleDeviceState_TooManyDevices;
            final theme = Theme.of(context);
            return AnimatedGradientPrompt(
              icon: Icon(
                isTooManyDevices
                    ? Icons.warning_amber_rounded
                    : Icons.info_rounded,
                color: isTooManyDevices ? theme.colorScheme.error : null,
              ),
              content: Text(
                isTooManyDevices
                    ? 'Multiple devices detected. Please disconnect all but one device.'
                    : _getPromptText(),
              ),
            );
          },
        ),
        const SizedBox(height: 24),
        TextButton(onPressed: _leave, child: const Text('Cancel')),
      ],
    );
  }

  Widget _buildDetectedCard(ThemeData theme) {
    return ConstrainedBox(
      constraints: const BoxConstraints(maxWidth: 400),
      child: _buildCardContent(
        theme: theme,
        icon: Icons.usb_rounded,
        title: 'Device Detected',
        content: 'Reading device information...',
        actions: [const CircularProgressIndicator()],
        actionsAlignment: MainAxisAlignment.center,
      ),
    );
  }

  Widget _buildCardContent({
    required ThemeData theme,
    required IconData icon,
    required String title,
    required String content,
    required List<Widget> actions,
    MainAxisAlignment actionsAlignment = MainAxisAlignment.center,
  }) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Icon(icon, size: 64, color: theme.colorScheme.primary),
        const SizedBox(height: 16),
        Text(title, style: theme.textTheme.headlineSmall),
        const SizedBox(height: 12),
        Text(content, textAlign: TextAlign.center),
        const SizedBox(height: 24),
        Row(
          mainAxisAlignment: actionsAlignment,
          spacing: 12,
          children: actions,
        ),
      ],
    );
  }
}
