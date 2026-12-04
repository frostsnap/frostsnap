import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/fee_bump.dart';
import 'package:frostsnap/src/rust/api/psbt_manager.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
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
  _FakeTx({required this.confirmations, this.timestampSecs});

  @override
  int confirmations;
  final int? timestampSecs;

  @override
  String get txid => 'ab' * 32;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  int? timestamp() => timestampSecs;

  @override
  int? balanceDelta() => -10000;

  @override
  int? fee() => 200;

  @override
  double? get feerate => null;

  @override
  List<TxOutInfo> recipients() => const [];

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

class _FakeSuperWallet implements SuperWallet {
  @override
  Future<FeeBumpOptions> feeBumpOptions({
    required MasterAppkey masterAppkey,
    required String txid,
  }) async =>
      const FeeBumpOptions(increaseFee: false, cancel: false, cpfp: false);

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
  });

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
}
