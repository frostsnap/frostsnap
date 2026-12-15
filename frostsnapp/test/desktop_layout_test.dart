import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/desktop_wallet_view.dart';
import 'package:frostsnap/desktop/status_bar.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

import 'support/fake_home.dart';
import 'support/fakes.dart';
import 'support/rust_lib.dart';

final desktops = TargetPlatformVariant({
  TargetPlatform.macOS,
  TargetPlatform.windows,
  TargetPlatform.linux,
});
final phones = TargetPlatformVariant({
  TargetPlatform.android,
  TargetPlatform.iOS,
});

const desktopWindow = Size(1280, 800);
const phoneScreen = Size(390, 844);

/// The real home screen with two wallets, the first one selected.
Future<void> pumpHome(
  WidgetTester tester,
  Size window, {
  Brightness brightness = Brightness.dark,
  Stream<DisplaySettings>? displaySettings,
}) async {
  tester.view.physicalSize = window;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  final scheme = brightness == Brightness.dark
      ? darkColorScheme()
      : lightColorScheme();
  await tester.pumpWidget(
    fakeHome(
      [
        FakeHomeWallet(
          'Savings',
          backupsUnfinished: true,
          txState: TxState(
            txs: [
              FakeTx('in', delta: 150000, confirmations: 0, untrusted: true),
              FakeTx('out', delta: -20000, outputsMine: [false, true]),
              FakeTx('old', delta: 100000, confirmations: 12),
            ],
            balance: 80000,
            untrustedPendingBalance: 150000,
          ),
        ),
        FakeHomeWallet(
          'Spending',
          txState: const TxState(
            txs: [],
            balance: 0,
            untrustedPendingBalance: 0,
          ),
        ),
      ],
      theme: appTheme(scheme),
      displaySettings: displaySettings,
    ),
  );
  // Let the fake streams land.
  for (var i = 0; i < 3; i++) {
    await tester.pump(Duration.zero);
  }
}

void main() {
  setUpAll(initRustLibForTests);

  testWidgets('desktops show the wallet as a table at 1280x800', (
    tester,
  ) async {
    await pumpHome(tester, desktopWindow);
    expect(find.byType(DesktopWalletView), findsOneWidget);
    expect(find.byType(DesktopStatusBar), findsOneWidget);
    expect(find.text('Savings'), findsWidgets);
    expect(find.byType(TxList), findsNothing);
    expect(find.byType(WalletBottomBar), findsNothing);
  }, variant: desktops);

  testWidgets('phones keep the phone layout at 390x844', (tester) async {
    await pumpHome(tester, phoneScreen);
    expect(find.byType(TxList), findsOneWidget);
    expect(find.byType(WalletBottomBar), findsOneWidget);
    expect(find.byType(DesktopWalletView), findsNothing);
    expect(find.byType(DesktopStatusBar), findsNothing);
  }, variant: phones);

  testWidgets('phones keep the phone layout on a wide screen', (tester) async {
    await pumpHome(tester, desktopWindow);
    expect(find.byType(TxList), findsOneWidget);
    expect(find.byType(DesktopWalletView), findsNothing);
    expect(find.byType(DesktopStatusBar), findsNothing);
  }, variant: phones);

  for (final brightness in Brightness.values) {
    testWidgets(
      'the desktop layout renders in the ${brightness.name} theme',
      (tester) async {
        await pumpHome(tester, desktopWindow, brightness: brightness);
        expect(tester.takeException(), isNull);
        final view = tester.element(find.byType(DesktopWalletView));
        expect(Theme.of(view).brightness, brightness);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.macOS),
    );
  }

  testWidgets(
    'the View menu follows the balance setting',
    (tester) async {
      final display = StreamController<DisplaySettings>();
      addTearDown(display.close);
      await pumpHome(tester, desktopWindow, displaySettings: display.stream);
      Future<String> balanceItem() async {
        await tester.tap(find.text('View'));
        await tester.pumpAndSettle();
        final label = find.text('Show Balance').evaluate().isEmpty
            ? 'Hide Balance'
            : 'Show Balance';
        await tester.sendKeyEvent(LogicalKeyboardKey.escape);
        await tester.pumpAndSettle();
        return label;
      }

      display.add(const DisplaySettings(hideBalance: false));
      await tester.pump();
      expect(await balanceItem(), 'Hide Balance');
      display.add(const DisplaySettings(hideBalance: true));
      await tester.pump();
      expect(await balanceItem(), 'Show Balance');
    },
    variant: TargetPlatformVariant.only(TargetPlatform.linux),
  );
}
