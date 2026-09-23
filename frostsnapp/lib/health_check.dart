import 'dart:async';

import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/animated_check.dart';
import 'package:frostsnap/backup_workflow.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/device_action_health_check.dart';
import 'package:frostsnap/device_action_upgrade.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/id_ext.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api/health_check.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:glowy_borders/glowy_borders.dart';
import 'package:rxdart/rxdart.dart';

const invalidSignatureExplanation =
    "This device's signature didn't verify. Unplug it and check again; if it happens again, don't rely on this device until it's been looked at.";

/// What the page shows for one device.
sealed class DeviceHealth {
  const DeviceHealth();
}

final class NotChecked extends DeviceHealth {
  const NotChecked();
}

final class Healthy extends DeviceHealth {
  final DateTime lastPassed;

  /// Passed during this visit to the page, so the row plays its check once.
  final bool justPassed;

  const Healthy({required this.lastPassed, this.justPassed = false});
}

final class InvalidSignature extends DeviceHealth {
  const InvalidSignature();
}

final class NeedsFirmwareUpgrade extends DeviceHealth {
  const NeedsFirmwareUpgrade();
}

class HealthCheckDevice {
  final DeviceId id;
  final int shareIndex;
  final String name;

  const HealthCheckDevice({
    required this.id,
    required this.shareIndex,
    required this.name,
  });
}

class HealthCheckPage extends StatefulWidget {
  final AccessStructure accessStructure;
  final ScrollController? scrollController;

  const HealthCheckPage({
    super.key,
    required this.accessStructure,
    this.scrollController,
  });

  @override
  State<HealthCheckPage> createState() => _HealthCheckPageState();
}

class _HealthCheckPageState extends State<HealthCheckPage> {
  late final DeviceActionHealthCheckController _checkController;
  late final DeviceActionUpgradeController _upgradeController;
  late final ValueStream<HealthCheckRecords> _records;

  /// Failures this visit, which the app does not remember, and which passes to animate.
  final _failed = <DeviceId>{};
  final _justPassed = <DeviceId>{};

  /// Whether each still-connected device passed the check it just ran. The card asks for such a
  /// device to be unplugged instead of offering another check, so it lasts one connection.
  final _checkedThisConnection = <DeviceId, bool>{};

  /// Bumped each time a device disconnects, so a check that returns after its device was unplugged
  /// and plugged back in can't mark the new connection as checked.
  final _connectionGeneration = <DeviceId, int>{};
  var _connected = <DeviceId>{};
  late final StreamSubscription<DeviceListUpdate> _deviceListSub;
  bool _checking = false;

  @override
  void initState() {
    super.initState();
    _checkController = DeviceActionHealthCheckController(
      accessStructure: widget.accessStructure,
    );
    _upgradeController = DeviceActionUpgradeController();
    _connected = coord.deviceListState().devices.map((d) => d.id).toSet();
    _deviceListSub = GlobalStreams.deviceListSubject.listen((update) {
      final connected = update.state.devices.map((d) => d.id).toSet();
      final gone = _connected.where((id) => !connected.contains(id)).toList();
      _connected = connected;
      if (gone.isEmpty) return;
      setState(() {
        for (final id in gone) {
          _connectionGeneration[id] = (_connectionGeneration[id] ?? 0) + 1;
          _checkedThisConnection.remove(id);
        }
      });
    });
    final accessStructureRef = widget.accessStructure.accessStructureRef();
    _records = coord
        .healthCheckResultsStream(accessStructureRef: accessStructureRef)
        .toBehaviorSubject();
  }

  @override
  void dispose() {
    _deviceListSub.cancel();
    _checkController.dispose();
    _upgradeController.dispose();
    super.dispose();
  }

  List<HealthCheckDevice> get _devices => widget.accessStructure
      .devices()
      .sortByKeyShareIndex(widget.accessStructure, (id) => id)
      .map(
        (id) => HealthCheckDevice(
          id: id,
          shareIndex:
              widget.accessStructure.getDeviceShortShareIndex(deviceId: id) ??
              0,
          name: coord.getDeviceName(id: id) ?? '',
        ),
      )
      .toList();

  DeviceHealth _healthOf(
    DeviceId id,
    HealthCheckRecords records,
    List<ConnectedDevice> connected,
  ) {
    final device = connected.firstWhereOrNull((d) => d.id == id);
    if (device != null && !device.supportsHealthCheck()) {
      return const NeedsFirmwareUpgrade();
    }
    if (_failed.contains(id)) return const InvalidSignature();
    final record = records.records.firstWhereOrNull(
      (record) => record.deviceId == id,
    );
    if (record == null) return const NotChecked();
    return Healthy(
      lastPassed: DateTime.fromMillisecondsSinceEpoch(
        record.lastPassed.toInt() * 1000,
      ),
      justPassed: _justPassed.contains(id),
    );
  }

  Future<void> _check(DeviceId id) async {
    final generation = _connectionGeneration[id] ?? 0;
    setState(() => _checking = true);
    try {
      final HealthCheckState? shown;
      try {
        shown = await _checkController.show(context, id);
      } catch (e) {
        if (mounted) {
          showErrorSnackbar(
            context,
            "The device is healthy, but the app couldn't save the result: $e",
          );
        }
        return;
      }
      if (!mounted || shown == null) return;
      final outcome = shown;
      final stillConnected =
          _connected.contains(id) &&
          (_connectionGeneration[id] ?? 0) == generation;
      setState(() {
        switch (outcome) {
          case HealthCheckState.healthy:
            _failed.remove(id);
            _justPassed.add(id);
            if (stillConnected) _checkedThisConnection[id] = true;
          case HealthCheckState.invalidSignature:
            _failed.add(id);
            if (stillConnected) _checkedThisConnection[id] = false;
          case HealthCheckState.waitingForDevice:
          case HealthCheckState.cancelled:
            break;
        }
      });
    } finally {
      if (mounted) setState(() => _checking = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);

    final topBar = TopBarSliver(
      title: Text('Health check'),
      leading: IconButton(
        icon: Icon(Icons.arrow_back),
        onPressed: () => Navigator.pop(context),
      ),
      showClose: false,
    );

    final body = SliverToBoxAdapter(
      child: Padding(
        padding: const EdgeInsets.all(16.0),
        child: StreamBuilder<DeviceListUpdate>(
          stream: GlobalStreams.deviceListSubject,
          builder: (context, deviceListSnapshot) {
            final connected = deviceListSnapshot.data?.state.devices ?? [];
            final connectedId = connected.length == 1
                ? connected.first.id
                : null;
            return StreamBuilder<HealthCheckRecords>(
              stream: _records,
              builder: (context, recordsSnapshot) {
                final records = recordsSnapshot.data;
                if (records == null) {
                  return const Center(
                    child: Padding(
                      padding: EdgeInsets.all(16.0),
                      child: LinearProgressIndicator(),
                    ),
                  );
                }
                final devices = _devices;
                final now = DateTime.now();
                final allPassed = devices.every(
                  (device) => records.records.any(
                    (record) => record.deviceId == device.id,
                  ),
                );

                return Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    Text(
                      'Connect each device to check it can still sign. Nothing is sent and no funds move.',
                      style: theme.textTheme.bodyMedium,
                    ),
                    const SizedBox(height: 16),
                    Container(
                      padding: const EdgeInsets.all(12),
                      decoration: BoxDecoration(
                        color: theme.colorScheme.surfaceContainerHighest,
                        borderRadius: BorderRadius.circular(8),
                      ),
                      child: Row(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Icon(
                            Icons.info_outline,
                            color: theme.colorScheme.primary,
                          ),
                          const SizedBox(width: 12),
                          Expanded(
                            child: Text(
                              'The device signs a test that can never be spent. A pass means this key still works; it does not check your physical backup.',
                              style: theme.textTheme.bodyMedium,
                            ),
                          ),
                        ],
                      ),
                    ),
                    const SizedBox(height: 24),
                    for (final device in devices)
                      HealthCheckDeviceRow(
                        device: device,
                        health: _healthOf(device.id, records, connected),
                        isConnected:
                            connectedId != null && connectedId == device.id,
                        now: now,
                      ),
                    const SizedBox(height: 16),
                    _connectionCard(context, connected, records),
                    const SizedBox(height: 24),
                    Center(child: HealthCheckFooter(allPassed: allPassed)),
                  ],
                );
              },
            );
          },
        ),
      ),
    );

    return CustomScrollView(
      controller: widget.scrollController,
      shrinkWrap: true,
      physics: ClampingScrollPhysics(),
      slivers: [
        topBar,
        body,
        SliverSafeArea(sliver: SliverToBoxAdapter()),
      ],
    );
  }

  Widget _connectionCard(
    BuildContext context,
    List<ConnectedDevice> connected,
    HealthCheckRecords records,
  ) {
    final theme = Theme.of(context);
    Widget content;
    IconData icon;
    Color? iconColor;

    if (connected.length > 1) {
      icon = Icons.warning_sharp;
      iconColor = theme.colorScheme.primary;
      content = Text(
        'Multiple devices connected. Connect one device at a time.',
      );
    } else if (connected.length == 1) {
      final device = connected.first;
      final shareIndex = widget.accessStructure.getDeviceShortShareIndex(
        deviceId: device.id,
      );
      if (shareIndex == null) {
        icon = Icons.info_rounded;
        iconColor = null;
        content = Text('Unknown device connected. Please check your device.');
      } else {
        final health = _healthOf(device.id, records, connected);
        icon = Icons.usb_rounded;
        iconColor = theme.colorScheme.primary;
        final justChecked = _checkedThisConnection[device.id];
        content = Row(
          crossAxisAlignment: CrossAxisAlignment.center,
          spacing: 12,
          children: [
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  DeviceWithShareIndex(
                    shareIndex: shareIndex,
                    deviceName: coord.getDeviceName(id: device.id) ?? '',
                  ),
                  Text(
                    'Connected',
                    style: theme.textTheme.bodySmall?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
                  if (health is InvalidSignature)
                    Padding(
                      padding: const EdgeInsets.only(top: 8),
                      child: Text(
                        invalidSignatureExplanation,
                        style: theme.textTheme.bodyMedium?.copyWith(
                          color: theme.colorScheme.error,
                        ),
                      ),
                    ),
                ],
              ),
            ),
            if (justChecked != null)
              UnplugDeviceStatus(passed: justChecked)
            else
              _cardAction(device),
          ],
        );
      }
    } else {
      icon = Icons.usb_rounded;
      iconColor = null;
      content = Text('Plug in a device to check it');
    }

    return AnimatedGradientBorder(
      stretchAlongAxis: true,
      borderSize: 1.0,
      glowSize: 5.0,
      animationTime: 6,
      borderRadius: BorderRadius.circular(12.0),
      gradientColors: [
        theme.colorScheme.outlineVariant,
        theme.colorScheme.primary,
        theme.colorScheme.secondary,
        theme.colorScheme.tertiary,
      ],
      child: Card.filled(
        margin: EdgeInsets.all(0.0),
        color: theme.colorScheme.surfaceContainerHigh,
        child: Padding(
          padding: const EdgeInsets.all(16.0),
          child: ConstrainedBox(
            constraints: BoxConstraints(minHeight: 48),
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.center,
              children: [
                Icon(icon, color: iconColor),
                const SizedBox(width: 12),
                Expanded(child: content),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _cardAction(ConnectedDevice device) {
    if (!device.supportsHealthCheck()) {
      if (device.needsFirmwareUpgrade()) {
        return FilledButton(
          onPressed: () => _upgradeController.run(context),
          child: Text('Upgrade firmware'),
        );
      }
      return const HealthCheckStatus(health: NeedsFirmwareUpgrade());
    }
    return FilledButton(
      onPressed: _checking ? null : () => _check(device.id),
      child: const Text('Check'),
    );
  }
}

/// Shown in place of the Check button once a connected device has been checked, so the next check
/// always starts from a fresh connection.
class UnplugDeviceStatus extends StatelessWidget {
  final bool passed;

  const UnplugDeviceStatus({super.key, required this.passed});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final color = passed ? theme.colorScheme.primary : theme.colorScheme.error;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.end,
      mainAxisSize: MainAxisSize.min,
      children: [
        Row(
          mainAxisSize: MainAxisSize.min,
          spacing: 4,
          children: [
            Icon(
              passed ? Icons.check : Icons.error_outline,
              size: 18,
              color: color,
            ),
            Text(
              passed ? 'Check successful' : "Signature didn't verify",
              style: theme.textTheme.bodyMedium?.copyWith(color: color),
            ),
          ],
        ),
        Text(
          'Unplug device',
          style: theme.textTheme.bodySmall?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
      ],
    );
  }
}

class HealthCheckDeviceRow extends StatelessWidget {
  final HealthCheckDevice device;
  final DeviceHealth health;
  final bool isConnected;
  final DateTime now;

  const HealthCheckDeviceRow({
    super.key,
    required this.device,
    required this.health,
    required this.isConnected,
    required this.now,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return ListTile(
      dense: true,
      title: Row(
        spacing: 4,
        crossAxisAlignment: CrossAxisAlignment.center,
        mainAxisSize: MainAxisSize.min,
        children: [
          Text(
            "Key #${device.shareIndex}",
            style: theme.textTheme.bodyMedium?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
              fontWeight: FontWeight.w500,
            ),
          ),
          Flexible(
            child: Text(
              device.name,
              style: theme.textTheme.bodyMedium?.copyWith(
                fontWeight: FontWeight.w500,
              ),
              softWrap: true,
            ),
          ),
        ],
      ),
      subtitle: isConnected && health is InvalidSignature
          ? Text(
              invalidSignatureExplanation,
              style: theme.textTheme.bodySmall?.copyWith(
                color: theme.colorScheme.error,
              ),
            )
          : null,
      trailing: HealthCheckStatus(health: health, now: now),
    );
  }
}

class HealthCheckStatus extends StatelessWidget {
  final DeviceHealth health;
  final DateTime? now;

  const HealthCheckStatus({super.key, required this.health, this.now});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final secondary = theme.textTheme.bodyMedium?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    return switch (health) {
      NotChecked() => Text('Not checked yet', style: secondary),
      NeedsFirmwareUpgrade() => Text(
        'Needs firmware upgrade',
        style: secondary,
      ),
      InvalidSignature() => Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4,
        children: [
          Icon(Icons.error_outline, size: 18, color: theme.colorScheme.error),
          Text(
            "Signature didn't verify",
            style: theme.textTheme.bodyMedium?.copyWith(
              color: theme.colorScheme.error,
            ),
          ),
        ],
      ),
      Healthy(:final lastPassed, :final justPassed) => _HealthyStatus(
        lastPassed: lastPassed,
        now: now ?? DateTime.now(),
        animate: justPassed,
      ),
    };
  }
}

class _HealthyStatus extends StatefulWidget {
  final DateTime lastPassed;
  final DateTime now;
  final bool animate;

  const _HealthyStatus({
    required this.lastPassed,
    required this.now,
    required this.animate,
  });

  @override
  State<_HealthyStatus> createState() => _HealthyStatusState();
}

class _HealthyStatusState extends State<_HealthyStatus> {
  static const _drawTime = Duration(milliseconds: 700);
  static const _fadeTime = Duration(milliseconds: 300);
  Timer? _settle;
  bool _drawing = false;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (widget.animate && _settle == null) _draw();
  }

  @override
  void didUpdateWidget(_HealthyStatus old) {
    super.didUpdateWidget(old);
    final newPass = !old.animate || widget.lastPassed != old.lastPassed;
    if (widget.animate && newPass) _draw();
  }

  void _draw() {
    if (MediaQuery.of(context).disableAnimations) return;
    _settle?.cancel();
    _drawing = true;
    _settle = Timer(_drawTime, () {
      if (mounted) setState(() => _drawing = false);
    });
  }

  @override
  void dispose() {
    _settle?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final since = humanReadableTimeDifference(widget.now, widget.lastPassed);
    // The text is laid out while the check draws, so fading it in never resizes the row.
    return Row(
      mainAxisSize: MainAxisSize.min,
      spacing: 4,
      children: [
        SizedBox.square(
          dimension: 18,
          child: AnimatedSwitcher(
            duration: _fadeTime,
            child: _drawing
                ? const AnimatedCheckCircle(key: ValueKey('drawing'), size: 18)
                : Icon(
                    Icons.check,
                    key: const ValueKey('drawn'),
                    size: 18,
                    color: theme.colorScheme.primary,
                  ),
          ),
        ),
        AnimatedOpacity(
          opacity: _drawing ? 0 : 1,
          duration: _fadeTime,
          child: Row(
            mainAxisSize: MainAxisSize.min,
            spacing: 4,
            children: [
              Text(
                'Healthy',
                style: theme.textTheme.bodyMedium?.copyWith(
                  color: theme.colorScheme.primary,
                ),
              ),
              Text(
                '· ${since[0].toLowerCase()}${since.substring(1)}',
                style: theme.textTheme.bodySmall?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }
}

class HealthCheckFooter extends StatelessWidget {
  final bool allPassed;

  const HealthCheckFooter({super.key, required this.allPassed});

  @override
  Widget build(BuildContext context) => allPassed
      ? FilledButton(
          onPressed: () => Navigator.popUntil(context, (r) => r.isFirst),
          child: const Text('Done'),
        )
      : TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('Finish later'),
        );
}

/// Recommends a health check straight after [accessStructure]'s wallet has been restored, and
/// opens it if the user agrees. Declining is fine: the check stays in More Actions.
Future<void> offerHealthCheckAfterRecovery(
  BuildContext context,
  AccessStructure accessStructure,
) async {
  final runCheck = await showDialog<bool>(
    context: context,
    builder: (context) => AlertDialog(
      icon: const Icon(Icons.health_and_safety_rounded),
      title: const Text('Wallet restored'),
      content: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 480),
        child: const Text(
          'We recommend a health check now to confirm each device can still sign. Nothing is sent and no funds move.',
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context, false),
          child: const Text('Not now'),
        ),
        FilledButton(
          onPressed: () => Navigator.pop(context, true),
          child: const Text('Run health check'),
        ),
      ],
    ),
  );
  if (runCheck != true || !context.mounted) return;

  final page = HealthCheckPage(accessStructure: accessStructure);
  await MaybeFullscreenDialog.show(
    context: context,
    child:
        SuperWalletContext.of(context)?.tryWrapInWalletContext(
          keyId: accessStructure.accessStructureRef().keyId,
          child: page,
        ) ??
        page,
  );
}
