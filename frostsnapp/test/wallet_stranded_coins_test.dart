import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/device_colors.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/send.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_stranded_coins.dart';
import 'package:rxdart/rxdart.dart';

import 'support/preparing.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));
final _device = DeviceId(field0: U8Array33(Uint8List(33)..[0] = 1));

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  bool crateApiNonceReplenishNonceReplenishStateIsFinished({
    required NonceReplenishState that,
  }) => !that.abort && that.ready.length == that.devices.length;
}

class _FakeUnitBcast extends UnitBcast {
  _FakeUnitBcast() : super(field0: _FakeBroadcast());

  @override
  Stream<void> watch() => const Stream.empty();
}

class _FakeBroadcast extends _Stub implements Broadcast {}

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

  @override
  AccessStructureRef accessStructureRef() =>
      AccessStructureRef(keyId: _keyId, accessStructureId: accessStructureId());
}

class _FakeFrostKey extends _Stub implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];
}

class _FakeTxid extends _Stub implements Txid {}

class _FakeTx extends _Stub implements Transaction {
  @override
  int get confirmations => 0;

  @override
  String get txid => 'ab' * 32;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  int? timestamp() => null;

  @override
  int? balanceDelta() => -100;

  @override
  int? fee() => 100;

  @override
  double? get feerate => null;

  @override
  List<TxOutInfo> recipients() => const [];
}

class _FakeUnsignedTx extends _Stub implements UnsignedTx {
  @override
  Transaction details() => _FakeTx();

  @override
  bool canBroadcast() => true;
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
  ConfirmationTarget confirmationTarget() => const ConfirmationTarget.medium();

  @override
  bool isRefreshingConfirmationEstimates() => false;

  @override
  void dispose() {}
}

class _FakePlan extends _Stub implements SendPlan {
  @override
  int inputCount() => 1;

  @override
  int inputTotal() => 1000;

  @override
  int fee() => 100;

  @override
  int changeValue() => 900;
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  var commits = 0;

  /// Whether the plan's coins were spent elsewhere, so committing it fails
  var spent = true;

  @override
  BuildTxState? buildTx({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) => _FakeBuildTx();

  @override
  UnsignedTx commitSend({required Coordinator coord, required SendPlan plan}) {
    commits++;
    if (spent) throw StateError('spent');
    return _FakeUnsignedTx();
  }
}

class _FakePsbtManager extends _Stub implements PsbtManager {
  @override
  Psbt? withTxid({required Txid txid}) => null;
}

const _noDevices = DeviceListState(devices: [], unlisted: [], stateId: 0);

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
  var topUp = true;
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

  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  AccessStructure? getAccessStructure({required AccessStructureRef asRef}) =>
      null;

  @override
  DeviceListState deviceListState() => _noDevices;

  @override
  Stream<DeviceListUpdate> subDeviceEvents() =>
      Stream.value(const DeviceListUpdate(changes: [], state: _noDevices));

  // The signing sheet only has to open.
  @override
  Future<SigningSessionHandle> startSigningTx({
    required AccessStructureRef accessStructureRef,
    required UnsignedTx unsignedTx,
    required List<DeviceId> devices,
  }) => Completer<SigningSessionHandle>().future;
}

NonceReplenishState _ready() => NonceReplenishState(
  devices: [_device],
  ready: [_device],
  working: const [],
  unplugged: const [],
  short: const [],
  held: const [],
  notResponding: const [],
  unnamed: const [],
  abort: false,
);

final _coordinator = _FakeCoordinator();

/// Opens the consolidate page over a home route, with its plan built.
Future<_FakeSuperWallet> _open(WidgetTester tester) async {
  final superWallet = _FakeSuperWallet();
  final wallet = Wallet(
    superWallet: superWallet,
    masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
  );
  late BuildContext home;
  await tester.pumpWidget(
    FrostsnapContext(
      logStream: const Stream.empty(),
      appCtx: AppCtx(
        settings: _FakeSettings(),
        psbtManager: _FakePsbtManager(),
      ),
      child: SettingsContext(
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
    ),
  );
  Navigator.of(home).push(
    MaterialPageRoute<void>(
      builder: (_) => WalletContext(
        wallet: wallet,
        txStream: const Stream.empty(),
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: Scaffold(body: ConsolidatePage(planner: (_, _) => _FakePlan())),
      ),
    ),
  );
  await tester.pumpAndSettle();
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
    _coordinator.topUp = true;
  });

  testWidgets('two presses in one batch of pointer events commit once', (
    tester,
  ) async {
    final superWallet = await _open(tester);
    _coordinator.topUp = false;

    // Both run before the frame that would disable the button, and before anything they await.
    final button = tester.getCenter(find.text('Sign transaction'));
    for (final pointer in [1, 2]) {
      tester.binding.handlePointerEvent(
        PointerDownEvent(pointer: pointer, position: button),
      );
      tester.binding.handlePointerEvent(
        PointerUpEvent(pointer: pointer, position: button),
      );
    }
    await tester.pump();

    expect(superWallet.commits, 1);
  });

  testWidgets('Cancel stops that preparation, and Sign prepares again', (
    tester,
  ) async {
    await _open(tester);
    await tester.tap(find.text('Sign transaction'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    await tester.tap(find.text('Cancel'));
    await tester.pump();
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('Preparing signature…'), findsNothing);
    expect(_coordinator.handles.single.stopped, isTrue);

    await tester.tap(find.text('Sign transaction'));
    await tester.pump();
    expect(_coordinator.handles, hasLength(2));
    expect(_coordinator.handles.last.stopped, isFalse);
  });

  testWidgets(
    'Back in the same batch of pointer events as Sign commits nothing',
    (tester) async {
      final superWallet = await _open(tester);
      _coordinator.topUp = false;

      final button = tester.getCenter(find.text('Sign transaction'));
      tester.binding.handlePointerEvent(PointerDownEvent(position: button));
      tester.binding.handlePointerEvent(PointerUpEvent(position: button));
      // Back lands before the press gets past what it awaits, even with nothing to prepare.
      tester.state<NavigatorState>(find.byType(Navigator)).pop();
      await tester.pumpAndSettle();

      expect(superWallet.commits, 0);
      expect(find.text('home'), findsOneWidget);
    },
  );

  testWidgets(
    'a feerate tap in the same batch of pointer events as Sign signs nothing',
    (tester) async {
      final superWallet = await _open(tester);
      _coordinator.topUp = false;

      final sign = tester.getCenter(find.text('Sign transaction'));
      final feerate = tester.getCenter(find.byIcon(Icons.speed_rounded));
      for (final (pointer, at) in [(1, sign), (2, feerate)]) {
        tester.binding.handlePointerEvent(
          PointerDownEvent(pointer: pointer, position: at),
        );
        tester.binding.handlePointerEvent(
          PointerUpEvent(pointer: pointer, position: at),
        );
      }
      await tester.pump();
      await tester.pump(const Duration(seconds: 1));

      expect(superWallet.commits, 0);
      expect(find.byType(ConsolidatePage, skipOffstage: false), findsOneWidget);
    },
  );

  testWidgets(
    'preparing that ends under another screen signs once the page is back on top',
    (tester) async {
      final superWallet = await _open(tester);
      superWallet.spent = false;
      await tester.tap(find.text('Sign transaction'));
      await tester.pump();
      await tester.pump(const Duration(seconds: 1));
      final navigator = tester.state<NavigatorState>(find.byType(Navigator));
      navigator.push(
        MaterialPageRoute<void>(
          builder: (_) => const Scaffold(body: Text('on top')),
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(seconds: 1));

      _coordinator.preparing.single.add(_ready());
      await tester.pump();
      await tester.pump();
      await tester.pump(const Duration(seconds: 1));
      await tester.pump();
      expect(superWallet.commits, 0, reason: 'the page is covered');
      expect(find.text('on top'), findsOneWidget);

      navigator.pop();
      await tester.pumpAndSettle();
      _coordinator.topUp = false;
      await tester.tap(find.text('Sign transaction'));
      await tester.pump();
      await tester.pump();
      await tester.pump(const Duration(seconds: 1));

      expect(superWallet.commits, 1);
      expect(find.text('Transaction Details'), findsOneWidget);
      expect(find.byType(ConsolidatePage, skipOffstage: false), findsNothing);
    },
  );

  testWidgets('Back as preparing ends commits nothing and closes nothing else', (
    tester,
  ) async {
    final superWallet = await _open(tester);
    await tester.tap(find.text('Sign transaction'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Preparing signature…'), findsOneWidget);

    // Preparing closes with the devices ready, and Back lands on the page before signing goes
    // on. The page stays mounted while it animates out.
    final navigator = tester.state<NavigatorState>(find.byType(Navigator));
    navigator.pop(true);
    navigator.pop();
    await tester.pump();
    expect(find.byType(ConsolidatePage), findsOneWidget);
    await tester.pumpAndSettle();

    expect(superWallet.commits, 0);
    expect(find.text('home'), findsOneWidget);
  });
}
