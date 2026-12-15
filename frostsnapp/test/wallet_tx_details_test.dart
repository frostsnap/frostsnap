import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/labels.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_receive.dart';
import 'package:frostsnap/wallet_tx_details.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));
final _session = SignSessionId(field0: U8Array32(Uint8List(32)));

class _FakeApi implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeTxid implements Txid {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeTx implements Transaction {
  _FakeTx({
    required this.confirmations,
    this.timestampSecs,
    this.delta = -10000,
    this.outputs = const [],
  });

  @override
  int confirmations;
  final int? timestampSecs;

  /// What the transaction moves into the wallet: negative for a send.
  final int delta;
  final List<TxOutInfo> outputs;

  @override
  String get txid => 'ab' * 32;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  int? timestamp() => timestampSecs;

  @override
  int? balanceDelta() => delta;

  @override
  bool spendsOurs() => delta < 0;

  @override
  int? fee() => 200;

  @override
  double? get feerate => null;

  @override
  List<TxOutInfo> recipients() => outputs;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAddress implements Address {
  @override
  String toString() => 'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4';

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A payment of 10,000 sats to receive address #0.
class _FakeOwnedOutput implements TxOutInfo {
  @override
  Address? address({required BitcoinNetwork network}) => _FakeAddress();

  @override
  int get amount => 10000;

  @override
  bool get isMine => true;

  @override
  int? get derivationIndex => 0;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUnsignedTx implements UnsignedTx {
  @override
  bool canBroadcast() => true;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeFinishedSigning implements FinishedSigning {
  @override
  List<EncodedSignature> get signatures => [
    EncodedSignature(field0: U8Array64(Uint8List(64))),
  ];

  @override
  UnsignedTx get unsignedTx => _FakeUnsignedTx();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  /// The signed sessions forgotten.
  final forgotten = <SignSessionId>[];

  @override
  Future<void> forgetFinishedSignSession({required SignSessionId ssid}) async =>
      forgotten.add(ssid);

  @override
  FinishedSigning? finishedSigningForSession({
    required SignSessionId sessionId,
    required MasterAppkey masterAppkey,
  }) => _FakeFinishedSigning();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakePsbtManager implements PsbtManager {
  @override
  Psbt? withSsid({required SignSessionId ssid}) => null;

  @override
  Psbt? withTxid({required Txid txid}) => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSettings implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeScript implements ScriptBuf {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// The address a payment arrived at, as Receive shows it.
class _FakeReceiveAddress implements Address {
  @override
  String toString() => 'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4';

  @override
  String bip21Uri({int? amount, String? label}) => 'bitcoin:$this';

  @override
  ScriptBuf spk() => _FakeScript();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAddressInfo implements AddressInfo {
  @override
  Address get address => _FakeReceiveAddress();

  @override
  int get index => 0;

  @override
  bool get external => true;

  @override
  bool get used => true;

  @override
  bool get revealed => true;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAppCtx implements AppCtx {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  /// Every address looked up to hand out again.
  final handedOut = <String>[];

  @override
  BitcoinNetwork get network => BitcoinNetwork.bitcoin;

  @override
  AddressInfo? ownedAddressInfo({
    required MasterAppkey masterAppkey,
    required Address address,
  }) {
    handedOut.add(address.toString());
    return _FakeAddressInfo();
  }

  /// The details show the transaction's label, and this transaction has none.
  @override
  String? label({required MasterAppkey masterAppkey, required LabelRefFfi r}) =>
      null;

  @override
  String? txLabel({required MasterAppkey masterAppkey, required String txid}) =>
      null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  late _FakeCoordinator coordinator;

  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
  });

  setUp(() => coord = coordinator = _FakeCoordinator());

  testWidgets(
    'a reopened broadcastable transaction confirmed elsewhere offers no cancel or broadcast',
    (tester) async {
      final masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));
      final txStates = StreamController<TxState>.broadcast();
      addTearDown(txStates.close);
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SettingsContext(
              settings: _FakeSettings(),
              child: WalletContext(
                wallet: Wallet(
                  superWallet: _FakeSuperWallet(),
                  masterAppkey: masterAppkey,
                ),
                txStream: const Stream.empty(),
                backupStream: const Stream.empty(),
                signingSessionSignals: const Stream.empty(),
                child: TxDetailsPage.needsBroadcast(
                  txStates: txStates.stream,
                  txDetails: TxDetailsModel(
                    tx: _FakeTx(confirmations: 0),
                    now: DateTime.now(),
                  ),
                  psbtMan: _FakePsbtManager(),
                  signingParams: SigningFinished.of(
                    sessionId: _session,
                    masterAppkey: masterAppkey,
                  )!,
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Signed'), findsOneWidget);
      expect(find.text('Cancel').hitTestable(), findsOneWidget);
      expect(find.text('Broadcast').hitTestable(), findsOneWidget);

      final nowSecs = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      txStates.add(
        TxState(
          txs: [_FakeTx(confirmations: 1, timestampSecs: nowSecs)],
          balance: 0,
          untrustedPendingBalance: 0,
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Sent'), findsOneWidget);
      expect(find.text('Cancel').hitTestable(), findsNothing);
      expect(find.text('Broadcast').hitTestable(), findsNothing);
    },
  );

  /// The address a payment arrived at can be handed out again from the details. Copying it
  /// there would skip the label Receive requires, so a tap opens Receive on that address, with
  /// its Label field and Copy waiting for a label, and the clipboard stays untouched.
  testWidgets('tapping where a payment arrived goes through Receive', (
    tester,
  ) async {
    final copied = <Object?>[];
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, (call) async {
          if (call.method == 'Clipboard.setData') copied.add(call.arguments);
          return null;
        });
    final superWallet = _FakeSuperWallet();
    await tester.pumpWidget(
      FrostsnapContext(
        logStream: const Stream.empty(),
        appCtx: _FakeAppCtx(),
        child: MaterialApp(
          home: Scaffold(
            body: SettingsContext(
              settings: _FakeSettings(),
              child: WalletContext(
                wallet: Wallet(
                  superWallet: superWallet,
                  masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
                ),
                txStream: const Stream.empty(),
                backupStream: const Stream.empty(),
                signingSessionSignals: const Stream.empty(),
                child: TxDetailsPage(
                  txStates: const Stream.empty(),
                  txDetails: TxDetailsModel(
                    tx: _FakeTx(
                      confirmations: 1,
                      delta: 10000,
                      outputs: [_FakeOwnedOutput()],
                    ),
                    now: DateTime.now(),
                  ),
                  psbtMan: _FakePsbtManager(),
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    await tester.tap(find.textContaining('Received at'));
    await tester.pumpAndSettle();
    expect(copied, isEmpty);
    expect(find.byType(ReceivePage), findsOneWidget);
    expect(find.widgetWithText(TextField, 'Label'), findsOneWidget);
    final copy = tester.widget<ButtonStyleButton>(
      find.ancestor(
        of: find.text('Copy'),
        matching: find.byWidgetPredicate((w) => w is ButtonStyleButton),
      ),
    );
    expect(copy.enabled, isFalse, reason: 'Copy waits for a label');
    expect(superWallet.handedOut, [
      'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4',
    ]);
  });

  /// A signed send may still go out from an exported PSBT, so cancelling it here only forgets
  /// the session. Nothing touches the send's labels, which wait for the send to arrive.
  testWidgets('cancelling a signed send only forgets the session', (
    tester,
  ) async {
    final masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: SettingsContext(
            settings: _FakeSettings(),
            child: WalletContext(
              wallet: Wallet(
                superWallet: _FakeSuperWallet(),
                masterAppkey: masterAppkey,
              ),
              txStream: const Stream.empty(),
              backupStream: const Stream.empty(),
              signingSessionSignals: const Stream.empty(),
              child: TxDetailsPage.needsBroadcast(
                txStates: const Stream.empty(),
                txDetails: TxDetailsModel(
                  tx: _FakeTx(confirmations: 0),
                  now: DateTime.now(),
                ),
                psbtMan: _FakePsbtManager(),
                signingParams: SigningFinished.of(
                  sessionId: _session,
                  masterAppkey: masterAppkey,
                )!,
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    await tester.tap(find.text('Cancel').hitTestable());
    await tester.pumpAndSettle();
    await tester.tap(find.text('I\'m Sure!'));
    await tester.pumpAndSettle();

    expect(coordinator.forgotten, [_session]);
  });
}
