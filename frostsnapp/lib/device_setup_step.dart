import 'dart:async';
import 'dart:collection';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:frostsnap/animated_gradient_card.dart';
import 'package:frostsnap/device_action_upgrade.dart';
import 'package:frostsnap/device_identity_art.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/firmware.dart';
import 'package:frostsnap/src/rust/api/name.dart';
import 'package:frostsnap/wallet_device_list.dart';
import 'package:rxdart/rxdart.dart';
import 'package:sliver_tools/sliver_tools.dart';

class DeviceSetupProtocol {
  const DeviceSetupProtocol();

  Stream<DeviceListUpdate> get deviceListUpdates =>
      GlobalStreams.deviceListSubject;

  FirmwareUpgradeEligibility firmwareUpgradeEligibility(
    ConnectedDevice device,
  ) => device.firmwareUpgradeEligibility();

  /// Whether the device was sent the name. A name it can't take, like one
  /// past the length limit that an IME is still composing, isn't sent.
  bool updateNamePreview(DeviceId id, String name) {
    try {
      coord.updateNamePreview(id: id, name: name);
      return true;
    } on AnyhowException {
      return false;
    }
  }

  void sendCancel(DeviceId id) => coord.sendCancel(id: id);
}

/// The ids in [names] whose chosen name collides (case-insensitively, after
/// trimming) with another named device, considering only devices in
/// [participants].
///
/// [names] is retained across disconnects, so an entry may name a device that is
/// no longer part of the keygen. Restricting the comparison to [participants]
/// (the currently connected devices) means a name freed by a disconnected device
/// can be reused by a remaining device without a false collision.
Set<DeviceId> duplicateNamedDeviceIdsAmong(
  Set<DeviceId> participants,
  Map<DeviceId, String> names,
) {
  final counts = <String, int>{};
  for (final entry in names.entries) {
    if (!participants.contains(entry.key)) continue;
    final key = entry.value.trim().toLowerCase();
    if (key.isEmpty) continue;
    counts.update(key, (c) => c + 1, ifAbsent: () => 1);
  }
  final dups = <DeviceId>{};
  names.forEach((id, name) {
    if (!participants.contains(id)) return;
    final key = name.trim().toLowerCase();
    if (key.isNotEmpty && (counts[key] ?? 0) > 1) dups.add(id);
  });
  return dups;
}

/// The connected devices and the names chosen for them before keygen.
///
/// A name is sent to its device as a preview, which the device commits when
/// keygen finalizes. Names outlive a disconnect: a device that comes back gets
/// its preview again. Disposing cancels the previews on every connected device.
class DeviceSetupController extends ChangeNotifier {
  DeviceSetupController({
    DeviceSetupProtocol protocol = const DeviceSetupProtocol(),
  }) : _protocol = protocol {
    _sub = _protocol.deviceListUpdates.listen(_onDeviceListUpdate);
  }

  final DeviceSetupProtocol _protocol;
  late final StreamSubscription<DeviceListUpdate> _sub;
  final _updates = BehaviorSubject<DeviceListUpdate>();
  late final Stream<DeviceListUpdate> _updatesStream = _updates.stream;
  List<ConnectedDevice> _devices = const [];
  final Map<DeviceId, String> _names = {};
  Set<DeviceId> _participants = const {};

  /// Whether the user is naming the devices. The page turns this off once the
  /// names are settled and something else sends them, and dispose turns it off
  /// for good. While it's off a device that comes back gets no preview, and an
  /// edit is ignored, such as a late one from a name field still sliding off
  /// screen.
  bool editing = true;

  /// Replays the latest update, so a list mounted at any time starts from the
  /// same devices this controller sees.
  Stream<DeviceListUpdate> get updates => _updatesStream;

  List<ConnectedDevice> get devices => _devices;
  int get connectedDeviceCount => _devices.length;
  Set<DeviceId> get connectedIds => _devices.map((dev) => dev.id).toSet();

  /// Includes names of devices that have since disconnected.
  Map<DeviceId, String> get names => UnmodifiableMapView(_names);

  FirmwareUpgradeEligibility eligibility(ConnectedDevice device) =>
      _protocol.firmwareUpgradeEligibility(device);

  bool get devicesCanUpgrade => _devices.any(
    (dev) => eligibility(dev) is FirmwareUpgradeEligibility_CanUpgrade,
  );
  bool get devicesIncompatible => _devices.any(
    (dev) => eligibility(dev) is FirmwareUpgradeEligibility_CannotUpgrade,
  );
  bool get devicesUsed => _devices.any((dev) => dev.name != null);

  /// Two devices in one wallet must not share a name, so these block
  /// continuing.
  Set<DeviceId> get duplicateNamedDeviceIds =>
      duplicateNamedDeviceIdsAmong(connectedIds, _names);

  bool get ready =>
      _devices.isNotEmpty &&
      !devicesCanUpgrade &&
      !devicesUsed &&
      !devicesIncompatible &&
      duplicateNamedDeviceIds.isEmpty &&
      _devices.every((dev) => _names.containsKey(dev.id));

  void _onDeviceListUpdate(DeviceListUpdate update) {
    _devices = update.state.devices;
    if (editing) {
      for (final change in update.changes) {
        if (change.kind != DeviceListChangeKind.added) continue;
        _preview(change.device.id);
      }
    }
    _updates.add(update);
    notifyListeners();
  }

  /// Shows every connected device its name again, for one that may have lost
  /// it to a cancel or to a reconnect while previews were off.
  void previewNamesAgain() {
    for (final device in _devices) {
      _preview(device.id);
    }
  }

  void _preview(DeviceId id) {
    final name = _names[id];
    if (name != null) _protocol.updateNamePreview(id, name);
  }

  void setDeviceName(DeviceId id, String name) {
    if (!editing) return;
    final trimmed = name.trim();
    if (trimmed.isNotEmpty) {
      // A name the device can't take changes nothing, so the device and this
      // keep the last name it was shown.
      if (!_protocol.updateNamePreview(id, trimmed)) return;
      _names[id] = trimmed;
    } else {
      _names.remove(id);
      _protocol.sendCancel(id);
    }
    notifyListeners();
  }

  /// The devices confirmed for the wallet by the last [confirm].
  Set<DeviceId> get participants => _participants;

  /// Keygen panics a device that finalizes without a name, so every
  /// participant needs one, even one that has since disconnected.
  bool get participantsNamed => _participants.every(_names.containsKey);

  /// Freezes the connected devices as the wallet's participants, replacing any
  /// earlier confirmation, and returns them.
  Set<DeviceId> confirm() {
    _participants = Set.unmodifiable(connectedIds);
    return _participants;
  }

  @override
  void dispose() {
    editing = false;
    _sub.cancel();
    _updates.close();
    for (final device in _devices) {
      _protocol.sendCancel(device.id);
    }
    super.dispose();
  }
}

/// Add devices: the connected devices, a name field for each that can join,
/// and what is stopping the rest. A sliver.
class DeviceSetupView extends StatelessWidget {
  const DeviceSetupView({super.key, required this.controller});

  final DeviceSetupController controller;

  // The list's subscription and the typed names belong to one controller, so
  // a new controller must start them over rather than inherit them.
  @override
  Widget build(BuildContext context) =>
      _DeviceSetupBody(key: ObjectKey(controller), controller: controller);
}

class _DeviceSetupBody extends StatefulWidget {
  const _DeviceSetupBody({super.key, required this.controller});

  final DeviceSetupController controller;

  @override
  State<_DeviceSetupBody> createState() => _DeviceSetupBodyState();
}

class _DeviceSetupBodyState extends State<_DeviceSetupBody> {
  final Map<DeviceId, TextEditingController> _nameControllers = {};
  final Map<DeviceId, FocusNode> _nameFocusNodes = {};
  // Created on first use: it subscribes to the coordinator's device stream.
  DeviceActionUpgradeController? _upgradeController;

  Future<bool> _upgrade(BuildContext context) =>
      (_upgradeController ??= DeviceActionUpgradeController()).run(context);

  @override
  void dispose() {
    for (final c in _nameControllers.values) {
      c.dispose();
    }
    for (final n in _nameFocusNodes.values) {
      n.dispose();
    }
    _upgradeController?.dispose();
    super.dispose();
  }

  FocusNode _focusNode(DeviceId id) =>
      _nameFocusNodes.putIfAbsent(id, () => FocusNode());

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final theme = Theme.of(context);
    final parentCtx = context;
    return ListenableBuilder(
      listenable: ctrl,
      builder: (context, _) => MultiSliver(
        children: [
          SliverDeviceList(
            updates: ctrl.updates,
            deviceBuilder: (context, device) => AddDeviceRow(
              device: device,
              eligibility: ctrl.eligibility(device),
              nameEditor: (context) => DeviceNameField(
                controller: _nameControllers.putIfAbsent(
                  device.id,
                  () => TextEditingController(text: ctrl.names[device.id]),
                ),
                focusNode: _focusNode(device.id),
                isDuplicate: ctrl.duplicateNamedDeviceIds.contains(device.id),
                onChanged: (name) => ctrl.setDeviceName(device.id, name),
              ),
              onEditName: () => _focusNode(device.id).requestFocus(),
              onUpgrade: () async => await _upgrade(parentCtx),
            ),
          ),
          if (ctrl.devicesCanUpgrade && !ctrl.devicesIncompatible)
            SliverToBoxAdapter(
              child: Card.outlined(
                margin: EdgeInsets.symmetric(vertical: 8),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    ListTile(
                      dense: true,
                      contentPadding: EdgeInsets.symmetric(horizontal: 16),
                      title: Text(
                        'One or more devices require a firmware update before continuing.',
                      ),
                      leading: Icon(
                        Icons.system_update_alt_rounded,
                        color: Colors.orange,
                      ),
                      trailing: TextButton(
                        onPressed: () async => await _upgrade(context),
                        child: Text('Start Upgrade'),
                      ),
                      onTap: () async => await _upgrade(context),
                    ),
                  ],
                ),
              ),
            ),
          if (ctrl.devicesIncompatible)
            SliverToBoxAdapter(
              child: Card.outlined(
                margin: EdgeInsets.symmetric(vertical: 8),
                child: ListTile(
                  dense: true,
                  contentPadding: EdgeInsets.symmetric(horizontal: 16),
                  title: Text(
                    'One or more devices have incompatible firmware. Unplug them to continue.',
                  ),
                  leading: Icon(
                    Icons.warning_rounded,
                    color: theme.colorScheme.error,
                  ),
                ),
              ),
            ),
          SliverToBoxAdapter(
            child: AnimatedGradientCard(
              child: ListTile(
                dense: true,
                title: Text(
                  'Plug in all devices to include them in this wallet.',
                ),
                contentPadding: EdgeInsets.symmetric(horizontal: 16),
                leading: Icon(Icons.info_rounded),
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// One connected device on Add devices: its art, its name, and anything stopping it from joining
/// the wallet.
class AddDeviceRow extends StatelessWidget {
  const AddDeviceRow({
    super.key,
    required this.device,
    required this.eligibility,
    required this.nameEditor,
    required this.onEditName,
    required this.onUpgrade,
  });

  final ConnectedDevice device;
  final FirmwareUpgradeEligibility eligibility;

  /// Built only for a device that can be named here.
  final WidgetBuilder nameEditor;
  final VoidCallback onEditName;
  final VoidCallback onUpgrade;

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final art = DeviceIdentityArt.forDevice(device, focusable: false);

    if (device.name case final name?) {
      return DeviceArtCard(
        focusable: false,
        art: art,
        main: DeviceNameText(name),
        notice: DeviceNotice(
          icon: Icons.warning_rounded,
          title: 'Already holds a key',
          detail: 'Unplug to continue',
          color: cs.error,
        ),
      );
    }

    return switch (eligibility) {
      FirmwareUpgradeEligibility_UpToDate() => DeviceArtCard(
        focusable: false,
        art: art,
        main: nameEditor(context),
        // The name field it focuses is itself a Tab stop.
        trailing: ExcludeFocusTraversal(
          child: IconButton(
            icon: Icon(
              Icons.edit_rounded,
              color: cs.onSurfaceVariant,
              size: 20,
            ),
            tooltip: 'Edit device name',
            onPressed: onEditName,
          ),
        ),
        onTap: onEditName,
      ),
      FirmwareUpgradeEligibility_CanUpgrade() => DeviceArtCard(
        focusable: false,
        art: art,
        main: const DevicePlaceholderText('Name it after upgrading'),
        notice: const DeviceNotice(
          icon: Icons.system_update_alt_rounded,
          title: 'Old firmware',
          detail: 'Tap to upgrade',
          color: Colors.orange,
        ),
        onTap: onUpgrade,
      ),
      FirmwareUpgradeEligibility_CannotUpgrade(:final reason) => DeviceArtCard(
        focusable: false,
        art: art,
        main: const DevicePlaceholderText("Can't join this wallet"),
        notice: DeviceNotice(
          icon: Icons.warning_rounded,
          title: 'Incompatible firmware',
          detail: reason,
          color: cs.error,
        ),
      ),
    };
  }
}

/// The name a device will be given in the new wallet. Continue needs every device named, so an
/// empty field is outlined and says so.
class DeviceNameField extends StatelessWidget {
  const DeviceNameField({
    super.key,
    required this.controller,
    required this.focusNode,
    required this.isDuplicate,
    required this.onChanged,
  });

  final TextEditingController controller;
  final FocusNode focusNode;
  final bool isDuplicate;
  final ValueChanged<String> onChanged;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final cs = theme.colorScheme;
    return ListenableBuilder(
      listenable: controller,
      builder: (context, _) {
        final empty = controller.text.trim().isEmpty;
        const radius = BorderRadius.all(Radius.circular(8));
        final nameStyle = DeviceNameText.styleOf(context);
        OutlineInputBorder solid(Color color) => OutlineInputBorder(
          borderRadius: radius,
          borderSide: BorderSide(color: color),
        );

        // Pulls the outline into the gutter so the typed name lines up with read-only names.
        return Transform.translate(
          offset: const Offset(-9, 0),
          child: TextField(
            controller: controller,
            focusNode: focusNode,
            style: nameStyle,
            maxLength: DeviceName.maxLength(),
            inputFormatters: [nameInputFormatter],
            textCapitalization: TextCapitalization.sentences,
            decoration: InputDecoration(
              hintText: 'Enter device name',
              hintStyle: nameStyle?.copyWith(color: cs.onSurfaceVariant),
              isDense: true,
              contentPadding: const EdgeInsets.symmetric(
                horizontal: 8,
                vertical: 6,
              ),
              counterText: '',
              enabledBorder: empty
                  ? _DashedOutlineInputBorder(
                      borderRadius: radius,
                      borderSide: BorderSide(color: cs.outline),
                    )
                  : solid(Colors.transparent),
              focusedBorder: solid(cs.primary.withValues(alpha: 0.6)),
              errorBorder: solid(cs.error),
              focusedErrorBorder: solid(cs.error),
              helperText: empty ? 'Name it to continue' : null,
              helperStyle: theme.textTheme.bodySmall?.copyWith(
                color: cs.onSurfaceVariant,
              ),
              errorText: isDuplicate
                  ? 'Name already used in this wallet'
                  : null,
            ),
            onChanged: onChanged,
          ),
        );
      },
    );
  }
}

class _DashedOutlineInputBorder extends OutlineInputBorder {
  const _DashedOutlineInputBorder({super.borderSide, super.borderRadius});

  @override
  _DashedOutlineInputBorder copyWith({
    BorderSide? borderSide,
    BorderRadius? borderRadius,
    double? gapPadding,
  }) => _DashedOutlineInputBorder(
    borderSide: borderSide ?? this.borderSide,
    borderRadius: borderRadius ?? this.borderRadius,
  );

  @override
  void paint(
    Canvas canvas,
    Rect rect, {
    double? gapStart,
    double gapExtent = 0.0,
    double gapPercentage = 0.0,
    TextDirection? textDirection,
  }) {
    final outline = Path()
      ..addRRect(borderRadius.toRRect(rect).deflate(borderSide.width / 2));
    final paint = borderSide.toPaint();
    for (final metric in outline.computeMetrics()) {
      for (var at = 0.0; at < metric.length; at += 7) {
        canvas.drawPath(metric.extractPath(at, at + 4), paint);
      }
    }
  }
}
