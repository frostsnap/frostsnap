import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/label_field.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/labels.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_receive.dart';
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:pretty_qr_code/pretty_qr_code.dart';

import 'support/coin_fakes.dart';

const _addr0 = 'bc1pp7w6kxnj7lzgm29pmuhezwl0vjdlcrthqukll5gn9xuqfq5n673smy4m63';
const _addr1 = 'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeScript extends _Stub implements ScriptBuf {}

class _FakeAddress extends _Stub implements Address {
  _FakeAddress(this.text);

  final String text;

  @override
  String toString() => text;

  @override
  String bip21Uri({int? amount, String? label}) => 'bitcoin:$text';

  @override
  ScriptBuf spk() => _FakeScript();
}

class _FakeAddressInfo extends _Stub implements AddressInfo {
  _FakeAddressInfo(this.index, String address, {this.external = true})
    : address = _FakeAddress(address);

  @override
  final int index;

  @override
  final Address address;

  @override
  final bool external;

  @override
  bool get used => false;

  @override
  bool get revealed => true;
}

/// The wallet as the receive page sees it: two receive addresses, the labels kept on them, and
/// every label written, in order.
class _FakeSuperWallet extends _Stub implements SuperWallet {
  final addresses = {
    0: _FakeAddressInfo(0, _addr0),
    1: _FakeAddressInfo(1, _addr1),
  };
  final labels = <String, String>{};
  final writes = <(String, String)>[];

  /// Every address handed out, as (index, on the receive keychain).
  final shared = <(int, bool)>[];

  /// When set, marking an address shared waits for this, as a database write does.
  Completer<bool>? sharing;

  /// What marking an address shared throws, if anything.
  Object? sharingFails;

  /// What each transaction is called, by txid.
  final txLabels = <String, String>{};

  @override
  String? txLabel({required MasterAppkey masterAppkey, required String txid}) =>
      txLabels[txid];

  /// What the wallet throws instead of saving a label, if anything.
  Object? refuses;

  @override
  AddressInfo nextAddress({required MasterAppkey masterAppkey}) =>
      addresses[0]!;

  @override
  AddressInfo? getAddressInfo({
    required MasterAppkey masterAppkey,
    required int index,
  }) => addresses[index];

  @override
  List<AddressInfo> addressesState({required MasterAppkey masterAppkey}) =>
      addresses.values.toList();

  @override
  Future<bool> markAddressShared({
    required MasterAppkey masterAppkey,
    required int derivationIndex,
    required bool receive,
  }) async {
    shared.add((derivationIndex, receive));
    if (sharingFails case final error?) throw error;
    return await sharing?.future ?? false;
  }

  @override
  String? label({required MasterAppkey masterAppkey, required LabelRefFfi r}) =>
      switch (r) {
        LabelRefFfi_Addr(:final field0) => labels[field0],
        _ => null,
      };

  @override
  void setLabel({
    required MasterAppkey masterAppkey,
    required LabelRefFfi r,
    required String label,
  }) {
    if (refuses case final error?) throw error;
    // Kept as given, so a test sees exactly what the page saves.
    final address = (r as LabelRefFfi_Addr).field0;
    labels[address] = label;
    writes.add((address, label));
  }
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

class _FakeFrostKey extends _Stub implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => const [];
}

/// Enough of the coordinator for Verify to start with no device plugged in.
class _FakeCoordinator extends _Stub implements Coordinator {
  int verifies = 0;

  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  Stream<VerifyAddressProtocolState> verifyAddress({
    required KeyId keyId,
    required int addressIndex,
  }) {
    verifies++;
    return const Stream.empty();
  }

  @override
  Future<void> cancelProtocol() async {}

  @override
  DeviceListState deviceListState() =>
      const DeviceListState(devices: [], unlisted: [], stateId: 0);

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => const Stream.empty();
}

class _FakeAppCtx extends _Stub implements AppCtx {}

/// A confirmed payment of 10,000 sats to whichever address asks.
class _FakeReceivedTx extends _Stub implements Transaction {
  @override
  String get txid => 'ab' * 32;

  @override
  int get confirmations => 1;

  @override
  int? timestamp() => 1700000000;

  @override
  int? balanceDelta() => 10000;

  @override
  int? sumInputsSpendingSpk({required ScriptBuf spk}) => 0;

  @override
  int sumOutputsToSpk({required ScriptBuf spk}) => 10000;
}

final _masterAppkey = MasterAppkey(field0: U8Array65(Uint8List(65)));

/// Everything written to the clipboard in a test.
final _copied = <Object?>[];
late _FakeCoordinator _coordinator;

/// Opens the receive page on address #0 the way the wallet opens it.
Future<_FakeSuperWallet> _openReceive(
  WidgetTester tester, {
  _FakeSuperWallet? superWallet,
  AddressInfo? address,
  Stream<TxState> txStream = const Stream.empty(),
}) async {
  final fake = superWallet ?? _FakeSuperWallet();
  final wallet = Wallet(superWallet: fake, masterAppkey: _masterAppkey);
  await tester.pumpWidget(
    FrostsnapContext(
      logStream: const Stream.empty(),
      appCtx: _FakeAppCtx(),
      child: SettingsContext(
        settings: FakeSettings(),
        child: MaterialApp(
          home: Scaffold(
            body: WalletContext(
              wallet: wallet,
              txStream: const Stream.empty(),
              backupStream: const Stream.empty(),
              signingSessionSignals: const Stream.empty(),
              child: SingleChildScrollView(
                child: ReceivePage(
                  wallet: wallet,
                  txStream: txStream,
                  address: address,
                ),
              ),
            ),
          ),
        ),
      ),
    ),
  );
  await tester.pumpAndSettle();
  return fake;
}

/// Unmounts the page and lets the timers its buttons started run out.
Future<void> _close(WidgetTester tester) async {
  await tester.pumpWidget(const SizedBox());
  await tester.pump(const Duration(seconds: 2));
}

Finder get _field => find.widgetWithText(TextField, 'Label');

ButtonStyleButton _button(WidgetTester tester, String text) =>
    tester.widget<ButtonStyleButton>(
      find.ancestor(
        of: find.text(text),
        matching: find.byWidgetPredicate((w) => w is ButtonStyleButton),
      ),
    );

ListTile _verifyTile(WidgetTester tester) => tester.widget<ListTile>(
  find.ancestor(
    of: find.text('Verify Address'),
    matching: find.byType(ListTile),
  ),
);

bool _canHandOut(WidgetTester tester) {
  final copy = _button(tester, 'Copy').enabled;
  final qr = _button(tester, 'QR Code').enabled;
  final verify =
      _verifyTile(tester).enabled && _verifyTile(tester).onTap != null;
  expect({copy, qr, verify}, hasLength(1), reason: 'all three agree');
  return copy;
}

/// Picks receive address `index` from the address list, as the header's button opens it.
Future<void> _pickAddress(WidgetTester tester, int index) async {
  await tester.tap(find.textContaining('Address #').hitTestable());
  await tester.pumpAndSettle();
  await tester.tap(find.text('#$index'));
  await tester.pumpAndSettle();
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
  });

  setUp(() {
    // Copy writes to the system clipboard, which a test has no platform for.
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, (call) async {
          if (call.method == 'Clipboard.setData') _copied.add(call.arguments);
          return null;
        });
    _copied.clear();
    coord = _coordinator = _FakeCoordinator();
  });

  testWidgets('asks for a label', (tester) async {
    await _openReceive(tester);
    expect(_field, findsOneWidget);
    await _close(tester);
  });

  testWidgets('Copy, QR and Verify wait for a label', (tester) async {
    await _openReceive(tester);
    expect(_canHandOut(tester), isFalse);

    await tester.enterText(_field, '   ');
    await tester.pump();
    expect(_canHandOut(tester), isFalse, reason: 'blank is not a label');

    await tester.enterText(_field, 'Acme payroll');
    await tester.pump();
    expect(_canHandOut(tester), isTrue);
    await _close(tester);
  });

  testWidgets('Copy saves the label to the address', (tester) async {
    final wallet = await _openReceive(tester);
    await tester.enterText(_field, '  Acme payroll ');
    await tester.pump();
    await tester.tap(find.text('Copy'));
    await tester.pump();

    expect(wallet.labels, {_addr0: 'Acme payroll'});
    await _close(tester);
  });

  testWidgets('QR saves the label to the address', (tester) async {
    final wallet = await _openReceive(tester);
    await tester.enterText(_field, 'Acme payroll');
    await tester.pump();
    await tester.tap(find.text('QR Code'));
    await tester.pump();

    expect(wallet.labels, {_addr0: 'Acme payroll'});
    await _close(tester);
  });

  testWidgets('Verify saves the label to the address', (tester) async {
    final wallet = await _openReceive(tester);
    await tester.enterText(_field, 'Acme payroll');
    await tester.pump();
    await tester.tap(find.text('Verify Address'));
    await tester.pump();

    expect(wallet.labels, {_addr0: 'Acme payroll'});
    await _close(tester);
  });

  testWidgets('a label is saved once, not again on every Copy', (tester) async {
    final wallet = await _openReceive(tester);
    await tester.enterText(_field, 'Acme payroll');
    await tester.pump();
    await tester.tap(find.text('Copy'));
    await tester.pump(const Duration(seconds: 1));
    await tester.tap(find.text('Share Address').hitTestable());
    await tester.pumpAndSettle();
    await tester.tap(find.text('Copy').hitTestable());
    await tester.pump();

    expect(wallet.writes, [(_addr0, 'Acme payroll')]);
    await _close(tester);
  });

  testWidgets('an address with a label shows it and can be copied at once', (
    tester,
  ) async {
    final wallet = _FakeSuperWallet()..labels[_addr0] = 'Acme payroll';
    await _openReceive(tester, superWallet: wallet);

    expect(tester.widget<TextField>(_field).controller!.text, 'Acme payroll');
    expect(_canHandOut(tester), isTrue);
    await _close(tester);
  });

  testWidgets('an unsaved label never moves to another address', (
    tester,
  ) async {
    final wallet = _FakeSuperWallet()..labels[_addr1] = 'Savings';
    await _openReceive(tester, superWallet: wallet);
    await tester.enterText(_field, 'Typed for #0');
    await tester.pump();

    await _pickAddress(tester, 1);
    expect(
      tester.widget<TextField>(_field).controller!.text,
      'Savings',
      reason: 'address #1 shows its own label',
    );

    await _pickAddress(tester, 0);
    expect(
      tester.widget<TextField>(_field).controller!.text,
      isEmpty,
      reason: 'the unsaved label was never #0\'s',
    );
    expect(_canHandOut(tester), isFalse);
    expect(wallet.writes, isEmpty, reason: 'nothing was saved anywhere');
    await _close(tester);
  });

  testWidgets('a 255-character label fits a 320-wide phone', (tester) async {
    tester.view.physicalSize = const Size(320, 640);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);
    await _openReceive(tester);

    await tester.enterText(_field, 'مرحبا 🧡 ${'Acme payroll ' * 20}');
    await tester.pump();

    expect(tester.takeException(), isNull, reason: 'nothing overflows');
    await _close(tester);
  });

  // The field in the real Share Address card, with the longest label it takes, at large text.
  // The card's own header, the "Address #N" button beside "Share Address", already overflows at
  // 2x text below 412 px and at 3.2x below 600 px, before any label is drawn. Phones keep their
  // layout in this change, so the larger sizes are drawn at the narrowest width the header takes.
  for (final (width, textScale) in [
    (320.0, 1.0),
    (320.0, 1.3),
    (412.0, 2.0),
    (600.0, 3.2),
  ]) {
    testWidgets(
      'the field in the share card fits ${width.round()} px at ${textScale}x text',
      (tester) async {
        tester.view.physicalSize = Size(width, 640);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.reset);
        tester.platformDispatcher.textScaleFactorTestValue = textScale;
        addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
        await _openReceive(tester);
        await tester.enterText(_field, 'مرحبا 🧡 ${'Acme payroll ' * 20}');
        await tester.pump();

        expect(tester.takeException(), isNull, reason: 'nothing overflows');
        final field = tester.getRect(_field);
        final card = tester.getRect(
          find.ancestor(of: _field, matching: find.byType(Card)).first,
        );
        expect(field.left, greaterThanOrEqualTo(card.left));
        expect(field.right, lessThanOrEqualTo(card.right));
        expect(
          tester.getTopLeft(find.text('Copy')).dy,
          greaterThan(field.bottom),
          reason: 'the buttons stay below the field',
        );
        await _close(tester);
      },
    );
  }

  testWidgets('the label field holds 255 characters, emoji counted each', (
    tester,
  ) async {
    final controller = TextEditingController();
    addTearDown(controller.dispose);
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: LabelField(controller: controller)),
      ),
    );

    await tester.enterText(_field, '🧡' * 300);
    await tester.pump();

    expect(controller.text.runes.length, 255);
    expect(controller.text, '🧡' * 255);
  });

  testWidgets('leading and trailing spaces do not use up the 255', (
    tester,
  ) async {
    final controller = TextEditingController();
    addTearDown(controller.dispose);
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: LabelField(controller: controller)),
      ),
    );

    await tester.enterText(_field, '   ${'🧡' * 255}   ');
    await tester.pump();

    expect(
      controller.text,
      '🧡' * 255,
      reason: 'the wallet trims the spaces and keeps all 255 emoji',
    );
  });

  /// A change address handed out by hand, from Check address, brings in a payment like any
  /// receive address, so it needs a label too. The label is kept on the address, and the address
  /// is revealed on the change keychain so no send takes it as change.
  testWidgets('a change address needs a label too', (tester) async {
    final wallet = await _openReceive(
      tester,
      address: _FakeAddressInfo(5, _addr1, external: false),
    );
    expect(_field, findsOneWidget);
    expect(_button(tester, 'Copy').enabled, isFalse);
    expect(_button(tester, 'QR Code').enabled, isFalse);

    await tester.enterText(_field, 'Refund from Bob');
    await tester.pump();
    await tester.tap(find.text('Copy'));
    await tester.pump();
    expect(wallet.writes, [(_addr1, 'Refund from Bob')]);
    expect(wallet.shared, [(5, false)]);
    await _close(tester);
  });

  /// Verify shows the address on a device for the payer to read, which hands it out the same as
  /// Copy and QR do.
  testWidgets('Verify marks the address handed out', (tester) async {
    final wallet = await _openReceive(tester);
    await tester.enterText(_field, 'Acme payroll');
    await tester.pump();
    await tester.tap(find.text('Verify Address'));
    await tester.pump();
    expect(wallet.shared, [(0, true)]);
    await _close(tester);
  });

  testWidgets('a lone variation selector can\'t enable sharing', (
    tester,
  ) async {
    await _openReceive(tester);
    await tester.enterText(_field, '\uFE0F');
    await tester.pump();
    expect(
      _canHandOut(tester),
      isFalse,
      reason: 'the label has no visible glyph',
    );
    await _close(tester);
  });

  /// On a phone the page is a bottom sheet, and the keyboard opens over the bottom of the
  /// screen. The Label field and the buttons it unlocks stay above the keyboard.
  testWidgets('the keyboard leaves the Label field and its buttons in sight', (
    tester,
  ) async {
    const screen = Size(360, 640);
    const keyboard = 300.0;
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = screen;
    addTearDown(tester.view.reset);
    final wallet = Wallet(
      superWallet: _FakeSuperWallet(),
      masterAppkey: _masterAppkey,
    );
    await tester.pumpWidget(
      FrostsnapContext(
        logStream: const Stream.empty(),
        appCtx: _FakeAppCtx(),
        child: MaterialApp(
          home: Scaffold(
            body: WalletContext(
              wallet: wallet,
              txStream: const Stream.empty(),
              backupStream: const Stream.empty(),
              signingSessionSignals: const Stream.empty(),
              child: Builder(
                builder: (context) => TextButton(
                  onPressed: () => showBottomSheetOrDialog(
                    context,
                    title: const Text('Receive'),
                    builder: (sheet, scrollController) =>
                        WalletContext.of(context)!.wrap(
                          ReceivePage(
                            wallet: wallet,
                            txStream: const Stream.empty(),
                            scrollController: scrollController,
                          ),
                        ),
                  ),
                  child: const Text('open'),
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.text('open'));
    await tester.pumpAndSettle();
    await tester.tap(_field);
    tester.view.viewInsets = const FakeViewPadding(bottom: keyboard);
    await tester.pumpAndSettle();

    for (final shown in [_field, find.text('Copy'), find.text('QR Code')]) {
      final rect = tester.getRect(shown);
      expect(rect.top, greaterThanOrEqualTo(0), reason: '$shown is on screen');
      expect(
        rect.bottom,
        lessThanOrEqualTo(screen.height - keyboard),
        reason: '$shown sits above the keyboard',
      );
      expect(
        shown.hitTestable(),
        findsOneWidget,
        reason: '$shown can be tapped',
      );
    }
    await _close(tester);
  });

  /// Showing the QR code hands the address out, whether or not the user taps Done after, so
  /// the address is marked shared before the code shows.
  testWidgets('QR marks the address shared before showing it', (tester) async {
    final wallet = await _openReceive(tester);
    await tester.enterText(_field, 'Invoice');
    await tester.pump();
    await tester.tap(find.text('QR Code'));
    await tester.pumpAndSettle();
    expect(find.byType(PrettyQrView), findsOneWidget);
    expect(wallet.shared, [(0, true)]);
    await _close(tester);
  });

  /// Copy waits until the address is marked shared, written to the database, before the
  /// address reaches the clipboard.
  testWidgets('Copy waits for the address to be marked shared', (tester) async {
    final wallet = _FakeSuperWallet()..sharing = Completer<bool>();
    await _openReceive(tester, superWallet: wallet);
    await tester.enterText(_field, 'Invoice');
    await tester.pump();
    await tester.tap(find.text('Copy'));
    await tester.pump();
    expect(_copied, isEmpty, reason: 'nothing copied before the write');
    wallet.sharing!.complete(false);
    await tester.pump();
    expect(_copied, hasLength(1));
    await _close(tester);
  });

  /// When the address can't be marked shared, nothing hands it out: no clipboard, no QR code
  /// and no check on a device.
  testWidgets('an address that can\'t be marked shared is shown nowhere', (
    tester,
  ) async {
    final wallet = _FakeSuperWallet()..sharingFails = Exception('disk full');
    await _openReceive(tester, superWallet: wallet);
    await tester.enterText(_field, 'Invoice');
    await tester.pump();
    for (final action in ['Copy', 'QR Code', 'Verify Address']) {
      await tester.tap(find.text(action));
      await tester.pumpAndSettle();
    }
    expect(_copied, isEmpty);
    expect(find.byType(PrettyQrView), findsNothing);
    expect(_coordinator.verifies, 0);
    await _close(tester);
  });

  /// Copy moves on to Verify after a moment. When the user picks another address meanwhile,
  /// Verify never starts on that address, which nobody handed out.
  testWidgets('Copy never verifies an address picked since', (tester) async {
    final clipboard = Completer<void>();
    final wallet = await _openReceive(tester);
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, (call) async {
          if (call.method == 'Clipboard.setData') {
            await clipboard.future;
            _copied.add(call.arguments);
          }
          return null;
        });
    await tester.enterText(_field, 'Invoice');
    await tester.pump();
    await tester.tap(find.text('Copy'));
    await tester.pump();
    await _pickAddress(tester, 1);
    clipboard.complete();
    await tester.pump(const Duration(seconds: 1));
    await tester.pump(const Duration(seconds: 1));

    expect(wallet.shared, [(0, true)]);
    expect(_coordinator.verifies, 0);
    await _close(tester);
  });

  testWidgets('a pasted line break becomes a space', (tester) async {
    await _openReceive(tester);
    await tester.enterText(_field, 'Acme\npayroll');
    await tester.pump();
    expect(tester.widget<TextField>(_field).controller!.text, 'Acme payroll');
    await _close(tester);
  });

  /// When the wallet refuses the label, the address is not handed out: nothing on the
  /// clipboard, no QR code, no check on a device, and the address is not marked as shared.
  testWidgets('a label the wallet refuses hands out nothing', (tester) async {
    final wallet = _FakeSuperWallet()..refuses = Exception('disk full');
    await _openReceive(tester, superWallet: wallet);
    await tester.enterText(_field, 'Acme payroll');
    await tester.pump();

    await tester.tap(find.text('Copy'));
    await tester.pump(const Duration(seconds: 1));
    await tester.tap(find.text('QR Code'));
    await tester.pump(const Duration(seconds: 1));
    await tester.tap(find.text('Verify Address'));
    await tester.pump(const Duration(seconds: 1));

    expect(_copied, isEmpty);
    expect(find.byType(PrettyQrView), findsNothing);
    expect(_coordinator.verifies, 0);
    expect(wallet.shared, isEmpty);
    await _close(tester);
  });

  /// The field keeps a label the way the wallet stores labels, and asks for something visible.
  group('the field keeps what the wallet keeps', () {
    for (final (typed, shown) in [
      ('\u0001', ' '),
      ('\t', ' '),
      ('\u200b', '\u200b'),
      ('Acme\tpayroll', 'Acme payroll'),
    ]) {
      testWidgets('${jsonEncode(typed)} shows as ${jsonEncode(shown)}', (
        tester,
      ) async {
        await _openReceive(tester);
        await tester.enterText(_field, typed);
        await tester.pump();
        expect(tester.widget<TextField>(_field).controller!.text, shown);
        expect(
          _canHandOut(tester),
          shown.contains('Acme'),
          reason: 'only a label with something visible lets the address out',
        );
        await _close(tester);
      });
    }

    testWidgets('leading spaces are trimmed before the label is saved', (
      tester,
    ) async {
      final wallet = await _openReceive(tester);
      await tester.enterText(_field, '  Rent');
      await tester.pump();
      expect(_canHandOut(tester), isTrue);
      await tester.tap(find.text('Copy'));
      await tester.pump();
      expect(wallet.writes, [(_addr0, 'Rent')]);
      await _close(tester);
    });
  });

  testWidgets('the keyboard does not learn the names typed as labels', (
    tester,
  ) async {
    await _openReceive(tester);
    expect(
      tester.widget<TextField>(_field).enableIMEPersonalizedLearning,
      isFalse,
    );
    await _close(tester);
  });

  /// The activity under an address shows each payment by its label, the one the address gave
  /// it.
  testWidgets('the activity rows show each payment by its label', (
    tester,
  ) async {
    final wallet = _FakeSuperWallet()..txLabels['ab' * 32] = 'Acme payroll';
    await _openReceive(
      tester,
      superWallet: wallet,
      txStream: Stream.value(
        TxState(
          txs: [_FakeReceivedTx()],
          balance: 0,
          untrustedPendingBalance: 0,
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(
      find.descendant(
        of: find.byType(TxSentOrReceivedTile),
        matching: find.text('Acme payroll'),
      ),
      findsOneWidget,
    );
    await _close(tester);
  });
}
