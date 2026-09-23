import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/animated_check.dart';
import 'package:frostsnap/health_check.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/lib.dart';

DeviceId deviceId(int seed) {
  final bytes = Uint8List(33);
  bytes[0] = seed;
  return DeviceId(field0: U8Array33(bytes));
}

final now = DateTime(2026, 9, 23, 12);

HealthCheckDevice device({
  int seed = 1,
  int shareIndex = 2,
  String name = 'Office',
}) => HealthCheckDevice(id: deviceId(seed), shareIndex: shareIndex, name: name);

Future<void> pumpRow(
  WidgetTester tester,
  DeviceHealth health, {
  bool isConnected = false,
  bool disableAnimations = false,
}) => tester.pumpWidget(
  MaterialApp(
    home: MediaQuery(
      data: MediaQueryData(disableAnimations: disableAnimations),
      child: Scaffold(
        body: HealthCheckDeviceRow(
          device: device(),
          health: health,
          isConnected: isConnected,
          now: now,
        ),
      ),
    ),
  ),
);

double statusTextOpacity(WidgetTester tester) =>
    tester.widget<AnimatedOpacity>(find.byType(AnimatedOpacity)).opacity;

void main() {
  group('rows', () {
    testWidgets('show the key and the device name', (tester) async {
      await pumpRow(tester, const NotChecked());
      expect(find.text('Key #2'), findsOneWidget);
      expect(find.text('Office'), findsOneWidget);
    });

    testWidgets('not checked yet', (tester) async {
      await pumpRow(tester, const NotChecked());
      expect(find.text('Not checked yet'), findsOneWidget);
    });

    testWidgets('healthy, with when it last passed', (tester) async {
      await pumpRow(
        tester,
        Healthy(lastPassed: now.subtract(const Duration(days: 2))),
      );
      expect(find.text('Healthy'), findsOneWidget);
      expect(find.text('· 2 days ago'), findsOneWidget);
      expect(find.byIcon(Icons.check), findsOneWidget);
    });

    testWidgets(
      'a pass this visit draws the check, then fades the text in without resizing',
      (tester) async {
        await pumpRow(tester, Healthy(lastPassed: now, justPassed: true));
        final status = find.byType(HealthCheckStatus);
        final sizeWhileDrawing = tester.getSize(status);
        expect(find.byType(AnimatedCheckCircle), findsOneWidget);
        expect(statusTextOpacity(tester), 0);

        await tester.pump(const Duration(milliseconds: 750));
        await tester.pump(const Duration(milliseconds: 100));
        expect(statusTextOpacity(tester), 1);
        final fade = tester.widget<FadeTransition>(
          find.descendant(
            of: find.byType(AnimatedOpacity),
            matching: find.byType(FadeTransition),
          ),
        );
        expect(
          fade.opacity.value,
          allOf(greaterThan(0), lessThan(1)),
          reason: 'the text fades in rather than appearing at once',
        );

        await tester.pump(const Duration(milliseconds: 400));
        expect(find.byType(AnimatedCheckCircle), findsNothing);
        expect(find.text('Healthy'), findsOneWidget);
        expect(find.text('· just now'), findsOneWidget);
        expect(tester.getSize(status), sizeWhileDrawing);
      },
    );

    testWidgets('re-checking a device that already passed draws the new pass', (
      tester,
    ) async {
      await pumpRow(
        tester,
        Healthy(lastPassed: now.subtract(const Duration(days: 1))),
      );
      expect(find.byType(AnimatedCheckCircle), findsNothing);

      await pumpRow(tester, Healthy(lastPassed: now, justPassed: true));
      expect(find.byType(AnimatedCheckCircle), findsOneWidget);
      expect(statusTextOpacity(tester), 0);

      await tester.pump(const Duration(milliseconds: 750));
      await tester.pump(const Duration(milliseconds: 400));
      expect(find.byType(AnimatedCheckCircle), findsNothing);
      expect(statusTextOpacity(tester), 1);
      expect(find.text('· just now'), findsOneWidget);
    });

    testWidgets('a pass with animations disabled shows the final state', (
      tester,
    ) async {
      await pumpRow(
        tester,
        Healthy(lastPassed: now, justPassed: true),
        disableAnimations: true,
      );
      expect(find.byType(AnimatedCheckCircle), findsNothing);
      expect(find.text('Healthy'), findsOneWidget);
      expect(statusTextOpacity(tester), 1);
    });

    testWidgets("couldn't sign", (tester) async {
      await pumpRow(tester, const InvalidSignature());
      expect(find.text("Signature didn't verify"), findsOneWidget);
      expect(find.byIcon(Icons.error_outline), findsOneWidget);
      expect(find.text(invalidSignatureExplanation), findsNothing);
    });

    testWidgets(
      "couldn't sign explains itself while that device is connected",
      (tester) async {
        await pumpRow(tester, const InvalidSignature(), isConnected: true);
        expect(find.text(invalidSignatureExplanation), findsOneWidget);
      },
    );

    testWidgets('needs firmware upgrade', (tester) async {
      await pumpRow(tester, const NeedsFirmwareUpgrade());
      expect(find.text('Needs firmware upgrade'), findsOneWidget);
    });
  });
}
