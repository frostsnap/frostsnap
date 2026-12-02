import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

import 'support/coin_fakes.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

class _FakeFrostKey extends _Stub implements FrostKey {
  @override
  String keyName() => 'Savings';
}

/// What the delete did, in order.
final _steps = <String>[];

class _FakeCoordinator extends _Stub implements Coordinator {
  /// What deleting the key throws, if anything.
  Object? refusal;

  /// What deleting the key throws once the key is gone from memory. The coordinator drops the
  /// key from memory before writing, so the database may or may not still hold it.
  Object? refusalAfterDeleting;

  bool deleted = false;

  @override
  FrostKey? getFrostKey({required KeyId keyId}) =>
      deleted ? null : _FakeFrostKey();

  @override
  Future<void> deleteKey({required KeyId keyId}) async {
    if (refusal != null) throw refusal!;
    deleted = true;
    _steps.add('key');
    if (refusalAfterDeleting != null) throw refusalAfterDeleting!;
  }
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  /// What each step throws, if anything.
  Object? noteRefusal;
  Object? forgetRefusal;

  @override
  void beginForgetWallet({required MasterAppkey masterAppkey}) {
    if (noteRefusal != null) throw noteRefusal!;
    _steps.add('note');
  }

  @override
  void cancelForgetWallet({required MasterAppkey masterAppkey}) =>
      _steps.add('cancel');

  @override
  void finishForgetWallet({required MasterAppkey masterAppkey}) {
    if (forgetRefusal != null) throw forgetRefusal!;
    _steps.add('forget');
  }
}

/// Opens the delete page for `superWallet` and holds the delete button down.
Future<void> _holdToDelete(
  WidgetTester tester,
  _FakeSuperWallet superWallet, {
  _FakeCoordinator? coordinator,
}) async {
  coord = coordinator ?? _FakeCoordinator();
  await tester.pumpWidget(
    SettingsContext(
      settings: FakeSettings(),
      // The error snack draws on the root navigator's overlay, as in the app.
      child: MaterialApp(
        navigatorKey: rootNavKey,
        home: Scaffold(
          body: WalletContext(
            wallet: Wallet(
              superWallet: superWallet,
              masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
            ),
            txStream: const Stream.empty(),
            backupStream: const Stream.empty(),
            signingSessionSignals: const Stream.empty(),
            child: const SingleChildScrollView(child: DeleteWalletPage()),
          ),
        ),
      ),
    ),
  );

  final hold = await tester.startGesture(
    tester.getCenter(find.text('Hold to Delete')),
  );
  await tester.pump(const Duration(seconds: 4));
  await hold.up();
  await tester.pumpAndSettle();
}

void main() {
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  setUp(_steps.clear);

  /// The dialog promises the app forgets the wallet, and its labels and frozen coins are part of
  /// what the app knows of the wallet. The deletion is noted first, then the key goes, then the
  /// labels and freezes, so a wallet that stays never loses them and a deleted one never keeps
  /// them.
  testWidgets('deleting a wallet notes it, deletes the key, then forgets', (
    tester,
  ) async {
    await _holdToDelete(tester, _FakeSuperWallet());
    expect(_steps, ['note', 'key', 'forget']);
    expect(
      find.text('The wallet has been successfully deleted.'),
      findsOneWidget,
    );
  });

  testWidgets('a deletion that can\'t be noted deletes nothing', (
    tester,
  ) async {
    await _holdToDelete(
      tester,
      _FakeSuperWallet()..noteRefusal = Exception('database is locked'),
    );
    expect(_steps, isEmpty, reason: 'the key stays');
    expect(find.text('Wallet Deleted'), findsNothing);
    expect(find.textContaining('wasn\'t deleted'), findsOneWidget);
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
  });

  /// A key the coordinator can't delete stays, so its labels and freezes stay too, and the
  /// note is dropped.
  testWidgets('a key that can\'t be deleted keeps its labels', (tester) async {
    await _holdToDelete(
      tester,
      _FakeSuperWallet(),
      coordinator: _FakeCoordinator()
        ..refusal = Exception('database is locked'),
    );
    expect(_steps, ['note', 'cancel']);
    expect(find.text('Wallet Deleted'), findsNothing);
    expect(find.textContaining('wasn\'t deleted'), findsOneWidget);
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
  });

  /// Deleting the key can fail once the key is gone from memory, whether or not the database
  /// let it go. Neither forgetting nor keeping the labels is safe then, so the note stays for
  /// the next launch, which finishes or drops it by what the database holds.
  testWidgets(
    'a key deletion that fails partway leaves the labels to the next launch',
    (tester) async {
      await _holdToDelete(
        tester,
        _FakeSuperWallet(),
        coordinator: _FakeCoordinator()
          ..refusalAfterDeleting = Exception('disk I/O error'),
      );
      expect(_steps, [
        'note',
        'key',
      ], reason: 'neither forgotten nor cancelled');
      expect(find.text('Wallet Deleted'), findsNothing);
      expect(find.textContaining('Restart the app'), findsOneWidget);
      await tester.pump(const Duration(seconds: 5));
      await tester.pumpAndSettle();
    },
  );

  /// The key is gone, so the wallet is deleted. Labels the database won't let go of yet go at
  /// the next launch, and the dialog says when.
  testWidgets('labels that can\'t go yet go at the next launch', (
    tester,
  ) async {
    await _holdToDelete(
      tester,
      _FakeSuperWallet()..forgetRefusal = Exception('database is locked'),
    );
    expect(_steps, ['note', 'key']);
    expect(find.text('Wallet Deleted'), findsOneWidget);
    expect(find.textContaining('next time the app starts'), findsOneWidget);
  });
}
