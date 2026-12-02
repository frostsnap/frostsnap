import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_colors.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/psbt.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakePsbt implements Psbt {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi implements RustLibApi {
  @override
  Psbt crateApiBitcoinParseImportedPsbt({required List<int> bytes}) =>
      _FakePsbt();

  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeValidationError implements PsbtValidationError {
  @override
  String toString() => 'not ours';

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeOpaqueBroadcast implements Broadcast {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUnitBcast extends UnitBcast {
  _FakeUnitBcast() : super(field0: _FakeOpaqueBroadcast());

  @override
  Stream<void> watch() => const Stream.empty();
}

class _FakeSelection implements SignerSelection {
  @override
  UnitBcast changes() => _FakeUnitBcast();

  @override
  int threshold() => 1;

  @override
  int remaining() => 0;

  @override
  List<SignerRow> rows() => const [];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAccessStructure implements AccessStructure {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeFrostKey implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSelection();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  final validation = Completer<UnsignedTx>();

  @override
  Future<UnsignedTx> psbtToUnsignedTx({
    required Psbt psbt,
    required MasterAppkey masterAppkey,
    required SignerSelection signers,
  }) => validation.future;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
    caseAccentSource = (devices: const Stream.empty(), recorded: (_) => null);
  });

  testWidgets(
    'a PSBT that fails validation after Back shows nothing and pops nothing',
    (tester) async {
      final superWallet = _FakeSuperWallet();
      final wallet = Wallet(
        superWallet: superWallet,
        masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
      );
      late BuildContext home;
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (context) {
              home = context;
              return const Text('home');
            },
          ),
        ),
      );
      Navigator.of(
        home,
      ).push(MaterialPageRoute<void>(builder: (_) => const Text('underneath')));
      await tester.pumpAndSettle();
      Navigator.of(home).push(
        MaterialPageRoute<void>(
          builder: (_) => Scaffold(body: LoadPsbtPage(wallet: wallet)),
        ),
      );
      await tester.pumpAndSettle();

      final page = find.byType(LoadPsbtPage);
      final loading = tester
          .state<LoadPsbtPageState>(page)
          .tryStartSigningPsbt(tester.element(page), Uint8List(1));
      Navigator.of(tester.element(page)).pop();
      await tester.pump(const Duration(milliseconds: 50));
      expect(page, findsOneWidget);

      superWallet.validation.completeError(_FakeValidationError());
      await tester.pumpAndSettle();

      expect(find.text('Unable to process PSBT'), findsNothing);
      expect(find.text('underneath'), findsOneWidget);
      await loading;
    },
  );
}
