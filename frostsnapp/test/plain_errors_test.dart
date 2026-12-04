import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/psbt.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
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

/// What the bridge hands Dart when the server refuses a broadcast.
const _refused = BroadcastError.failed(message: 'min relay fee not met');

/// What the bridge hands Dart when the server takes a broadcast and never answers.
const _unanswered = BroadcastError.unanswered(
  message: 'tcp://x did not answer the broadcast: no answer within 5s',
);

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
  @override
  int get confirmations => 0;

  @override
  Txid rawTxid() => _FakeTxid();

  @override
  String get txid => 'ab' * 32;

  @override
  int? timestamp() => null;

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

class _FakeRTransaction implements RTransaction {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUnsignedTx implements UnsignedTx {
  @override
  bool canBroadcast() => true;

  @override
  Future<RTransaction> withSignatures({
    required List<EncodedSignature> signatures,
  }) async => _FakeRTransaction();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSignedTx implements SignedTx {
  @override
  RTransaction get signedTx => _FakeRTransaction();

  @override
  EffectOfTx effect() =>
      const EffectOfTx(netValue: -10200, fee: 200, foreignOutputs: []);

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

/// A server that turns every transaction away, or with `answers: false`, takes it and never
/// answers.
class _ServerSuperWallet implements SuperWallet {
  _ServerSuperWallet({required this.answers});

  final bool answers;

  Future<void> _reply() => Future.error(answers ? _refused : _unanswered);

  @override
  BitcoinNetwork get network => BitcoinNetwork.signet;

  @override
  Future<void> broadcastTx({
    required MasterAppkey masterAppkey,
    required RTransaction tx,
  }) => _reply();

  @override
  Future<void> rebroadcast({required String txid}) => _reply();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

final _masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));

/// Settings sit above the app, as in the real one, so dialogs see them too.
Widget _inWallet(Widget child, {required bool serverAnswers}) =>
    SettingsContext(
      settings: _FakeSettings(),
      child: MaterialApp(
        navigatorKey: rootNavKey,
        home: Scaffold(
          body: WalletContext(
            wallet: Wallet(
              superWallet: _ServerSuperWallet(answers: serverAnswers),
              masterAppkey: _masterAppkey,
            ),
            txStream: const Stream.empty(),
            backupStream: const Stream.empty(),
            signingSessionSignals: const Stream.empty(),
            child: child,
          ),
        ),
      ),
    );

/// The one message on screen, in full.
String _shownMessage(String start) {
  final shown = find.textContaining(start);
  expect(shown, findsOneWidget);
  return (shown.evaluate().single.widget as Text).data!;
}

/// Says what happened, then the server's own words, without connection advice or the bridge's
/// class name.
void _expectServerRefusal(String firstSentence) {
  expect(_shownMessage(firstSentence), '$firstSentence min relay fee not met');
}

/// Lets the message's auto-dismiss timer run out, so no timer outlives the test.
Future<void> _waitOutMessages(WidgetTester tester) =>
    tester.pump(const Duration(seconds: 5));

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
  });

  Future<void> broadcast(WidgetTester tester, {required bool answers}) async {
    await tester.pumpWidget(
      _inWallet(
        serverAnswers: answers,
        TxDetailsPage.needsBroadcast(
          txStates: const Stream.empty(),
          txDetails: TxDetailsModel(tx: _FakeTx(), now: DateTime.now()),
          psbtMan: _FakePsbtManager(),
          signingParams: SigningFinished.of(
            sessionId: _session,
            masterAppkey: _masterAppkey,
          )!,
        ),
      ),
    );
    await tester.pumpAndSettle();
    await tester.tap(find.text('Broadcast'));
    await tester.pump();
    await tester.pump();
  }

  Future<void> rebroadcast(WidgetTester tester, {required bool answers}) async {
    await tester.pumpWidget(
      _inWallet(
        serverAnswers: answers,
        Builder(
          builder: (context) => TextButton(
            onPressed: () => rebroadcastAction(context, txid: 'ab' * 32),
            child: const Text('rebroadcast'),
          ),
        ),
      ),
    );
    await tester.tap(find.text('rebroadcast'));
    await tester.pump();
    await tester.pump();
  }

  testWidgets('a refused broadcast says so with the server\'s reason', (
    tester,
  ) async {
    await broadcast(tester, answers: true);

    _expectServerRefusal('Broadcasting failed.');
    await _waitOutMessages(tester);
  });

  // The server took the transaction, so it can still relay it.
  testWidgets('a broadcast with no answer doesn\'t claim nothing was sent', (
    tester,
  ) async {
    await broadcast(tester, answers: false);

    expect(
      _shownMessage('The transaction may still be sent.'),
      'The transaction may still be sent. Check the wallet before you retry.',
    );
    await _waitOutMessages(tester);
  });

  testWidgets('a refused rebroadcast says so with the server\'s reason', (
    tester,
  ) async {
    await rebroadcast(tester, answers: true);

    _expectServerRefusal('The app couldn\'t rebroadcast the transaction.');
    await _waitOutMessages(tester);
  });

  testWidgets('a rebroadcast with no answer says to try again later', (
    tester,
  ) async {
    await rebroadcast(tester, answers: false);

    expect(
      _shownMessage('The server didn\'t answer.'),
      'The server didn\'t answer. Try again in a minute.',
    );
    await _waitOutMessages(tester);
  });

  testWidgets(
    'an imported PSBT\'s broadcast with no answer doesn\'t claim nothing was sent',
    (tester) async {
      await tester.pumpWidget(
        _inWallet(
          serverAnswers: false,
          Builder(
            builder: (context) => TextButton(
              onPressed: () => showBroadcastConfirmDialog(
                context,
                masterAppkey: _masterAppkey,
                tx: _FakeSignedTx(),
                superWallet: WalletContext.of(context)!.superWallet,
              ),
              child: const Text('broadcast the PSBT'),
            ),
          ),
        ),
      );
      await tester.tap(find.text('broadcast the PSBT'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Broadcast'));
      await tester.pump();
      await tester.pump();

      expect(
        _shownMessage('The transaction may still be sent.'),
        'The transaction may still be sent. Check the wallet before you retry.',
      );
      await _waitOutMessages(tester);
    },
  );
}
