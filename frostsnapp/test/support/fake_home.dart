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
import 'package:frostsnap/src/rust/api/coins.dart';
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

  final List<Coin> coins;

  /// Coins whose freeze the wallet refuses, by `txid:vout`.
  final Set<String> refuseFreezing;

  /// Every freeze the app asked for, as `txid:vout frozen: bool`.
  final frozenCalls = <String>[];

  /// Receive indices the app marked as handed out.
  final shared = <int>[];

  /// Wallet updates after the first, which the wallet pushes when something
  /// it lists changes without a transaction.
  final _updates = StreamController<TxState>.broadcast();

  /// Signing sessions starting or ending, as the coordinator signals them.
  final signingSignals = StreamController<void>.broadcast();

  /// How often the address list was read.
  var addressReads = 0;

  /// Receive indices the app asked a device to show.
  final verified = <int>[];
  final List<AddressRow> receiveRows;
  final List<AddressRow> changeRows;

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
    this.coins = const [],
    this.refuseFreezing = const {},
    this.receiveRows = const [],
    this.changeRows = const [],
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
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  final FakeHomeWallet wallet;

  _FakeSuperWallet(this.wallet);

  @override
  BitcoinNetwork get network => BitcoinNetwork.bitcoin;

  @override
  Stream<TxState> subTxState({required MasterAppkey masterAppkey}) async* {
    yield wallet.txState;
    yield* wallet._updates.stream;
  }

  @override
  int height() => 285123;

  @override
  List<Coin> listCoins({required MasterAppkey masterAppkey}) => wallet.coins;

  @override
  List<AddressRow> addressRows({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
    required bool change,
  }) {
    wallet.addressReads++;
    if (change) return wallet.changeRows;
    final rows = wallet.receiveRows;
    final next = rows.lastOrNull;
    if (next == null || !wallet.shared.contains(next.index)) return rows;
    // Handing out the next address reveals the one after it, as the wallet does.
    AddressRow at(AddressRow row, int index, bool isNext) => AddressRow(
      index: index,
      address: row.address,
      isChange: row.isChange,
      used: index == row.index && row.used,
      txCount: index == row.index ? row.txCount : 0,
      balance: index == row.index ? row.balance : 0,
      isNext: isNext,
    );
    return [
      for (final row in rows.take(rows.length - 1)) row,
      at(next, next.index, false),
      at(next, next.index + 1, true),
    ];
  }

  @override
  Future<bool> markAddressShared({
    required MasterAppkey masterAppkey,
    required int derivationIndex,
  }) async {
    // As the wallet does, a newly shared address pushes a wallet update.
    final alreadyShared = wallet.shared.contains(derivationIndex);
    wallet.shared.add(derivationIndex);
    if (!alreadyShared) wallet._updates.add(wallet.txState);
    return alreadyShared;
  }

  @override
  int addressScanAhead() => 50;

  /// Always the bridge's test address, #24: Dart cannot make another.
  @override
  AddressInfo? getAddressInfo({
    required MasterAppkey masterAppkey,
    required int index,
  }) => index == 24 ? SuperWallet.testAddressInfo() : null;

  @override
  void setCoinFrozen({
    required MasterAppkey masterAppkey,
    required OutPoint outpoint,
    required bool frozen,
  }) {
    if (wallet.refuseFreezing.contains('$outpoint')) {
      throw StateError('that coin was just spent');
    }
    wallet.frozenCalls.add('$outpoint frozen: $frozen');
    // As the wallet does, the coin list changes and an update says so.
    final coins = wallet.coins;
    final at = coins.indexWhere((coin) => '${coin.outpoint}' == '$outpoint');
    if (at < 0) return;
    final coin = coins[at];
    coins[at] = Coin(
      outpoint: coin.outpoint,
      value: coin.value,
      address: coin.address,
      isChange: coin.isChange,
      derivationIndex: coin.derivationIndex,
      confirmationHeight: coin.confirmationHeight,
      confirmationTime: coin.confirmationTime,
      frozen: frozen,
    );
    wallet._updates.add(wallet.txState);
  }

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
  Stream<void> subSigningSessionSignals({required KeyId keyId}) async* {
    yield null;
    yield* _wallet(keyId)!.signingSignals.stream;
  }

  @override
  Stream<VerifyAddressProtocolState> verifyAddress({
    required KeyId keyId,
    required int addressIndex,
  }) {
    _wallet(keyId)!.verified.add(addressIndex);
    return const Stream.empty();
  }

  @override
  Future<void> cancelProtocol() async {}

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

/// Held by the one device plugged in.
class _FakeAccessStructure implements AccessStructure {
  @override
  List<DeviceId> devices() => [plugged.id];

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

/// An outpoint the app keys by its `txid:vout` text, which is all it reads.
class FakeOutPoint implements OutPoint {
  final String key;

  FakeOutPoint(this.key);

  @override
  String toString() => key;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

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
          navigatorKey: rootNavKey,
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
