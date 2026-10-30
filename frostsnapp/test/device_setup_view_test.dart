import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_setup_step.dart';
import 'package:frostsnap/genuine_badge.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:google_fonts/google_fonts.dart';

import 'device_setup_controller_test.dart' show FakeProtocol, device, deviceId;
import 'support/rust_lib.dart';

class Session {
  Session(List<ConnectedDevice> devices) {
    protocol.deviceList.add(
      DeviceListUpdate(
        changes: [
          for (final (i, dev) in devices.indexed)
            DeviceListChange(
              kind: DeviceListChangeKind.added,
              index: i,
              device: dev,
            ),
        ],
        state: DeviceListState(
          devices: devices,
          unlisted: const [],
          busyPorts: const [],
          stateId: 0,
        ),
      ),
    );
    controller = DeviceSetupController(protocol: protocol);
  }

  final protocol = FakeProtocol();
  late final DeviceSetupController controller;
}

Widget _app(DeviceSetupController controller) => MaterialApp(
  home: Scaffold(
    body: CustomScrollView(slivers: [DeviceSetupView(controller: controller)]),
  ),
);

Future<void> _settle(WidgetTester tester) async {
  for (var i = 0; i < 5; i++) {
    await tester.pump(const Duration(milliseconds: 200));
  }
}

void main() {
  setUpAll(() async {
    GoogleFonts.config.allowRuntimeFetching = false;
    genuineCheckEnabled = true;
    await initRustLibForTests();
  });

  testWidgets('a new controller shows and edits only its own session', (
    tester,
  ) async {
    late Session a;
    late Session b;
    await tester.runAsync(() async {
      a = Session([device(1), device(2)]);
      b = Session([device(1), device(3)]);
      await pumpEventQueue();
      await a.controller.setDeviceName(deviceId(1), 'Alice');
      await a.controller.setDeviceName(deviceId(2), 'Bob');
      await b.controller.setDeviceName(deviceId(1), 'Zed');
      await b.controller.setDeviceName(deviceId(3), 'Carol');
    });

    await tester.pumpWidget(_app(a.controller));
    await _settle(tester);
    expect(find.text('Alice'), findsOneWidget);
    expect(find.text('Bob'), findsOneWidget);

    await tester.pumpWidget(_app(b.controller));
    await _settle(tester);
    expect(find.text('Zed'), findsOneWidget);
    expect(find.text('Carol'), findsOneWidget);
    expect(find.text('Alice'), findsNothing);
    expect(find.text('Bob'), findsNothing);

    a.protocol.sent.clear();
    b.protocol.sent.clear();
    await tester.enterText(find.widgetWithText(TextField, 'Zed'), 'Yan');
    await tester.runAsync(pumpEventQueue);
    expect(b.protocol.sent, ['preview 1 Yan']);
    expect(a.protocol.sent, isEmpty);

    await tester.pumpWidget(const SizedBox());
    a.controller.dispose();
    b.controller.dispose();
  });
}
