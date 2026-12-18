import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/firmware.dart';
import 'package:frostsnap/src/rust/api/keygen.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet_create.dart';

// A device drops the name preview it holds whenever it gets a `Cancel` or
// reconnects, and the firmware panics if keygen finalizes while it holds no
// name. The device setup keeps the names, so starting keygen must hand every
// participant's name to keygen, which sends it right before the request to
// start, whatever was cancelled on the way there.

ConnectedDevice connectedDevice(int seed) => ConnectedDevice(
  firmware: FirmwareVersion(
    digest: Sha256Digest(field0: U8Array32(Uint8List(32))),
  ),
  id: DeviceId(field0: U8Array33(Uint8List(33)..[0] = seed)),
  recoveryMode: const RecoveryMode.off(),
  genuine: const GenuineStatus.unverified(firmwareSupportsCheck: false),
);

final alpha = connectedDevice(1);
final bravo = connectedDevice(2);

String label(DeviceId id) => id == alpha.id ? 'alpha' : 'bravo';

class _FakeApi implements RustLibApi {
  @override
  int crateApiNameKeyNameMaxLength() => 20;

  @override
  bool crateApiBitcoinBitcoinNetworkIsMainnet({required BitcoinNetwork that}) =>
      that == BitcoinNetwork.bitcoin;

  @override
  bool crateApiDeviceListConnectedDeviceNeedsFirmwareUpgrade({
    required ConnectedDevice that,
  }) => false;

  @override
  FirmwareUpgradeEligibility
  crateApiDeviceListConnectedDeviceFirmwareUpgradeEligibility({
    required ConnectedDevice that,
  }) => const FirmwareUpgradeEligibility.upToDate();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeNonceRequest implements NonceRequest {
  _FakeNonceRequest(this.noncesNeeded);

  final bool noncesNeeded;

  @override
  bool someNoncesRequested() => noncesNeeded;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Records, in order, what the wallet-create flow sends towards the devices.
class _FakeCoordinator implements Coordinator {
  final sent = <String>[];
  bool noncesNeeded = true;

  // Never closed, so the device list stays live for the whole test.
  final _deviceEvents = StreamController<DeviceListUpdate>()
    ..add(
      DeviceListUpdate(
        changes: [
          DeviceListChange(
            kind: DeviceListChangeKind.added,
            index: 0,
            device: alpha,
          ),
          DeviceListChange(
            kind: DeviceListChangeKind.added,
            index: 1,
            device: bravo,
          ),
        ],
        state: DeviceListState(
          devices: [alpha, bravo],
          unlisted: [],
          stateId: 1,
        ),
      ),
    );

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => _deviceEvents.stream;

  @override
  void updateNamePreview({required DeviceId id, required String name}) =>
      sent.add('preview ${label(id)} $name');

  /// Holds `cancelProtocol` until released, like a cancel still on its way.
  Completer<void>? cancelGate;

  @override
  void sendCancel({required DeviceId id}) => sent.add('cancel ${label(id)}');

  @override
  Future<void> cancelProtocol() async {
    await (cancelGate?.future ?? Future<void>.value());
    sent.add('cancel all');
  }

  @override
  NonceRequest createNonceRequest({required List<DeviceId> devices}) =>
      _FakeNonceRequest(noncesNeeded);

  @override
  Stream<NonceReplenishState> replenishNonces({
    required NonceRequest nonceRequest,
    required List<DeviceId> devices,
  }) => const Stream.empty();

  /// The devices, with their names, the last keygen started on.
  List<DeviceNameCommit>? keygenDevices;

  @override
  Stream<KeyGenState> generateNewKey({
    required int threshold,
    required List<DeviceNameCommit> devices,
    required String keyName,
    required BitcoinNetwork network,
  }) {
    keygenDevices = devices;
    final named = devices.map((d) => '${label(d.id)} ${d.name}').join(', ');
    sent.add('keygen $threshold of $named');
    return const Stream.empty();
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Opens wallet create on Add devices with both devices connected and named.
Future<(WalletCreateController, BuildContext)> openWithNamedDevices(
  WidgetTester tester,
) async {
  late BuildContext context;
  await tester.pumpWidget(
    Builder(
      builder: (c) {
        context = c;
        return const SizedBox();
      },
    ),
  );
  final controller = WalletCreateController();
  await tester.pump();

  controller.nameController.text = 'Savings';
  controller.next(context);
  await tester.pump();
  controller.deviceSetup.setDeviceName(alpha.id, 'Alpha');
  controller.deviceSetup.setDeviceName(bravo.id, 'Bravo');
  await tester.pump();
  return (controller, context);
}

void main() {
  late _FakeCoordinator fake;

  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = fake = _FakeCoordinator();
  });

  setUp(() {
    fake.sent.clear();
    fake.noncesNeeded = true;
    fake.cancelGate = null;
    fake.keygenDevices = null;
  });

  testWidgets(
    'going back from Preparing devices, keygen gets every name again',
    (tester) async {
      final (controller, context) = await openWithNamedDevices(tester);
      addTearDown(controller.dispose);
      controller.next(context);
      await tester.pump();
      expect(controller.step, WalletCreateStep.nonceReplenish);

      // Cancels the nonce protocol, which sends every device a `Cancel`.
      controller.back(context);
      fake.noncesNeeded = false;
      controller.next(context);
      await tester.pump();
      expect(controller.step, WalletCreateStep.threshold);

      await controller.startKeygen();

      final cancel = fake.sent.lastIndexOf('cancel all');
      expect(cancel, isNot(-1));
      expect(fake.sent.last, 'keygen 2 of alpha Alpha, bravo Bravo');
      expect(cancel, lessThan(fake.sent.length - 1));
    },
  );

  testWidgets('keygen does not start while a device has no name', (
    tester,
  ) async {
    final (controller, context) = await openWithNamedDevices(tester);
    addTearDown(controller.dispose);
    fake.noncesNeeded = false;
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.threshold);
    expect(controller.canGoNext, isTrue);

    // Names can't change off Add devices. Should one go missing all the same,
    // keygen still refuses to start.
    controller.deviceSetup.editing = true;
    controller.deviceSetup.setDeviceName(bravo.id, '');
    expect(controller.canGoNext, isFalse);
    fake.sent.clear();
    await expectLater(
      controller.startKeygen(),
      throwsA(isA<WalletCreateException>()),
    );
    expect(fake.sent, isEmpty);
  });

  /// Opens on the threshold step, by way of "Preparing devices", with the
  /// cancel that going back from there started still on its way. Keygen waits
  /// for it before it starts.
  Future<(WalletCreateController, BuildContext, Completer<void>)> holdCancel(
    WidgetTester tester,
  ) async {
    final (controller, context) = await openWithNamedDevices(tester);
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.nonceReplenish);

    final cancel = fake.cancelGate = Completer();
    controller.back(context);
    fake.noncesNeeded = false;
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.threshold);
    expect(controller.form.threshold, 2);
    fake.sent.clear();
    return (controller, context, cancel);
  }

  testWidgets('keygen waits for a cancel still on its way', (tester) async {
    final (controller, _, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    final keygen = controller.startKeygen();
    await tester.pump();
    expect(fake.sent, isEmpty);
    cancel.complete();
    await keygen;
    expect(fake.sent, ['cancel all', 'keygen 2 of alpha Alpha, bravo Bravo']);
  });

  testWidgets('keygen does not start if a name is cleared while it waits', (
    tester,
  ) async {
    final (controller, _, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    final keygen = controller.startKeygen();
    // As above, names can't change off Add devices in the app.
    controller.deviceSetup.editing = true;
    controller.deviceSetup.setDeviceName(bravo.id, '');
    cancel.complete();
    await expectLater(keygen, throwsA(isA<WalletCreateException>()));
    expect(fake.sent.where((s) => s.startsWith('keygen')), isEmpty);
  });

  // The names are read once nothing more is awaited, so keygen gets each
  // device's name as it is when keygen starts, not as it was when Generate
  // keys was tapped.
  testWidgets('keygen gets a name given while it waits', (tester) async {
    final (controller, _, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    // Names can't change off Add devices in the app. Letting them change here
    // shows keygen reads them once its wait is over.
    controller.deviceSetup.editing = true;
    controller.deviceSetup.setDeviceName(bravo.id, '');
    final keygen = controller.startKeygen();
    controller.deviceSetup.setDeviceName(bravo.id, 'Bert');
    cancel.complete();
    await keygen;
    expect(fake.sent.where((s) => s.startsWith('keygen')), [
      'keygen 2 of alpha Alpha, bravo Bert',
    ]);
  });

  // Finalizing commits the names keygen hands back, so the app saves the same
  // name each device was sent.
  testWidgets('keygen hands back the names it was given', (tester) async {
    final (controller, context) = await openWithNamedDevices(tester);
    addTearDown(controller.dispose);
    fake.noncesNeeded = false;
    controller.next(context);
    await tester.pump();

    final keygen = (await controller.startKeygen())!;
    expect(keygen.devices, same(fake.keygenDevices));
    expect(keygen.devices.map((d) => d.name), ['Alpha', 'Bravo']);
  });

  // Add devices stays on screen while the next step slides in, and a late edit
  // from its name field would land after keygen's own preview, replacing the
  // device's keygen screen and the name it saves.
  testWidgets('a name edited after Add devices was left changes nothing', (
    tester,
  ) async {
    final (controller, context) = await openWithNamedDevices(tester);
    addTearDown(controller.dispose);
    fake.noncesNeeded = false;
    controller.next(context);
    await tester.pump();
    await controller.startKeygen();

    fake.sent.clear();
    controller.deviceSetup.setDeviceName(bravo.id, 'Bert');
    controller.deviceSetup.setDeviceName(alpha.id, '');
    expect(fake.sent, isEmpty);
    expect(controller.deviceSetup.names.values, ['Alpha', 'Bravo']);
  });

  testWidgets('keygen does not start once the page has closed', (tester) async {
    final (controller, _, cancel) = await holdCancel(tester);

    final keygen = controller.startKeygen();
    controller.dispose();
    cancel.complete();
    expect(await keygen, isNull);
    expect(fake.sent.where((s) => s.startsWith('keygen')), isEmpty);
  });

  // The page is disposed only once its exit animation ends.
  testWidgets('keygen does not start once the page starts closing', (
    tester,
  ) async {
    final (controller, _, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    final keygen = controller.startKeygen();
    controller.close();
    cancel.complete();
    expect(await keygen, isNull);
    expect(fake.sent.where((s) => s.startsWith('keygen')), isEmpty);
  });

  testWidgets('keygen does not start after going back while it waits', (
    tester,
  ) async {
    final (controller, context, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    final keygen = controller.startKeygen();
    controller.back(context);
    expect(controller.step, WalletCreateStep.devices);
    cancel.complete();
    expect(await keygen, isNull);
    expect(fake.sent.where((s) => s.startsWith('keygen')), isEmpty);
  });

  testWidgets('keygen uses the threshold from when Generate keys was tapped', (
    tester,
  ) async {
    final (controller, _, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    final keygen = controller.startKeygen();
    controller.form.threshold = 1;
    cancel.complete();
    await keygen;
    expect(fake.sent.where((s) => s.startsWith('keygen')), [
      'keygen 2 of alpha Alpha, bravo Bravo',
    ]);
  });

  // Past Add devices keygen sends the names, and a preview that reached a
  // device after keygen started would replace its keygen screen.
  testWidgets('only Add devices sends a returning device its name', (
    tester,
  ) async {
    final (controller, context) = await openWithNamedDevices(tester);
    addTearDown(controller.dispose);
    final setup = controller.deviceSetup;
    expect(controller.step, WalletCreateStep.devices);
    expect(setup.editing, isTrue);

    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.nonceReplenish);
    expect(setup.editing, isFalse);

    controller.back(context);
    expect(controller.step, WalletCreateStep.devices);
    expect(setup.editing, isTrue);

    fake.noncesNeeded = false;
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.threshold);
    expect(setup.editing, isFalse);
  });

  testWidgets('keygen waits for every cancel still on its way', (tester) async {
    final (controller, context, first) = await holdCancel(tester);
    addTearDown(controller.dispose);

    // Back to Add devices, then through Preparing devices and back again,
    // which starts a second cancel.
    controller.back(context);
    fake.noncesNeeded = true;
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.nonceReplenish);
    final second = fake.cancelGate = Completer();
    controller.back(context);
    fake.noncesNeeded = false;
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.threshold);

    fake.sent.clear();
    final keygen = controller.startKeygen();
    second.complete();
    await tester.pump();
    expect(fake.sent, ['cancel all']);
    first.complete();
    await keygen;
    expect(fake.sent, [
      'cancel all',
      'cancel all',
      'keygen 2 of alpha Alpha, bravo Bravo',
    ]);
  });

  // On the way back to Add devices a device can lose its name, to a cancel or
  // to a reconnect while previews were off. Once the page's cancels have
  // landed, every connected device is shown its name again.
  testWidgets('back on Add devices every device is shown its name again', (
    tester,
  ) async {
    final (controller, context, cancel) = await holdCancel(tester);
    addTearDown(controller.dispose);

    controller.back(context);
    expect(controller.step, WalletCreateStep.devices);
    await tester.pump();
    expect(fake.sent, isEmpty);
    cancel.complete();
    await tester.pump();
    expect(fake.sent, [
      'cancel all',
      'preview alpha Alpha',
      'preview bravo Bravo',
    ]);
  });

  // The close button pops the page, which is disposed only once its exit
  // animation ends. A keygen start still waiting on a cancel stops anyway.
  testWidgets('closing the page stops a keygen start still waiting', (
    tester,
  ) async {
    final controller = WalletCreateController();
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
    Navigator.of(home).push(
      MaterialPageRoute<void>(
        builder: (_) =>
            Material(child: WalletCreatePage(controller: controller)),
      ),
    );
    await tester.pumpAndSettle();
    final page = tester.element(find.byType(WalletCreatePage));

    // Through "Preparing devices" and back, leaving its cancel on its way.
    // Only microtasks run until the threshold step, so the steps between are
    // never built.
    controller.nameController.text = 'Savings';
    controller.next(page);
    await tester.idle();
    controller.deviceSetup.setDeviceName(alpha.id, 'Alpha');
    controller.deviceSetup.setDeviceName(bravo.id, 'Bravo');
    controller.next(page);
    await tester.idle();
    expect(controller.step, WalletCreateStep.nonceReplenish);
    final cancel = fake.cancelGate = Completer();
    controller.back(page);
    fake.noncesNeeded = false;
    controller.next(page);
    await tester.idle();
    expect(controller.step, WalletCreateStep.threshold);
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));

    fake.sent.clear();
    await tester.tap(find.text('Generate keys'));
    await tester.pump();
    await tester.tap(find.byIcon(Icons.close));
    await tester.pump(const Duration(milliseconds: 50));
    expect(find.byType(WalletCreatePage), findsOneWidget);
    cancel.complete();
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));

    expect(find.byType(WalletCreatePage), findsNothing);
    expect(fake.sent.where((s) => s.startsWith('keygen')), isEmpty);
    expect(find.textContaining('Failed to start keygen'), findsNothing);
  });
}
