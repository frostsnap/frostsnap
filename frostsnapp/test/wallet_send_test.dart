import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_colors.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet_send.dart';
import 'package:rxdart/rxdart.dart';

import 'support/preparing.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

final _device = DeviceId(field0: U8Array33(Uint8List(33)..[0] = 1));

class _FakeApi extends _Stub implements RustLibApi {
  @override
  bool crateApiNonceReplenishNonceReplenishStateIsFinished({
    required NonceReplenishState that,
  }) => !that.abort && that.ready.length == that.devices.length;
}

class _FakeBroadcast extends _Stub implements Broadcast {}

class _FakeUnitBcast extends UnitBcast {
  _FakeUnitBcast() : super(field0: _FakeBroadcast());

  @override
  Stream<void> watch() => const Stream.empty();
}

class _FakeSelection extends _Stub implements SignerSelection {
  @override
  UnitBcast changes() => _FakeUnitBcast();

  @override
  int threshold() => 1;

  @override
  int remaining() => 0;

  @override
  List<SignerRow> rows() => const [];

  @override
  List<DeviceId> selected() => [_device];

  @override
  void requireNonces({required int nonces}) {}

  @override
  int maxSignableInputs() => 30;
}

class _FakeAccessStructure extends _Stub implements AccessStructure {
  @override
  AccessStructureId accessStructureId() =>
      AccessStructureId(field0: U8Array32(Uint8List(32)));
}

class _FakeAddress extends _Stub implements Address {
  @override
  String toString() => 'bc1qrecipient';
}

class _FakePlan extends _Stub implements SendPlan {
  @override
  int inputCount() => 1;

  @override
  int? recipientValue({required int index}) => 1000;

  @override
  int fee() => 100;
}

class _FakeBuildTx extends _Stub implements BuildTxState {
  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  void setAccessId({required AccessStructureId accessId}) {}

  @override
  ConfirmationEstimates? confirmationEstimates() => null;

  @override
  Future<ConfirmationEstimates?> refreshConfirmationEstimates() async => null;

  @override
  UnitBcast changes() => _FakeUnitBcast();

  @override
  double? feerate() => 5;

  @override
  int? confirmationBlocksOfFeerate() => null;

  @override
  void setRecipientWithUri({required int recipient, required String uri}) {}

  @override
  Recipient? recipient({required int recipient}) =>
      Recipient.raw(address: _FakeAddress());

  @override
  bool isSendMax({required int recipient}) => false;

  @override
  int amount({required int recipient, required int maxInputs}) => 1000;

  @override
  int? availableAmount({required int recipient, required int maxInputs}) =>
      5000;

  @override
  int? availableAmountIgnoringNonces({required int recipient}) => 5000;

  @override
  SendPlan tryFinish({required int maxInputs}) => _FakePlan();

  @override
  void clearAmount({required int recipient}) {}

  @override
  void setAmount({required int recipient, required int amount}) {}

  @override
  void dispose() {}
}

/// A wallet whose coins were spent elsewhere, so committing a plan always fails.
class _FakeSuperWallet extends _Stub implements SuperWallet {
  var commits = 0;

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => _FakeBuildTx();

  @override
  String? ownedAddressLabel({
    required MasterAppkey masterAppkey,
    required String addressStr,
  }) => null;

  @override
  UnsignedTx commitSend({required Coordinator coord, required SendPlan plan}) {
    commits++;
    throw StateError('spent');
  }
}

class _FakeSettings extends _Stub implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();
}

class _FakeCoordinator extends _Stub implements Coordinator {
  /// Whether every device has to top up, so signing waits behind "Preparing signature…"
  var topUp = false;
  final preparing = <BehaviorSubject<NonceReplenishState>>[];
  final handles = <FakePreparing>[];

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSelection();

  @override
  Future<Preparing?> prepareDevices({
    required List<DeviceId> devices,
    required int nonces,
  }) async {
    if (!topUp) return null;
    final states = BehaviorSubject.seeded(
      NonceReplenishState(
        devices: devices,
        ready: const [],
        working: devices,
        unplugged: const [],
        short: const [],
        held: const [],
        notResponding: const [],
        unnamed: const [],
        abort: false,
      ),
    );
    preparing.add(states);
    final handle = FakePreparing(states);
    handles.add(handle);
    return handle;
  }

  @override
  String? getDeviceName({required DeviceId id}) => 'Alpha';
}

final _coordinator = _FakeCoordinator();

/// Opens the send page over a home route and goes through to choosing signers.
Future<_FakeSuperWallet> _openAtSigners(WidgetTester tester) async {
  final superWallet = _FakeSuperWallet();
  late BuildContext home;
  await tester.pumpWidget(
    SettingsContext(
      settings: _FakeSettings(),
      child: MaterialApp(
        home: Builder(
          builder: (context) {
            home = context;
            return const Text('home');
          },
        ),
      ),
    ),
  );
  Navigator.of(home).push(
    MaterialPageRoute<void>(
      builder: (_) => Scaffold(
        body: WalletSendPage(
          superWallet: superWallet,
          masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
        ),
      ),
    ),
  );
  await tester.pumpAndSettle();
  // The recipient, then the amount.
  for (var step = 0; step < 2; step++) {
    await tester.tap(find.byIcon(Icons.done));
    await tester.pumpAndSettle();
  }
  expect(find.text('Sign transaction'), findsOneWidget);
  return superWallet;
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _coordinator;
    caseAccentSource = (devices: const Stream.empty(), recorded: (_) => null);
  });
  tearDown(() async {
    for (final states in _coordinator.preparing) {
      await states.close();
    }
    _coordinator.preparing.clear();
    _coordinator.handles.clear();
    _coordinator.topUp = false;
  });

  testWidgets(
    'a tap on the amount in the same batch of pointer events as Sign signs nothing',
    (tester) async {
      final superWallet = await _openAtSigners(tester);

      final sign = tester.getCenter(find.text('Sign transaction'));
      final amount = tester.getCenter(find.text('Amount'));
      for (final (pointer, at) in [(1, sign), (2, amount)]) {
        tester.binding.handlePointerEvent(
          PointerDownEvent(pointer: pointer, position: at),
        );
        tester.binding.handlePointerEvent(
          PointerUpEvent(pointer: pointer, position: at),
        );
      }
      await tester.pumpAndSettle();

      expect(superWallet.commits, 0);
      expect(
        find.text('Sign transaction'),
        findsNothing,
        reason: 'back on amount',
      );
    },
  );

  testWidgets(
    'Sign in the same batch of pointer events as an earlier tap on the amount signs nothing',
    (tester) async {
      final superWallet = await _openAtSigners(tester);

      final sign = tester.getCenter(find.text('Sign transaction'));
      final amount = tester.getCenter(find.text('Amount'));
      for (final (pointer, at) in [(1, amount), (2, sign)]) {
        tester.binding.handlePointerEvent(
          PointerDownEvent(pointer: pointer, position: at),
        );
        tester.binding.handlePointerEvent(
          PointerUpEvent(pointer: pointer, position: at),
        );
      }
      await tester.pumpAndSettle();

      expect(superWallet.commits, 0);
      expect(find.text('Sign transaction'), findsNothing, reason: 'on amount');
    },
  );

  testWidgets('Back while preparing closes only "Preparing signature…"', (
    tester,
  ) async {
    final superWallet = await _openAtSigners(tester);
    _coordinator.topUp = true;
    await tester.tap(find.text('Sign transaction'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Preparing signature…'), findsOneWidget);

    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();

    expect(find.text('Preparing signature…'), findsNothing);
    expect(_coordinator.handles.single.stopped, isTrue);
    expect(find.text('Sign transaction'), findsOneWidget, reason: 'same step');
    expect(superWallet.commits, 0);
  });
}
