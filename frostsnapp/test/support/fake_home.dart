import 'dart:async';
import 'dart:typed_data';

import 'package:confetti/confetti.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/desktop/wallet_views.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/backup_run.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/firmware.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_list_controller.dart';

import 'fakes.dart';

/// One wallet as the home screen sees it, for pumping the real [WalletHome]
/// without a coordinator. Needs the Rust library for ids and network names.
class FakeHomeWallet {
  final String name;
  final TxState txState;
  final bool backupsUnfinished;
  final int strandedCoins;

  /// Signed but not broadcast, shown above the history.
  final List<Transaction> unbroadcasted;

  late final masterAppkey = MasterAppkey(
    field0: U8Array65(Uint8List(65)..[1] = name.hashCode & 0xff),
  );
  late final KeyId keyId = masterAppkey.keyId();
  late final frostKey = _FakeFrostKey(this);
  late final superWallet = _FakeSuperWallet(this);

  FakeHomeWallet(
    this.name, {
    required this.txState,
    this.backupsUnfinished = false,
    this.strandedCoins = 0,
    this.unbroadcasted = const [],
  });

  BackupRun get backupRun => BackupRun(
    devices: [
      BackupDevice(
        deviceId: DeviceId(field0: U8Array33(Uint8List(33))),
        shareIndex: 1,
        complete: !backupsUnfinished,
      ),
    ],
  );
}

class _FakeFrostKey implements FrostKey {
  final FakeHomeWallet wallet;

  _FakeFrostKey(this.wallet);

  @override
  String keyName() => wallet.name;

  @override
  KeyId keyId() => wallet.keyId;

  @override
  MasterAppkey masterAppkey() => wallet.masterAppkey;

  @override
  BitcoinNetwork? bitcoinNetwork() => BitcoinNetwork.bitcoin;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  final FakeHomeWallet wallet;

  _FakeSuperWallet(this.wallet);

  @override
  BitcoinNetwork get network => BitcoinNetwork.bitcoin;

  @override
  Stream<TxState> subTxState({required MasterAppkey masterAppkey}) =>
      Stream.value(wallet.txState);

  @override
  int height() => 285123;

  @override
  Future<(int, int)> gapStrandedValue({
    required MasterAppkey masterAppkey,
    required double feerate,
  }) async => (wallet.strandedCoins, wallet.strandedCoins * 15000);

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  final List<FakeHomeWallet> wallets;

  _FakeCoordinator(this.wallets);

  FakeHomeWallet? _wallet(KeyId keyId) =>
      wallets.where((w) => w.keyId == keyId).firstOrNull;

  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _wallet(keyId)?.frostKey;

  @override
  Stream<BackupRun> backupStream({required KeyId keyId}) =>
      Stream.value(_wallet(keyId)!.backupRun);

  @override
  BackupRun getBackupRun({required KeyId keyId}) => _wallet(keyId)!.backupRun;

  @override
  Stream<void> subSigningSessionSignals({required KeyId keyId}) =>
      Stream.value(null);

  @override
  List<UnbroadcastedTx> unbroadcastedTxs({
    required SuperWallet sWallet,
    required MasterAppkey masterAppkey,
  }) => [
    for (final tx in wallets.first.unbroadcasted) _FakeUnbroadcastedTx(tx),
  ];

  @override
  DeviceListState deviceListState() =>
      DeviceListState(devices: [plugged], unlisted: const [], stateId: 0);

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => Stream.value(
    DeviceListUpdate(changes: const [], state: deviceListState()),
  );

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// The one device plugged in.
final plugged = ConnectedDevice(
  name: 'Frosty',
  firmware: FirmwareVersion(
    digest: Sha256Digest(field0: U8Array32(Uint8List(32))),
  ),
  id: DeviceId(field0: U8Array33(Uint8List(33)..[0] = 2)),
  recoveryMode: const RecoveryMode.off(),
  genuine: const GenuineStatus.unverified(firmwareSupportsCheck: true),
);

class _FakeUnbroadcastedTx implements UnbroadcastedTx {
  @override
  final Transaction tx;

  _FakeUnbroadcastedTx(this.tx);

  @override
  ActiveSignSession? get activeSession => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakePsbtManager implements PsbtManager {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _HomeSettings extends FakeSettings {
  final List<FakeHomeWallet> wallets;

  _HomeSettings(this.wallets, {super.displaySettings})
    : super(
        chainStatus: (_) => Stream.value(
          const ChainStatus(
            // The longest default server.
            primaryUrl: 'ssl://bitcoin-mainnet.blockstream.info:50002',
            backupUrl: 'ssl://electrum.acinq.co:50002',
            onBackup: false,
            state: ChainStatusState.connected,
          ),
        ),
      );

  @override
  SuperWallet getSuperWallet({required BitcoinNetwork network}) =>
      wallets.first.superWallet;
}

/// The real home screen over [wallets], with the first one selected.
///
/// Installs a fake [coord]; call once per test file, since [GlobalStreams]
/// reads it once.
Widget fakeHome(
  List<FakeHomeWallet> wallets, {
  ThemeData? theme,
  Stream<DisplaySettings>? displaySettings,
}) {
  coord = _FakeCoordinator(wallets);
  final settings = _HomeSettings(wallets, displaySettings: displaySettings);
  final appCtx = AppCtx(settings: settings, psbtManager: _FakePsbtManager());
  final controller = WalletListController(
    keyStream: Stream.value(
      KeyState(keys: [for (final w in wallets) w.frostKey], restoring: []),
    ),
  );
  return FrostsnapContext(
    logStream: const Stream.empty(),
    appCtx: appCtx,
    child: SettingsContext(
      settings: settings,
      child: SuperWalletContext(
        appCtx: appCtx,
        child: MaterialApp(
          theme: theme,
          home: HomeContext(
            scaffoldKey: GlobalKey(),
            walletListController: controller,
            confettiController: ConfettiController(),
            walletViews: WalletViews(),
            child: const WalletHome(),
          ),
        ),
      ),
    ),
  );
}
