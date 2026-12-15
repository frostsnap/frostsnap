import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_tx_details.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _UnsignedTx extends _Stub implements UnsignedTx {}

class _Finished extends _Stub implements FinishedSigning {
  @override
  final UnsignedTx unsignedTx = _UnsignedTx();

  @override
  final List<EncodedSignature> signatures = [
    EncodedSignature(field0: U8Array64(Uint8List(64))),
  ];
}

/// A coordinator where the session has stopped signing, and has either
/// finished or been forgotten.
class _Coordinator extends _Stub implements Coordinator {
  final bool finished;

  _Coordinator({required this.finished});

  @override
  ActiveSignSession? activeSigningSession({required SignSessionId sessionId}) =>
      null;

  @override
  FinishedSigning? finishedSigningForSession({
    required SignSessionId sessionId,
    required MasterAppkey masterAppkey,
  }) => finished ? _Finished() : null;
}

void main() {
  final sessionId = SignSessionId(field0: U8Array32(Uint8List(32)));
  final masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));

  test('a session that finished after the list was read offers broadcast', () {
    coord = _Coordinator(finished: true);
    expect(
      unbroadcastSigningParams(sessionId, masterAppkey),
      isA<SigningFinished>(),
    );
  });

  test('a forgotten session leaves the plain details', () {
    coord = _Coordinator(finished: false);
    expect(unbroadcastSigningParams(sessionId, masterAppkey), isNull);
  });
}
