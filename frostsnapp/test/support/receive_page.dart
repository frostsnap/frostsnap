import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_receive.dart';
import 'package:google_fonts/google_fonts.dart';

import 'rust_lib.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// How many times the page cancelled a device protocol.
int protocolCancels = 0;

/// No device is plugged in, so Verify waits on its card and never opens the
/// fullscreen dialog.
class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  DeviceListState deviceListState() =>
      const DeviceListState(devices: [], unlisted: [], stateId: 0);

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => const Stream.empty();

  @override
  Stream<VerifyAddressProtocolState> verifyAddress({
    required KeyId keyId,
    required int addressIndex,
  }) => const Stream.empty();

  @override
  Future<void> cancelProtocol() async => protocolCancels++;
}

class _FakeFrostKey extends _Stub implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => const [];
}

class FakeSuperWallet extends _Stub implements SuperWallet {
  FakeSuperWallet(Iterable<AddressInfo> addresses)
    : addresses = {for (final address in addresses) address.index: address};

  final Map<int, AddressInfo> addresses;

  /// The indices the page marked shared, oldest first.
  final shared = <int>[];

  /// When set, the next mark waits on this until the test completes it.
  Completer<bool>? holdNextMark;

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
  }) {
    shared.add(derivationIndex);
    final hold = holdNextMark;
    holdNextMark = null;
    return hold?.future ?? Future.value(true);
  }
}

class _StubAppCtx extends _Stub implements AppCtx {}

/// Loads the Rust library, the fake coordinator and the app's fonts.
Future<void> setUpReceivePageTests() async {
  GoogleFonts.config.allowRuntimeFetching = false;
  await initRustLibForTests();
  await GoogleFonts.pendingFonts([
    GoogleFonts.notoSansMono(),
    GoogleFonts.notoSansTextTheme(),
  ]);
  coord = _FakeCoordinator();
}

/// Receive address #[index], with the test's address unless [address] says
/// otherwise.
AddressInfo receiveAddress(int index, {String? address}) {
  final info = SuperWallet.testAddressInfo()..index = index;
  if (address != null) {
    info.address = Address.fromString(
      s: address,
      network: BitcoinNetwork.bitcoin,
    )!;
  }
  return info;
}

/// Receive address #25, for switching away from the test's #24.
AddressInfo address25() => receiveAddress(
  25,
  address: 'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr',
);

/// The app's theme with the fonts it bundles, so text wraps at the same width
/// as in the app.
final _appTheme = () {
  final base = ThemeData(useMaterial3: true);
  return base.copyWith(
    textTheme: GoogleFonts.notoSansTextTheme(base.textTheme),
  );
}();

class RecordedClipboard {
  /// Every text the page put on the clipboard, oldest first.
  final texts = <String>[];

  /// Makes every later write fail, like a clipboard the system won't give us.
  bool failing = false;

  /// When set, the next write waits on this until the test completes it.
  Completer<void>? holdNextWrite;
}

RecordedClipboard recordClipboard(WidgetTester tester) {
  final clipboard = RecordedClipboard();
  final messenger = tester.binding.defaultBinaryMessenger;
  messenger.setMockMethodCallHandler(SystemChannels.platform, (call) async {
    if (call.method == 'Clipboard.setData') {
      final hold = clipboard.holdNextWrite;
      clipboard.holdNextWrite = null;
      await hold?.future;
      if (clipboard.failing) throw PlatformException(code: 'unavailable');
      clipboard.texts.add((call.arguments as Map)['text'] as String);
    }
    return null;
  });
  addTearDown(
    () => messenger.setMockMethodCallHandler(SystemChannels.platform, null),
  );
  return clipboard;
}

Future<FakeSuperWallet> pumpReceivePage(
  WidgetTester tester,
  AddressInfo address, {
  List<AddressInfo> others = const [],
}) async {
  final superWallet = FakeSuperWallet([address, ...others]);
  final wallet = Wallet(
    superWallet: superWallet,
    masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
  );
  const noTxs = Stream<TxState>.empty();
  await tester.pumpWidget(
    MaterialApp(
      navigatorKey: rootNavKey,
      theme: _appTheme,
      home: Scaffold(
        body: FrostsnapContext(
          logStream: const Stream.empty(),
          appCtx: _StubAppCtx(),
          child: WalletContext(
            wallet: wallet,
            txStream: noTxs,
            backupStream: const Stream.empty(),
            signingSessionSignals: const Stream.empty(),
            child: ReceivePage(
              wallet: wallet,
              txStream: noTxs,
              address: address,
            ),
          ),
        ),
      ),
    ),
  );
  return superWallet;
}

/// The page's state, for the few tests that drive it directly.
dynamic receivePageState(WidgetTester tester) =>
    tester.state(find.byType(ReceivePage));

/// Lets the "Copied" flash, the pause before Verify and the cross-fade run
/// out. Verify's glowing border never settles, so this pumps a fixed time.
Future<void> letPageMoveOn(WidgetTester tester) async {
  for (var i = 0; i < 3; i++) {
    await tester.pump(const Duration(seconds: 1));
  }
}

const verifyPrompt =
    'Plug in a device to verify the address on a device screen.';

/// Finds the text of Activity's open card. The page builds the open and the
/// collapsed card at once, so this only counts the one on top.
Finder get waitingForTxs =>
    find.text('Waiting for transactions...').hitTestable();

Finder get copyAgain => find.byTooltip('Copy again').hitTestable();

Finder copyAgainIcon(IconData icon) =>
    find.descendant(of: copyAgain, matching: find.byIcon(icon));

/// Taps the Share card's Copy, which says [label], and lets the page move on.
Future<void> copyFromShareCard(
  WidgetTester tester, {
  String label = 'Copy',
}) async {
  // Large text can push the button below the screen.
  await tester.ensureVisible(find.text(label));
  await tester.pump();
  await tester.tap(find.text(label));
  await letPageMoveOn(tester);
}

/// Asks for [amount] on the Share card.
Future<void> addAmount(WidgetTester tester, String amount) async {
  await tester.tap(find.text('Add amount'));
  await tester.pump();
  await tester.enterText(find.byType(TextField), amount);
  await tester.pump();
}

/// Opens the address picker from the chip labelled [chip] and picks the
/// address listed as [pick].
Future<void> pickAddress(
  WidgetTester tester, {
  required String chip,
  required String pick,
}) async {
  await tester.tap(find.text(chip).hitTestable());
  await tester.pumpAndSettle();
  await tester.tap(find.text(pick));
  await tester.pumpAndSettle();
}

/// The number of lines the visible "Share Address" title wraps to.
int shareTitleLines(WidgetTester tester) {
  final title = tester.renderObject<RenderParagraph>(
    find.text('Share Address').hitTestable(),
  );
  final oneLineWidth = title.getMaxIntrinsicWidth(double.infinity);
  final oneLineHeight = title.getMinIntrinsicHeight(oneLineWidth);
  return (title.size.height / oneLineHeight).round();
}

void setScreen(
  WidgetTester tester, {
  required double width,
  double? textScale,
}) {
  tester.view.physicalSize = Size(width, 800);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  if (textScale != null) {
    tester.platformDispatcher.textScaleFactorTestValue = textScale;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
  }
}
