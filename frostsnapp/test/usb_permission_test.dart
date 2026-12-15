import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/serialport.dart';
import 'package:frostsnap/src/rust/api/port.dart';

const _mainChannel = MethodChannel('com.frostsnap.cdc_acm_plugin/main');
const _systemEventsChannel = EventChannel(
  'com.frostsnap.cdc_acm_plugin/system_usb_events',
);
const _device = {'id': '/dev/bus/usb/001/002', 'vid': 12346, 'pid': 4097};

/// Stands in for the Rust side, which the handler only hands ports to.
class _FakeSerial implements FfiSerial {
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      invocation.memberName == #subOpenRequests
      ? const Stream<PortOpen>.empty()
      : Future<void>.value();
}

/// Fakes Android's side of the USB channels for one [HostPortHandler].
class _FakeAndroid {
  _FakeAndroid(this.tester) {
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(_mainChannel, (call) async {
      switch (call.method) {
        case 'listDevices':
          return <Object>[];
        case 'hasPermission':
          permissionChecks++;
          return attached ? granted : null;
      }
      return null;
    });
    messenger.setMockStreamHandler(
      _systemEventsChannel,
      MockStreamHandler.inline(
        onListen: (_, sink) {
          _events = sink;
        },
      ),
    );
  }

  final WidgetTester tester;
  MockStreamHandlerEventSink? _events;
  bool attached = false;
  bool granted = false;
  int permissionChecks = 0;

  Future<void> plugIn() async {
    attached = true;
    _events!.success({'event': 'attached', 'device': _device});
    await tester.pump();
  }

  Future<void> unplug() async {
    attached = false;
    _events!.success({'event': 'detached', 'device': _device});
    await tester.pump();
  }

  /// Android's permission dialog opening and being dismissed.
  Future<void> dismissDialog() async {
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await tester.pump();
  }
}

Future<HostPortHandler> _startHandler(WidgetTester tester) async {
  final handler = HostPortHandler(_FakeSerial());
  addTearDown(handler.dispose);
  await tester.pump();
  return handler;
}

void main() {
  testWidgets('Cancel before the attach delay ends shows Retry', (
    tester,
  ) async {
    final android = _FakeAndroid(tester);
    final handler = await _startHandler(tester);

    await android.plugIn();
    await tester.pump(const Duration(milliseconds: 200));
    await android.dismissDialog();
    await tester.pump(const Duration(seconds: 1));
    expect(handler.permissionStatus.value, UsbPermissionStatus.denied);

    // Past the point where the attach check would have run
    await tester.pump(const Duration(seconds: 2));
    expect(handler.permissionStatus.value, UsbPermissionStatus.denied);
    expect(android.permissionChecks, 1);
  });

  testWidgets('unplugging during the attach delay clears the notice', (
    tester,
  ) async {
    final android = _FakeAndroid(tester);
    final handler = await _startHandler(tester);

    await android.plugIn();
    await tester.pump(const Duration(milliseconds: 200));
    await android.unplug();
    await tester.pump(const Duration(seconds: 2));

    expect(handler.permissionStatus.value, UsbPermissionStatus.none);
    expect(android.permissionChecks, 0);
  });

  testWidgets('a device left alone still asks after the delay', (tester) async {
    final android = _FakeAndroid(tester);
    final handler = await _startHandler(tester);

    await android.plugIn();
    await tester.pump(const Duration(milliseconds: 600));

    expect(handler.permissionStatus.value, UsbPermissionStatus.asking);
  });
}
