import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/lib.dart';

final _device = DeviceId(field0: U8Array33(Uint8List(33)..fillRange(0, 33, 2)));

// The dialog's device art animates forever, so pumpAndSettle never returns.
Future<void> _settle(WidgetTester tester) async {
  for (var i = 0; i < 10; i++) {
    await tester.pump(const Duration(milliseconds: 100));
  }
}

void main() {
  testWidgets('clearing a covered dialog closes it, not the route above', (
    tester,
  ) async {
    late BuildContext home;
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (context) {
            home = context;
            return const SizedBox();
          },
        ),
      ),
    );
    final connected = StreamController<Set<DeviceId>>();
    final controller = FullscreenActionDialogController<void>(
      context: home,
      devices: [_device],
      title: 'sign',
      connectedDevices: connected.stream,
    );
    connected.add({_device});
    await _settle(tester);
    expect(find.text('sign'), findsOneWidget);
    Navigator.of(
      home,
      rootNavigator: true,
    ).push(MaterialPageRoute<void>(builder: (_) => const Text('above')));
    await _settle(tester);

    var dismissed = false;
    controller.clearAllActionsNeeded().then((_) => dismissed = true);
    await _settle(tester);

    expect(dismissed, isTrue);
    expect(find.text('above'), findsOneWidget);
    expect(find.text('sign', skipOffstage: false), findsNothing);

    controller.dispose();
    connected.close();
  });
}
