import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_stranded_coins.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakeApi implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  @override
  FrostKey? getFrostKey({required KeyId keyId}) => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAppCtx implements AppCtx {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// The slivers a wallet's history shows, built in the contexts a wallet page has.
Future<List<Widget>> _slivers(
  WidgetTester tester, {
  bool? showStrandedCoinsBanner,
}) async {
  late List<Widget> slivers;
  final atTop = ValueNotifier(true);
  addTearDown(atTop.dispose);
  await tester.pumpWidget(
    FrostsnapContext(
      logStream: const Stream.empty(),
      appCtx: _FakeAppCtx(),
      child: WalletContext(
        wallet: Wallet(
          superWallet: _FakeSuperWallet(),
          masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
        ),
        txStream: const Stream.empty(),
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: Builder(
          builder: (context) {
            slivers = showStrandedCoinsBanner == null
                ? walletTxSlivers(context: context, atTopNotifier: atTop)
                : walletTxSlivers(
                    context: context,
                    atTopNotifier: atTop,
                    showStrandedCoinsBanner: showStrandedCoinsBanner,
                  );
            return const SizedBox();
          },
        ),
      ),
    ),
  );
  return slivers;
}

bool _hasStrandedCoinsBanner(List<Widget> slivers) => slivers.any(
  (sliver) =>
      sliver is SliverToBoxAdapter && sliver.child is StrandedCoinsBanner,
);

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
  });

  testWidgets('a wallet history offers to consolidate stranded coins', (
    tester,
  ) async {
    expect(_hasStrandedCoinsBanner(await _slivers(tester)), isTrue);
  });

  testWidgets('a shared wallet history leaves the stranded coins out', (
    tester,
  ) async {
    final slivers = await _slivers(tester, showStrandedCoinsBanner: false);
    expect(_hasStrandedCoinsBanner(slivers), isFalse);
  });
}
