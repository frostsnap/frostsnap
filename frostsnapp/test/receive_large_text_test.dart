import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_receive.dart';

import 'support/large_text.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

class _FakeScript extends _Stub implements ScriptBuf {}

class _FakeAddress extends _Stub implements Address {
  @override
  String toString() =>
      'bc1pp7w6kxnj7lzgm29pmuhezwl0vjdlcrthqukll5gn9xuqfq5n673smy4m63';

  @override
  ScriptBuf spk() => _FakeScript();
}

class _FakeAddressInfo extends _Stub implements AddressInfo {
  _FakeAddressInfo(this.index);

  @override
  final int index;

  @override
  Address get address => _FakeAddress();

  @override
  bool get external => true;

  @override
  bool get used => false;

  @override
  bool get revealed => true;
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  _FakeSuperWallet(this.address);

  final AddressInfo address;

  @override
  AddressInfo? getAddressInfo({
    required MasterAppkey masterAppkey,
    required int index,
  }) => index == address.index ? address : null;

  @override
  List<AddressInfo> addressesState({required MasterAppkey masterAppkey}) => [
    address,
  ];
}

class _FakeFrostKey extends _Stub implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => const [];
}

/// No device is plugged in, so Verify waits on its card.
class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  DeviceListState deviceListState() =>
      const DeviceListState(devices: [], unlisted: [], stateId: 0);

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => const Stream.empty();

  @override
  Future<void> cancelProtocol() async {}
}

class _FakeAppCtx extends _Stub implements AppCtx {}

/// The header's padding after the address button, as `buildShareCard` sets it.
const _headerEndPadding = 8.0;

/// Opens the receive page on address #[index] the way the wallet does.
Future<void> _openReceive(WidgetTester tester, int index) async {
  coord = _FakeCoordinator();
  final address = _FakeAddressInfo(index);
  final wallet = Wallet(
    superWallet: _FakeSuperWallet(address),
    masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
  );
  await tester.pumpWidget(
    FrostsnapContext(
      logStream: const Stream.empty(),
      appCtx: _FakeAppCtx(),
      child: SettingsContext(
        settings: StillSettings(),
        child: MaterialApp(
          theme: appTheme(),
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
                    builder: (_, scrollController) =>
                        WalletContext.of(context)!.wrap(
                          ReceivePage(
                            scrollController: scrollController,
                            wallet: wallet,
                            txStream: const Stream.empty(),
                            address: address,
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
    ),
  );
  await tester.tap(find.text('open'));
  await tester.pumpAndSettle();
}

void main() {
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  // A phone, a small window that shows the page as a dialog, and a desktop.
  for (final width in [...phoneWidths, 412.0, 600.0, 1280.0]) {
    for (final textScale in [1.0, ...largeTextScales]) {
      for (final index in [24, 1234]) {
        testWidgets('the Share Address header of #$index shows whole at '
            '${width.round()} px and ${textScale}x text', (tester) async {
          setScreen(tester, width: width, textScale: textScale);
          await loadAppFonts(tester);
          await _openReceive(tester, index);

          expect(tester.takeException(), isNull, reason: 'nothing overflows');
          final header = find
              .ancestor(
                of: find.text('Share Address').hitTestable(),
                matching: find.byType(ListTile),
              )
              .first;
          expectWholeText(
            tester,
            find.descendant(of: header, matching: paragraphOf('Share Address')),
            within: header,
            wholeWords: wordsFitAt(textScale),
            textScale: textScale,
          );
          expectWholeText(
            tester,
            find.descendant(
              of: header,
              matching: paragraphOf('Address #$index'),
            ),
            within: header,
            wholeWords: wordsFitAt(textScale),
            textScale: textScale,
          );

          final picker = find.descendant(
            of: header,
            matching: find.bySubtype<ButtonStyleButton>(),
          );
          expect(
            tester.getSize(picker).height,
            greaterThanOrEqualTo(kMinInteractiveDimension),
            reason: 'the address button keeps its tap target',
          );
          if (textScale == 1) {
            expectBeside(
              tester,
              paragraphOf('Share Address'),
              find.descendant(
                of: header,
                matching: paragraphOf('Address #$index'),
              ),
            );
            expect(tester.getSize(header).height, 56);
            expect(
              tester.getRect(picker).right,
              tester.getRect(header).right - _headerEndPadding,
              reason: 'the address button sits at the end of the header',
            );
          }
          await tester.ensureVisible(picker);
          await tester.tap(picker);
          await tester.pumpAndSettle();
          expect(
            find.text('Receive Addresses'),
            findsOneWidget,
            reason: 'the address button opens the picker',
          );
        });
      }
    }
  }
}
