import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/health_check.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/health_check.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:rxdart/rxdart.dart';

final deviceId = DeviceId(field0: U8Array33(Uint8List(33)));
final testAccessStructureRef = AccessStructureRef(
  keyId: KeyId(field0: U8Array32(Uint8List(32))),
  accessStructureId: AccessStructureId(field0: U8Array32(Uint8List(32))),
);

class FakeAccessStructure implements AccessStructure {
  @override
  List<DeviceId> devices() => [deviceId];
  @override
  AccessStructureRef accessStructureRef() => testAccessStructureRef;
  @override
  int? getDeviceShortShareIndex({required DeviceId deviceId}) => 1;
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class FakeConnectedDevice implements ConnectedDevice {
  final bool supported;
  FakeConnectedDevice({required this.supported});
  @override
  DeviceId get id => deviceId;
  @override
  bool supportsHealthCheck() => supported;
  @override
  bool needsFirmwareUpgrade() => !supported;
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class FakeDeviceListState implements DeviceListState {
  final List<ConnectedDevice> _devices;
  FakeDeviceListState(this._devices);
  @override
  List<ConnectedDevice> get devices => _devices;
  @override
  ConnectedDevice? getDevice({required DeviceId id}) => _devices.firstOrNull;
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class FakeNonceRequest implements NonceRequest {
  @override
  bool someNoncesRequested() => true;
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class FakeBroadcast implements BehaviorBroadcastHealthCheckState {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class FakeStateBcast extends HealthCheckStateBcast {
  FakeStateBcast(this.states) : super(field0: FakeBroadcast());

  final Stream<HealthCheckState> states;

  @override
  Stream<HealthCheckState> watch() => states;
}

/// Hands whoever watches it the latest state first, as the Rust handle does.
class FakeHealthCheckHandle implements HealthCheckHandle {
  FakeHealthCheckHandle({required this.holdCancel});

  final states = BehaviorSubject.seeded(HealthCheckState.waitingForDevice);

  /// A held cancel changes no state until the test adds one, as if the coordinator hadn't
  /// polled yet.
  final bool holdCancel;
  int cancels = 0;
  bool disposed = false;

  @override
  HealthCheckStateBcast subState() => FakeStateBcast(states.stream);

  @override
  void cancel() {
    cancels++;
    if (!holdCancel && states.value == HealthCheckState.waitingForDevice) {
      states.add(HealthCheckState.cancelled);
    }
  }

  @override
  void dispose() => disposed = true;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// The app's global device-list stream is a static, bound for good to the events of the first
/// coordinator it sees. So the events outlive each test's coordinator, which starts by emptying
/// them.
final deviceEvents = BehaviorSubject<DeviceListUpdate>();

class FakeCoordinator implements Coordinator {
  FakeCoordinator() {
    disconnect();
  }

  FakeDeviceListState state = FakeDeviceListState([]);
  StreamController<NonceReplenishState>? nonces;

  /// The handle of the last check that started.
  FakeHealthCheckHandle? check;
  int cancellations = 0;
  int checksStarted = 0;

  /// While set, starting a check waits for it, so a test can act before the start returns.
  Completer<void>? startGate;
  Object? startError;
  bool holdCancel = false;
  int passesRecorded = 0;
  bool failToRecord = false;

  /// While set, recording a pass waits for it, so a test can act mid-save.
  Completer<void>? recordGate;

  void connect(ConnectedDevice device) {
    state = FakeDeviceListState([device]);
    deviceEvents.add(DeviceListUpdate(changes: [], state: state));
  }

  void disconnect() {
    state = FakeDeviceListState([]);
    deviceEvents.add(DeviceListUpdate(changes: [], state: state));
  }

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => deviceEvents;
  @override
  DeviceListState deviceListState() => state;
  @override
  Stream<HealthCheckRecords> healthCheckResultsStream({
    required AccessStructureRef accessStructureRef,
  }) => Stream.value(const HealthCheckRecords(records: []));
  @override
  String? getDeviceName({required DeviceId id}) => 'Office';
  @override
  WalletKeyStatus walletKeyStatus({
    required AccessStructureRef accessStructureRef,
    required SymmetricKey encryptionKey,
  }) => WalletKeyStatus.ok;
  @override
  NonceRequest createNonceRequest({required List<DeviceId> devices}) =>
      FakeNonceRequest();
  @override
  Stream<NonceReplenishState> replenishNonces({
    required NonceRequest nonceRequest,
    required List<DeviceId> devices,
  }) {
    nonces = StreamController<NonceReplenishState>();
    return nonces!.stream;
  }

  @override
  Future<HealthCheckHandle> startHealthCheck({
    required DeviceId deviceId,
    required AccessStructureRef accessStructureRef,
    required SymmetricKey encryptionKey,
  }) async {
    checksStarted++;
    await startGate?.future;
    final error = startError;
    if (error != null) throw error;
    return check = FakeHealthCheckHandle(holdCancel: holdCancel);
  }

  @override
  Future<void> healthCheckDone({
    required DeviceId deviceId,
    required AccessStructureRef accessStructureRef,
  }) async {
    await recordGate?.future;
    if (failToRecord) throw Exception('disk full');
    passesRecorded++;
  }

  @override
  Future<void> cancelProtocol() async => cancellations++;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class PreparedNonces extends NonceReplenishState {
  PreparedNonces()
    : super(
        devices: {deviceId},
        completedStreams: 1,
        totalStreams: 1,
        abort: false,
      );
  @override
  bool isFinished() => true;
}

late FakeCoordinator fake;

// The app's snackbars are drawn on the root navigator's overlay.
Widget page() => MaterialApp(
  navigatorKey: rootNavKey,
  home: Scaffold(body: HealthCheckPage(accessStructure: FakeAccessStructure())),
);

Future<void> settle(WidgetTester tester) async {
  await tester.runAsync(
    () => Future<void>.delayed(const Duration(milliseconds: 20)),
  );
  await tester.pump();
  await tester.pump(const Duration(milliseconds: 500));
}

HealthCheckDeviceRow row(WidgetTester tester) =>
    tester.widget<HealthCheckDeviceRow>(find.byType(HealthCheckDeviceRow));

/// Finishes preparing and waits until the dialog asks for confirmation on the device.
Future<void> startConfirming(
  WidgetTester tester, {
  bool holdCancel = false,
}) async {
  await startPreparing(tester);
  fake.holdCancel = holdCancel;
  fake.nonces!.add(PreparedNonces());
  await settle(tester);
  expect(fake.checksStarted, 1);
  expect(find.text('Hold to confirm on device'), findsOneWidget);
}

/// Taps Check and waits until the device-action dialog is preparing the device's nonces.
Future<void> startPreparing(WidgetTester tester) async {
  fake.connect(FakeConnectedDevice(supported: true));
  await tester.pumpWidget(page());
  await settle(tester);
  await tester.ensureVisible(find.widgetWithText(FilledButton, 'Check'));
  await tester.tap(find.widgetWithText(FilledButton, 'Check'));
  await settle(tester);
  expect(fake.nonces, isNotNull);
  expect(find.text('Preparing your device…'), findsOneWidget);
}

void main() {
  // The app's global device-list stream is a static created on first use. Creating it here, outside
  // any one test's fake-async zone, keeps its events flowing to every test rather than the first.
  setUpAll(() {
    coord = FakeCoordinator();
    GlobalStreams.deviceListSubject;
  });
  setUp(() => coord = fake = FakeCoordinator());

  testWidgets(
    'a connected device without the firmware feature needs an upgrade until it has it',
    (tester) async {
      fake.connect(FakeConnectedDevice(supported: false));
      await tester.pumpWidget(page());
      await settle(tester);
      expect(row(tester).health, isA<NeedsFirmwareUpgrade>());
      expect(
        find.widgetWithText(FilledButton, 'Upgrade firmware'),
        findsOneWidget,
      );

      fake.connect(FakeConnectedDevice(supported: true));
      await settle(tester);
      expect(row(tester).health, isA<NotChecked>());
      expect(find.widgetWithText(FilledButton, 'Check'), findsOneWidget);
    },
  );

  testWidgets('cancelling while the device is being prepared stops the check', (
    tester,
  ) async {
    await startPreparing(tester);

    await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
    await settle(tester);
    await settle(tester);

    expect(fake.cancellations, greaterThan(0));
    expect(fake.checksStarted, 0);
    expect(find.text('Preparing your device…'), findsNothing);
    expect(
      find.widgetWithText(FilledButton, 'Check'),
      findsOneWidget,
      reason: 'a cancelled check does not count as checked',
    );
    fake.nonces!.close().ignore();
  });

  testWidgets('leaving the page while the device is being prepared stops it', (
    tester,
  ) async {
    await startPreparing(tester);

    await tester.pumpWidget(const MaterialApp(home: SizedBox()));
    await settle(tester);

    expect(fake.cancellations, greaterThan(0));
    expect(fake.checksStarted, 0);
    fake.nonces!.close().ignore();
    await settle(tester);
    expect(fake.checksStarted, 0);
  });

  testWidgets(
    'a nonce reply that lands just after Cancel does not start the check',
    (tester) async {
      await startPreparing(tester);

      await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
      fake.nonces!.add(PreparedNonces());
      await settle(tester);
      await settle(tester);

      expect(fake.checksStarted, 0);
      expect(fake.cancellations, greaterThan(0));
      fake.nonces!.close().ignore();
    },
  );

  testWidgets('a pass that lands just after Cancel is not recorded', (
    tester,
  ) async {
    await startConfirming(tester, holdCancel: true);

    await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
    fake.check!.states.add(HealthCheckState.healthy);
    await settle(tester);
    await settle(tester);

    expect(fake.passesRecorded, 0);
    expect(row(tester).health, isA<NotChecked>());
    expect(fake.check!.disposed, isTrue);
    fake.nonces!.close().ignore();
  });

  testWidgets('cancelling a check cancels its handle and lets go of it', (
    tester,
  ) async {
    await startConfirming(tester);

    await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
    await settle(tester);
    await settle(tester);

    expect(fake.check!.cancels, greaterThan(0));
    expect(fake.check!.disposed, isTrue);
    expect(find.text('Hold to confirm on device'), findsNothing);
    expect(row(tester).health, isA<NotChecked>());
    fake.nonces!.close().ignore();
  });

  testWidgets('leaving the page during a check cancels its handle', (
    tester,
  ) async {
    await startConfirming(tester);

    await tester.pumpWidget(const MaterialApp(home: SizedBox()));
    await settle(tester);
    await settle(tester);

    expect(fake.check!.cancels, greaterThan(0));
    expect(fake.check!.disposed, isTrue);
    fake.nonces!.close().ignore();
  });

  testWidgets('unplugging the device during a check cancels its handle', (
    tester,
  ) async {
    await startConfirming(tester);

    fake.disconnect();
    await settle(tester);
    await settle(tester);

    expect(fake.check!.cancels, greaterThan(0));
    expect(fake.check!.disposed, isTrue);
    expect(find.text('Hold to confirm on device'), findsNothing);
    fake.nonces!.close().ignore();
  });

  testWidgets('a check whose start returns after Cancel is still cancelled', (
    tester,
  ) async {
    await startPreparing(tester);
    final gate = Completer<void>();
    fake.startGate = gate;
    fake.nonces!.add(PreparedNonces());
    await settle(tester);
    expect(fake.checksStarted, 1);
    expect(fake.check, isNull);

    await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
    await settle(tester);
    gate.complete();
    await settle(tester);
    await settle(tester);

    expect(fake.check!.cancels, greaterThan(0));
    expect(fake.check!.disposed, isTrue);
    expect(row(tester).health, isA<NotChecked>());
    fake.nonces!.close().ignore();
  });

  testWidgets('no new check is offered until a cancelled one has ended', (
    tester,
  ) async {
    await startConfirming(tester, holdCancel: true);
    FilledButton checkButton() =>
        tester.widget<FilledButton>(find.widgetWithText(FilledButton, 'Check'));

    await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
    await settle(tester);
    await settle(tester);
    expect(fake.check!.cancels, greaterThan(0));
    expect(checkButton().onPressed, isNull);
    expect(fake.check!.disposed, isFalse);

    fake.check!.states.add(HealthCheckState.cancelled);
    await settle(tester);
    await settle(tester);
    expect(checkButton().onPressed, isNotNull);
    expect(fake.check!.disposed, isTrue);
    fake.nonces!.close().ignore();
  });

  testWidgets('a check that fails to start says why', (tester) async {
    await startPreparing(tester);
    fake.startError = Exception('device not connected');
    fake.nonces!.add(PreparedNonces());
    await settle(tester);
    await settle(tester);

    expect(
      find.text(
        "Couldn't start the health check: Exception: device not connected",
      ),
      findsOneWidget,
    );
    expect(find.text('Hold to confirm on device'), findsNothing);
    expect(fake.check, isNull);
    expect(fake.passesRecorded, 0);
    expect(
      tester
          .widget<FilledButton>(find.widgetWithText(FilledButton, 'Check'))
          .onPressed,
      isNotNull,
    );
    fake.nonces!.close().ignore();
    await tester.pump(const Duration(seconds: 5));
    await tester.pump(const Duration(seconds: 1));
  });

  testWidgets('a pass is recorded and shown', (tester) async {
    await startConfirming(tester);

    fake.check!.states.add(HealthCheckState.healthy);
    await settle(tester);
    await settle(tester);

    expect(fake.passesRecorded, 1);
    expect(fake.cancellations, 0);
    expect(fake.check!.cancels, 0);
    expect(fake.check!.disposed, isTrue);
    expect(find.text('Hold to confirm on device'), findsNothing);
    expect(find.text('Check successful'), findsOneWidget);
    expect(find.text('Unplug device'), findsOneWidget);
    expect(find.widgetWithText(FilledButton, 'Check'), findsNothing);
    expect(find.text('Check again'), findsNothing);
    fake.nonces!.close().ignore();
  });

  testWidgets('a failure asks for an unplug instead of another check', (
    tester,
  ) async {
    await startConfirming(tester);

    fake.check!.states.add(HealthCheckState.invalidSignature);
    await settle(tester);
    await settle(tester);

    expect(
      find.descendant(
        of: find.byType(UnplugDeviceStatus),
        matching: find.text("Signature didn't verify"),
      ),
      findsOneWidget,
    );
    expect(find.text('Unplug device'), findsOneWidget);
    expect(find.text(invalidSignatureExplanation), findsWidgets);
    expect(find.widgetWithText(FilledButton, 'Check'), findsNothing);
    expect(find.text('Check again'), findsNothing);
    fake.nonces!.close().ignore();
  });

  testWidgets('reconnecting a checked device offers Check again', (
    tester,
  ) async {
    await startConfirming(tester);
    fake.check!.states.add(HealthCheckState.healthy);
    await settle(tester);
    await settle(tester);
    expect(find.text('Check successful'), findsOneWidget);

    fake.disconnect();
    await settle(tester);
    fake.connect(FakeConnectedDevice(supported: true));
    await settle(tester);

    expect(find.byType(UnplugDeviceStatus), findsNothing);
    expect(find.widgetWithText(FilledButton, 'Check'), findsOneWidget);
    fake.nonces!.close().ignore();
  });

  testWidgets('a pass that fails to save still closes the dialog', (
    tester,
  ) async {
    await startConfirming(tester);
    fake.failToRecord = true;

    fake.check!.states.add(HealthCheckState.healthy);
    await settle(tester);
    await settle(tester);

    expect(find.text('Hold to confirm on device'), findsNothing);
    expect(fake.passesRecorded, 0);
    expect(row(tester).health, isA<NotChecked>());
    fake.nonces!.close().ignore();
  });

  group('after a recovery', () {
    Future<void> offer(WidgetTester tester) async {
      fake.connect(FakeConnectedDevice(supported: true));
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (context) => Scaffold(
              body: TextButton(
                onPressed: () => offerHealthCheckAfterRecovery(
                  context,
                  FakeAccessStructure(),
                ),
                child: const Text('Recovered'),
              ),
            ),
          ),
        ),
      );
      await tester.tap(find.text('Recovered'));
      await settle(tester);
      expect(find.text('Wallet restored'), findsOneWidget);
    }

    testWidgets('a health check is recommended and can be declined', (
      tester,
    ) async {
      await offer(tester);
      await tester.tap(find.text('Not now'));
      await settle(tester);
      expect(find.text('Wallet restored'), findsNothing);
      expect(find.byType(HealthCheckPage), findsNothing);
    });

    testWidgets('accepting opens the health check', (tester) async {
      await offer(tester);
      await tester.tap(find.text('Run health check'));
      await settle(tester);
      expect(find.text('Wallet restored'), findsNothing);
      expect(find.byType(HealthCheckPage), findsOneWidget);
    });
  });

  testWidgets(
    'a check that returns after its device was replugged does not mark the new connection',
    (tester) async {
      await startConfirming(tester);
      final gate = Completer<void>();
      fake.recordGate = gate;
      fake.check!.states.add(HealthCheckState.healthy);
      await settle(tester);

      fake.disconnect();
      await settle(tester);
      fake.connect(FakeConnectedDevice(supported: true));
      await settle(tester);
      gate.complete();
      await settle(tester);
      await settle(tester);

      expect(fake.passesRecorded, 1);
      expect(find.byType(UnplugDeviceStatus), findsNothing);
      expect(find.widgetWithText(FilledButton, 'Check'), findsOneWidget);
      fake.nonces!.close().ignore();
    },
  );
}
