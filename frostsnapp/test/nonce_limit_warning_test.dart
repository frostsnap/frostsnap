import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;
}

class _FakeSession extends _Stub implements ActiveSignSession {}

/// The wallet has a signing session nobody has finished.
class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  List<ActiveSignSession> activeSigningSessions({required KeyId keyId}) => [
    _FakeSession(),
  ];
}

class _FakeSettings extends _Stub implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();
}

class _FakeSuperWallet extends _Stub implements SuperWallet {}

const _freesUpMore =
    'Finishing or cancelling pending signing sessions frees up more.';

/// Opens the explanation of a consolidation capped at [maxInputs].
Future<void> _explain(WidgetTester tester, int maxInputs) async {
  await tester.pumpWidget(
    SettingsContext(
      settings: _FakeSettings(),
      child: MaterialApp(
        home: Scaffold(
          body: WalletContext(
            wallet: Wallet(
              superWallet: _FakeSuperWallet(),
              masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
            ),
            txStream: const Stream.empty(),
            backupStream: const Stream.empty(),
            signingSessionSignals: const Stream.empty(),
            child: NonceLimitWarning(
              action: NonceLimitedAction.consolidate,
              maxInputs: maxInputs,
              spendable: 1000,
              total: 2000,
            ),
          ),
        ),
      ),
    ),
  );
  await tester.tap(find.byTooltip('Why is this limited?'));
  await tester.pumpAndSettle();
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
  });

  testWidgets(
    'unfinished signing isn\'t blamed for the inputs one topped-up stream holds',
    (tester) async {
      await _explain(tester, 30);
      expect(find.text(_freesUpMore), findsNothing);
    },
  );

  testWidgets(
    'unfinished signing is blamed when it leaves the devices nothing to sign with',
    (tester) async {
      await _explain(tester, 0);
      expect(find.text(_freesUpMore), findsOneWidget);
    },
  );
}
