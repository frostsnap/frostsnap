import 'dart:async';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/src/rust/api/port.dart';

enum UsbPermissionStatus { none, asking, denied }

class HostPortHandler {
  // Let's us call functionality like list ports and open port
  static const MethodChannel _mainChannel = MethodChannel(
    'com.frostsnap.cdc_acm_plugin/main',
  );
  // For attached/detached events. We need to know when things are detached so
  // we can remove them from the list. We don't really care about attached
  // events because they only matter once we get permission for it.
  static const EventChannel _systemUsbEventsChannel = EventChannel(
    'com.frostsnap.cdc_acm_plugin/system_usb_events',
  );
  // Gets the notification for when the user approves our app as the one that
  // should open the device OR when a device that has already been approved is
  // plugged in.
  static const MethodChannel _usbPermissionsChannel = MethodChannel(
    'com.frostsnap/usb_permissions_channel',
  );

  // Frostsnap's USB ids (see device_filter.xml)
  static const _frostsnapVid = 12346;
  static const _frostsnapPid = 4097;

  final FfiSerial ffiserial;
  StreamSubscription<PortOpen>? _rustPortEventsSubscription;
  StreamSubscription<UsbSystemEvent>? _systemUsbEventsSubscription;
  final Map<String, PortDesc> _approvedSystemDevices = {};
  static Stream<UsbSystemEvent>? _systemEventsStream;
  // Plugged in devices the user hasn't allowed us to use
  final Map<String, PortDesc> _unapprovedDevices = {};
  // Just plugged in devices whose permission we haven't checked yet
  final Map<String, ({PortDesc device, Timer timer})> _pendingAttaches = {};
  late final AppLifecycleListener _lifecycleListener;
  final ValueNotifier<UsbPermissionStatus> permissionStatus = ValueNotifier(
    UsbPermissionStatus.none,
  );

  HostPortHandler(this.ffiserial) {
    _lifecycleListener = AppLifecycleListener(onResume: _onResume);
    // Devices plugged in before we started may have been denied already
    listDevices().then((devices) async {
      for (final device in devices.where(_isFrostsnap)) {
        await _checkPermission(device, UsbPermissionStatus.denied);
      }
    });
    _usbPermissionsChannel.setMethodCallHandler(_handleNativeDeviceApproved);
    _systemUsbEventsSubscription = getSystemUsbEventsStream().listen(
      _handleSystemUsbEvent,
    );

    _rustPortEventsSubscription = ffiserial.subOpenRequests().listen((
      request,
    ) async {
      final portIdToOpen = request.id;
      debugPrint("HostPortHandler: rust request we open $portIdToOpen");
      try {
        final fd = await openDeviceAndGetFd(request.id);
        debugPrint(
          "HostPortHandler: Native device opened. FD: $fd for $portIdToOpen",
        );
        request.satisfy(fd: fd);
      } catch (e, s) {
        debugPrint(
          "HostPortHandler: Error opening port for '$portIdToOpen': $e\n$s",
        );
        if (e.toString().contains("DEVICE_NOT_FOUND")) {
          // This means the device is gone but we didn't receive the detached event yet.
          // We will soon though.
          _approvedSystemDevices.remove(request.id);
          _updateFfiAvailablePorts();
        }
        request.satisfy(fd: -1, err: e.toString());
      }
    });

    debugPrint("HostPortHandler: listening for open requests");
  }

  void _handleSystemUsbEvent(UsbSystemEvent systemEvent) {
    final id = systemEvent.device.id;
    debugPrint(
      "HostPortHandler: System USB Event: ${systemEvent.type} for $id",
    );
    if (systemEvent.type == UsbSystemEventType.detached) {
      _pendingAttaches.remove(id)?.timer.cancel();
      _approvedSystemDevices.remove(id);
      _unapprovedDevices.remove(id);
      _updateFfiAvailablePorts();
      _setPermissionStatus(permissionStatus.value);
    } else if (systemEvent.type == UsbSystemEventType.attached &&
        _isFrostsnap(systemEvent.device)) {
      // Android is about to ask the user unless they chose "always open".
      // Give an already approved device a moment to come through first.
      _pendingAttaches.remove(id)?.timer.cancel();
      late final Timer timer;
      timer = Timer(
        const Duration(milliseconds: 500),
        () => _checkAttached(systemEvent.device, timer),
      );
      _pendingAttaches[id] = (device: systemEvent.device, timer: timer);
    }
  }

  Future<void> _checkAttached(PortDesc device, Timer timer) async {
    if (_approvedSystemDevices.containsKey(device.id)) {
      _pendingAttaches.remove(device.id);
      return;
    }
    final granted = await hasPermission(device.id);
    // A resume or detach while we waited has already dealt with it
    if (_pendingAttaches[device.id]?.timer != timer) return;
    _pendingAttaches.remove(device.id);
    _recordPermission(device, granted, UsbPermissionStatus.asking);
  }

  static bool _isFrostsnap(PortDesc device) =>
      device.vid == _frostsnapVid && device.pid == _frostsnapPid;

  Future<void> _checkPermission(
    PortDesc device,
    UsbPermissionStatus ifMissing,
  ) async {
    _recordPermission(device, await hasPermission(device.id), ifMissing);
  }

  void _recordPermission(
    PortDesc device,
    bool? granted,
    UsbPermissionStatus ifMissing,
  ) {
    if (granted == null) return;
    if (granted) {
      _approve(device);
    } else {
      _unapprovedDevices[device.id] = device;
      _setPermissionStatus(ifMissing);
    }
  }

  void _onResume() {
    // The user can dismiss Android's dialog before the attach delay is over
    for (final pending in _pendingAttaches.values) {
      pending.timer.cancel();
      _unapprovedDevices[pending.device.id] = pending.device;
    }
    _pendingAttaches.clear();
    if (_unapprovedDevices.isEmpty) return;
    // Android records the user's answer as its dialog closes, which can be
    // just after we resume.
    Future.delayed(const Duration(seconds: 1), () async {
      for (final device in _unapprovedDevices.values.toList()) {
        final granted = await hasPermission(device.id);
        if (granted == null) {
          _unapprovedDevices.remove(device.id);
        } else if (granted) {
          _approve(device);
        }
      }
      _setPermissionStatus(UsbPermissionStatus.denied);
    });
  }

  /// Ask Android for permission again for devices the user denied
  Future<void> retryPermission() async {
    for (final device in _unapprovedDevices.values.toList()) {
      _setPermissionStatus(UsbPermissionStatus.asking);
      // Let the user read the hint before Android's dialog covers it
      await Future.delayed(const Duration(milliseconds: 1500));
      try {
        final granted = await _mainChannel.invokeMethod<bool>(
          'requestPermission',
          {'id': device.id},
        );
        if (granted == true) _approve(device);
      } on PlatformException catch (e) {
        debugPrint("HostPortHandler.retryPermission Error: $e");
        if (e.code == "DEVICE_NOT_FOUND") _unapprovedDevices.remove(device.id);
      }
    }
    _setPermissionStatus(UsbPermissionStatus.denied);
  }

  void _approve(PortDesc device) {
    _pendingAttaches.remove(device.id)?.timer.cancel();
    _unapprovedDevices.remove(device.id);
    _approvedSystemDevices[device.id] = device;
    _updateFfiAvailablePorts();
    _setPermissionStatus(permissionStatus.value);
  }

  void _setPermissionStatus(UsbPermissionStatus status) {
    permissionStatus.value = _unapprovedDevices.isEmpty
        ? UsbPermissionStatus.none
        : status;
  }

  Future<dynamic> _handleNativeDeviceApproved(MethodCall call) async {
    if (call.method == 'onUsbDeviceAttached') {
      final details = call.arguments as Map<dynamic, dynamic>?;
      if (details != null) {
        final vid = details['vid'] as int;
        final pid = details['pid'] as int;
        final id = details['id'] as String;
        _approve(PortDesc(pid: pid, vid: vid, id: id));
        return "Dart: Processed system-approved device $id";
      }
    }
    throw MissingPluginException();
  }

  void _updateFfiAvailablePorts() {
    ffiserial.setAvailablePorts(ports: _approvedSystemDevices.values.toList());
  }

  void dispose() {
    _rustPortEventsSubscription?.cancel();
    _systemUsbEventsSubscription?.cancel();
    _usbPermissionsChannel.setMethodCallHandler(null);
    _lifecycleListener.dispose();
    for (final pending in _pendingAttaches.values) {
      pending.timer.cancel();
    }
    _pendingAttaches.clear();
    _approvedSystemDevices.clear();
    _unapprovedDevices.clear();
    _updateFfiAvailablePorts();
  }

  static Stream<UsbSystemEvent> getSystemUsbEventsStream() {
    _systemEventsStream ??= _systemUsbEventsChannel
        .receiveBroadcastStream()
        .map(
          (eventMap) =>
              UsbSystemEvent.fromMap(eventMap as Map<dynamic, dynamic>),
        );
    return _systemEventsStream!;
  }

  static Future<List<PortDesc>> listDevices() async {
    try {
      final devices = await _mainChannel.invokeMethod<List<dynamic>>(
        'listDevices',
      );
      return devices
              ?.map(
                (map) => PortDesc(
                  id: map["id"] as String,
                  vid: map["vid"] as int,
                  pid: map["pid"] as int,
                ),
              )
              .toList() ??
          [];
    } catch (e) {
      debugPrint("HostPortHandler.listDevices Error: $e");
      return [];
    }
  }

  /// null if the device is no longer plugged in
  static Future<bool?> hasPermission(String id) async {
    try {
      return await _mainChannel.invokeMethod<bool>('hasPermission', {'id': id});
    } catch (e) {
      debugPrint("HostPortHandler.hasPermission Error: $e");
      return null;
    }
  }

  static Future<int> openDeviceAndGetFd(String id) async {
    final result = await _mainChannel.invokeMethod<Map<dynamic, dynamic>>(
      'openDeviceAndGetFd',
      {'id': id},
    );
    return result!['fd'] as int;
  }

  static Future<void> closeDevice(String portId) async {
    if (portId.isEmpty) {
      debugPrint("HostPortHandler.closeDevice: portId is empty.");
      return;
    }
    try {
      await _mainChannel.invokeMethod('closeDevice', {'portId': portId});
      debugPrint("HostPortHandler.closeDevice called for $portId");
    } catch (e) {
      debugPrint("HostPortHandler.closeDevice Error for $portId: $e");
    }
  }
}

enum UsbSystemEventType { attached, detached }

class UsbSystemEvent {
  final UsbSystemEventType type;
  final PortDesc device;

  UsbSystemEvent({required this.type, required this.device});

  factory UsbSystemEvent.fromMap(Map<dynamic, dynamic> map) {
    return UsbSystemEvent(
      type: (map['event'] as String) == 'attached'
          ? UsbSystemEventType.attached
          : UsbSystemEventType.detached,
      device: PortDesc(
        id: map["device"]["id"] as String,
        vid: map["device"]["vid"] as int,
        pid: map["device"]["pid"] as int,
      ),
    );
  }
}
