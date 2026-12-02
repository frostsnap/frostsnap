import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/gestures.dart';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/addresses_table.dart';
import 'package:frostsnap/desktop/coins_table.dart';
import 'package:frostsnap/desktop/desktop_layout.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/desktop/desktop_wallet_view.dart';
import 'package:frostsnap/desktop/status_bar.dart';
import 'package:frostsnap/desktop/tx_table.dart';
import 'package:frostsnap/desktop/wallet_views.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_receive.dart';

import 'support/fake_home.dart';
import 'support/fakes.dart';
import 'support/fonts.dart';
import 'support/native_menu.dart';
import 'support/rust_lib.dart';

final desktops = TargetPlatformVariant({
  TargetPlatform.macOS,
  TargetPlatform.windows,
  TargetPlatform.linux,
});

const btc = 100000000;

/// The busiest screen a wallet shows: both banners, a pending incoming
/// amount, a transaction waiting to broadcast, and amounts up to 99 BTC.
FakeHomeWallet busiestWallet({
  Set<String> refuseFreezing = const {},
  bool backupsUnfinished = true,
}) => FakeHomeWallet(
  'Family savings',
  refuseFreezing: refuseFreezing,
  backupsUnfinished: backupsUnfinished,
  strandedCoins: 2,
  unbroadcasted: [
    FakeTx('unsent', delta: -(12 * btc + 34567890), seconds: null),
  ],
  coins: [
    for (var i = 0; i < 12; i++)
      Coin(
        outpoint: FakeOutPoint('${'ab' * 32}:$i'),
        value: 12 * btc + 34567890 - i,
        address:
            'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr',
        isChange: i.isOdd,
        derivationIndex: 100 + i,
        // Unconfirmed, the longest count, then confirmed.
        confirmationHeight: switch (i) {
          0 => null,
          2 => 285123 - 4,
          _ => 285123 - i * 1000,
        },
        confirmationTime: i == 0 ? null : 1700000000,
        frozen: i == 1,
      ),
  ],
  receiveRows: [
    for (var i = 0; i <= 120; i++)
      AddressRow(
        index: i,
        address:
            'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr',
        isChange: false,
        used: i < 119,
        txCount: i < 119 ? 12 : 0,
        balance: i < 119 ? 12 * btc + 34567890 : 0,
        isNext: i == 120,
      ),
  ],
  changeRows: const [],
  txState: TxState(
    txs: [
      for (var i = 0; i < 12; i++)
        FakeTx(
          'tx$i',
          // Running balances stay two-digit, like the amounts.
          delta: i.isEven ? 12 * btc + 34567890 : -(10 * btc + 12345678),
          // Pending, then up to six-digit counts for the oldest.
          confirmations: i == 0 ? 0 : 123456 ~/ (12 - i),
          outputsMine: i == 2 ? [true, true] : [false, true],
        ),
    ],
    balance: 99 * btc + 99999999,
    untrustedPendingBalance: 1 * btc + 23456789,
  ),
);

/// Three wallets in the sidebar, the busiest one (or [wallet]) selected.
Future<void> pumpHome(
  WidgetTester tester,
  Size window, {
  FakeHomeWallet? wallet,
}) async {
  tester.view.physicalSize = window;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  // A fresh app each time: a dialog left open would swallow the keys.
  await tester.pumpWidget(const SizedBox());
  final quiet = TxState(txs: const [], balance: 0, untrustedPendingBalance: 0);
  await tester.pumpWidget(
    fakeHome([
      wallet ?? busiestWallet(),
      FakeHomeWallet('Spending', txState: quiet),
      FakeHomeWallet('Cold storage', txState: quiet),
    ], theme: appTheme(darkColorScheme())),
  );
  // Let the fake streams land.
  for (var i = 0; i < 3; i++) {
    await tester.pump(Duration.zero);
  }
}

/// The server URL may shorten: it is user-configurable and any length, and
/// the server sheet it opens shows it in full.
///
/// A full address shows where it fits, and shortens where it does not.
const _mayShorten = {
  'ssl://bitcoin-mainnet.blockstream.info:50002',
  'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr',
};

final _layoutErrors = <String>[];

/// Runs [body] with overflow reports kept for [cutOff] rather than failing
/// the test, so a search can try windows that are too small.
Future<T> collectingOverflows<T>(Future<T> Function() body) async {
  final previous = FlutterError.onError;
  FlutterError.onError = (details) =>
      _layoutErrors.add(details.exceptionAsString());
  try {
    return await body();
  } finally {
    FlutterError.onError = previous;
  }
}

/// Everything on screen that is cut off, overflowing or shrunk to fit.
List<String> cutOff(WidgetTester tester) {
  final problems = [..._layoutErrors];
  _layoutErrors.clear();
  for (final text in tester.renderObjectList<RenderParagraph>(
    find.byType(RichText),
  )) {
    final oneLine = !text.softWrap || text.maxLines == 1;
    final needed = text.getMaxIntrinsicWidth(double.infinity);
    final shortened = oneLine && text.size.width + 0.5 < needed;
    if (shortened && !_mayShorten.contains(text.text.toPlainText())) {
      problems.add('cut: "${text.text.toPlainText()}"');
    }
  }
  for (final box in tester.renderObjectList<RenderFittedBox>(
    find.byType(FittedBox),
  )) {
    final child = box.child;
    if (child != null && child.size.width > box.size.width + 0.5) {
      problems.add('shrunk to fit');
    }
  }
  return problems;
}

/// Whether a layout error comes from the wallet sidebar.
bool _inSidebar(FlutterErrorDetails details) {
  for (final node
      in details.informationCollector?.call() ?? const <DiagnosticsNode>[]) {
    final creator = node.value;
    if (creator is DebugCreator) {
      return creator.element.findAncestorWidgetOfExactType<WalletDrawer>() !=
          null;
    }
  }
  return false;
}

/// Rows of the shown table, transactions by default, shown in full.
int visibleRows(WidgetTester tester, [Type table = TxTable]) {
  final rows = find.descendant(
    of: find.byType(table),
    matching: find.byType(ListView),
  );
  final list = tester.getRect(rows);
  return tester
      .widgetList(find.descendant(of: rows, matching: find.byType(InkWell)))
      .map((row) => tester.getRect(find.byWidget(row)))
      .where((row) => row.top >= list.top && row.bottom <= list.bottom + 0.5)
      .length;
}

/// Enough of the history to read it as a table.
const minimumRows = 5;

/// Whether the sidebar shows every destination down to Settings.
bool sidebarFits(WidgetTester tester) {
  final sidebar = tester.getRect(
    find.descendant(
      of: find.byType(WalletDrawer),
      matching: find.byType(ListView),
    ),
  );
  final settings = tester.getRect(
    find.widgetWithText(NavigationDrawerDestination, 'Settings'),
  );
  return settings.bottom <= sidebar.bottom + 0.5;
}

/// The tallest device prompt, "Record key backup", as
/// `device_action_backup.dart` builds it.
Future<void> showTallestPrompt(WidgetTester tester) async {
  final context = tester.element(find.byType(DesktopWalletView));
  final controller = FullscreenActionDialogController<bool>(
    context: context,
    devices: [plugged.id],
    title: 'Record key backup',
    body: (context) {
      final style = Theme.of(context).textTheme.bodyLarge;
      return Card(
        margin: EdgeInsets.zero,
        child: Padding(
          padding: const EdgeInsets.all(16),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            spacing: 8,
            children: [
              Text(
                'The device is displaying the key backup. Write down the:',
                style: style,
              ),
              Text('1. Key number', style: style),
              Text('2. All 25 words in order', style: style),
              const Text(
                'This key backup is secret information. Anyone with access '
                'to 2 of the 3 keys can steal all your bitcoin.',
              ),
            ],
          ),
        ),
      );
    },
    actionButtons: [
      OutlinedButton(onPressed: () {}, child: const Text('Cancel')),
      const DeviceActionHint(label: 'Write down backup', icon: Icons.edit_note),
    ],
  );
  addTearDown(controller.dispose);
  await tester.pumpAndSettle();
}

/// Whether the open device prompt shows in full, with nothing to scroll to.
bool promptFits(WidgetTester tester) => tester
    .stateList<ScrollableState>(
      find.descendant(of: find.byType(Card), matching: find.byType(Scrollable)),
    )
    .every((scrollable) => scrollable.position.maxScrollExtent == 0);

/// Switches the view with its key, as the user would.
Future<void> press(WidgetTester tester, LogicalKeyboardKey digit) async {
  final modifier = defaultTargetPlatform == TargetPlatform.macOS
      ? LogicalKeyboardKey.metaLeft
      : LogicalKeyboardKey.controlLeft;
  await tester.sendKeyDownEvent(modifier);
  await tester.sendKeyEvent(digit);
  await tester.sendKeyUpEvent(modifier);
  await settle(tester);
}

/// The clipboard, as the app last wrote it, or a refusal when [works] is off.
class FakeClipboard {
  String? text;
  bool works = true;

  FakeClipboard(WidgetTester tester) {
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') {
          if (!works) throw PlatformException(code: 'clipboard');
          text = (call.arguments as Map)['text'] as String?;
        }
        return null;
      },
    );
  }
}

/// A view's table subscribes to the wallet's stream when it appears; let
/// the replayed state land.
Future<void> settle(WidgetTester tester) async {
  await tester.pump();
  for (var i = 0; i < 2; i++) {
    await tester.pump(Duration.zero);
  }
}

/// Every wallet view shows in full, each with enough rows.
Future<bool> everyViewFits(WidgetTester tester) async {
  if (!fitsAll(tester)) return false;
  for (final (digit, table) in [
    (LogicalKeyboardKey.digit2, CoinsTable),
    (LogicalKeyboardKey.digit3, AddressesTable),
  ]) {
    await press(tester, digit);
    if (cutOff(tester).isNotEmpty || visibleRows(tester, table) < minimumRows) {
      return false;
    }
  }
  await press(tester, LogicalKeyboardKey.digit1);
  return true;
}

/// The whole desktop window shows in full.
bool fitsAll(WidgetTester tester) =>
    cutOff(tester).isEmpty &&
    visibleRows(tester) >= minimumRows &&
    sidebarFits(tester);

/// The smallest window, in steps of [step], at which [fits] holds, assuming
/// it holds at [high] and that bigger never hurts.
Future<double> smallest(
  double low,
  double high,
  Future<bool> Function(double) fits, {
  double step = 1,
}) async {
  while (high - low > step) {
    final mid = ((low + high) / 2).roundToDouble();
    if (await fits(mid)) {
      high = mid;
    } else {
      low = mid;
    }
  }
  return high;
}

void main() {
  setUpAll(initRustLibForTests);

  testWidgets('the minimum is the smallest window that shows everything', (
    tester,
  ) async {
    await loadAppFonts(tester);
    // Measures what the layout itself needs, so without the scrolling that
    // takes over below the minimum.
    DesktopMinWindow.enabled = false;
    addTearDown(() => DesktopMinWindow.enabled = true);
    final width = await smallest(
      600,
      1600,
      (w) => collectingOverflows(() async {
        await pumpHome(tester, Size(w, 1200));
        return cutOff(tester).isEmpty;
      }),
    );
    final height = await smallest(
      300,
      1200,
      (h) => collectingOverflows(() async {
        await pumpHome(tester, Size(width, h));
        if (!await everyViewFits(tester)) return false;
        await showTallestPrompt(tester);
        return cutOff(tester).isEmpty && promptFits(tester);
      }),
    );
    debugPrint('$debugDefaultTargetPlatformOverride needs ${width}x$height');

    // The minimum covers every desktop platform, with a little to spare.
    expect(desktopMinWindowSize.width, inInclusiveRange(width, width + 20));
    expect(desktopMinWindowSize.height, greaterThanOrEqualTo(height));
  }, variant: desktops);

  testWidgets('nothing overflows at exactly the minimum size', (tester) async {
    await loadAppFonts(tester);
    final (problems, rows, sidebar) = await collectingOverflows(() async {
      await pumpHome(tester, desktopMinWindowSize);
      final window = cutOff(tester);
      final rows = visibleRows(tester);
      final sidebar = sidebarFits(tester);
      await showTallestPrompt(tester);
      return (
        [
          ...window,
          ...cutOff(tester),
          if (!promptFits(tester)) 'the prompt scrolls',
        ],
        rows,
        sidebar,
      );
    });
    expect(problems, isEmpty);
    expect(rows, greaterThanOrEqualTo(minimumRows));
    expect(sidebar, isTrue);
  }, variant: desktops);

  testWidgets(
    'the desktop layout is chosen at the minimum size on macOS, Windows and Linux',
    (tester) async {
      // Below the minimum too, in case a window manager ignores it.
      for (final window in [desktopMinWindowSize, const Size(800, 600)]) {
        // An 800 px window may overflow; only the layout matters here.
        await collectingOverflows(() => pumpHome(tester, window));
        _layoutErrors.clear();
        expect(find.byType(DesktopWalletView), findsOneWidget);
        expect(find.byType(DesktopStatusBar), findsOneWidget);
        expect(find.byType(TxList), findsNothing);
        expect(find.byType(WalletBottomBar), findsNothing);
      }
    },
    variant: desktops,
  );

  testWidgets('a window below the minimum scrolls rather than cuts off', (
    tester,
  ) async {
    await loadAppFonts(tester);
    const window = Size(800, 400);
    final problems = await collectingOverflows(() async {
      await pumpHome(tester, window);
      return cutOff(tester);
    });
    expect(problems, isEmpty);

    // Laid out at the minimum, with the rest a scroll away.
    expect(
      tester.getSize(find.byType(DesktopFrame)).height,
      lessThanOrEqualTo(desktopMinWindowSize.height),
    );
    expect(
      tester.getBottomRight(find.byType(DesktopFrame)),
      Offset(desktopMinWindowSize.width, desktopMinWindowSize.height),
    );
    final outer = tester.state<ScrollableState>(find.byType(Scrollable).first);
    expect(outer.position.maxScrollExtent, desktopMinWindowSize.height - 400);
    outer.position.jumpTo(outer.position.maxScrollExtent);
    await tester.pump();
    expect(
      tester.getRect(find.byType(DesktopStatusBar)).bottom,
      moreOrLessEquals(window.height),
    );
  }, variant: desktops);

  testWidgets(
    'below the minimum, dialogs lay out against the real window',
    (tester) async {
      await loadAppFonts(tester);
      const window = Size(800, 400);
      await pumpHome(tester, window);
      final across = tester.state<ScrollableState>(
        find
            .byWidgetPredicate(
              (w) => w is Scrollable && w.axisDirection == AxisDirection.right,
            )
            .first,
      );
      across.position.jumpTo(across.position.maxScrollExtent);
      await tester.pump();

      showDialog<void>(
        context: tester.element(find.byType(DesktopWalletView)),
        builder: (_) => const Dialog(child: SizedBox(width: 400, height: 200)),
      );
      await tester.pumpAndSettle();
      expect(
        tester.getCenter(find.byType(Dialog)),
        Offset(window.width / 2, window.height / 2),
      );
    },
    variant: desktops,
  );

  testWidgets('below the minimum, a tall device prompt scrolls', (
    tester,
  ) async {
    await loadAppFonts(tester);
    const window = Size(800, 400);
    final problems = await collectingOverflows(() async {
      await pumpHome(tester, window);
      await showTallestPrompt(tester);
      return [..._layoutErrors];
    });
    _layoutErrors.clear();
    expect(problems, isEmpty);

    // Its buttons are a scroll away, inside the window.
    final cancel = find.widgetWithText(OutlinedButton, 'Cancel');
    await tester.ensureVisible(cancel);
    await tester.pumpAndSettle();
    final shown = tester.getRect(cancel);
    expect(shown.top, greaterThanOrEqualTo(0));
    expect(shown.bottom, lessThanOrEqualTo(window.height));
  }, variant: desktops);

  testWidgets(
    'below the minimum, Tab scrolls the focused control into view',
    (tester) async {
      await loadAppFonts(tester);
      const window = Size(800, 400);
      await pumpHome(tester, window);
      final more = find.byTooltip('More actions');
      // Past the window's right edge until something scrolls it in.
      expect(tester.getRect(more).left, greaterThan(window.width));

      bool onMore() =>
          FocusManager.instance.primaryFocus?.context
              ?.findAncestorWidgetOfExactType<IconButton>()
              ?.tooltip ==
          'More actions';
      for (var i = 0; i < 60 && !onMore(); i++) {
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.pumpAndSettle();
      }
      expect(onMore(), isTrue);
      final shown = tester.getRect(more);
      expect(shown.left, greaterThanOrEqualTo(0));
      expect(shown.right, lessThanOrEqualTo(window.width));
      expect(shown.bottom, lessThanOrEqualTo(window.height));
    },
    variant: desktops,
  );

  testWidgets(
    'large text in the smallest window scrolls the page, not the table '
    'away',
    (tester) async {
      await loadAppFonts(tester);
      tester.platformDispatcher.textScaleFactorTestValue = 2.5;
      addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
      // Text that shortens is allowed here: only overflows count, and only
      // in the wallet's page. The sidebar is the phone's drawer, unchanged.
      final overflows = <String>[];
      final previous = FlutterError.onError;
      FlutterError.onError = (details) {
        if (!_inSidebar(details)) overflows.add(details.exceptionAsString());
      };
      try {
        await pumpHome(tester, desktopMinWindowSize);
      } finally {
        FlutterError.onError = previous;
      }
      expect(overflows, isEmpty);

      // The table keeps room for its headings and a few rows...
      expect(
        tester.getSize(find.byType(TxTable)).height,
        greaterThanOrEqualTo(3 * 40 * 2.5),
      );
      // ...and scrolling the page brings all of it into view.
      final page = tester.state<ScrollableState>(
        find
            .descendant(
              of: find.byType(DesktopWalletView),
              matching: find.byType(Scrollable),
            )
            .first,
      );
      page.position.jumpTo(page.position.maxScrollExtent);
      await tester.pump();
      expect(
        tester.getRect(find.byType(TxTable)).bottom,
        lessThanOrEqualTo(
          tester.getRect(find.byType(DesktopWalletView)).bottom + 0.5,
        ),
      );
    },
    variant: desktops,
  );

  testWidgets(
    'the View menu greys out the view on screen',
    (tester) async {
      final menu = NativeMenu(tester);
      await pumpHome(tester, desktopDefaultWindowSize);
      bool enabled(String label) => menu.item(label)!['enabled'] as bool;
      expect(enabled('Transactions'), isFalse);
      expect(enabled('Coins'), isTrue);

      await menu.select(tester, 'Coins');
      await tester.pump();
      expect(enabled('Coins'), isFalse);
      expect(enabled('Transactions'), isTrue);
      expect(enabled('Addresses'), isTrue);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  test('native windows open at the default size and keep the minimum', () {
    final min = desktopMinWindowSize;
    final open = desktopDefaultWindowSize;
    String read(String path) => File(path).readAsStringSync();
    void has(String path, String code) =>
        expect(read(path), contains(code), reason: path);

    has(
      'macos/Runner/MainFlutterWindow.swift',
      'setContentSize(NSSize(width: ${open.width.toInt()}, height: ${open.height.toInt()}))',
    );
    has(
      'macos/Runner/MainFlutterWindow.swift',
      'contentMinSize = NSSize(width: ${min.width.toInt()}, height: ${min.height.toInt()})',
    );
    has(
      'macos/Runner/Base.lproj/MainMenu.xib',
      'key="contentRect" x="335" y="390" width="${open.width.toInt()}" height="${open.height.toInt()}"',
    );
    has(
      'windows/runner/main.cpp',
      'Win32Window::Size size(${open.width.toInt()}, ${open.height.toInt()});',
    );
    has(
      'windows/runner/main.cpp',
      'window.SetMinimumSize(Win32Window::Size(${min.width.toInt()}, ${min.height.toInt()}));',
    );
    has(
      'linux/runner/my_application.cc',
      'gtk_window_set_default_size(window, ${open.width.toInt()}, ${open.height.toInt()});',
    );
    has(
      'linux/runner/my_application.cc',
      'gtk_widget_set_size_request(GTK_WIDGET(view), ${min.width.toInt()}, ${min.height.toInt()});',
    );
  });

  WalletView stripView(WidgetTester tester) => tester
      .widget<SegmentedButton<WalletView>>(
        find.byType(SegmentedButton<WalletView>),
      )
      .selected
      .single;

  testWidgets('⌘2 and ⌘3 switch the wallet view, and the strip agrees', (
    tester,
  ) async {
    await loadAppFonts(tester);
    await pumpHome(tester, desktopDefaultWindowSize);
    expect(stripView(tester), WalletView.transactions);

    await press(tester, LogicalKeyboardKey.digit2);
    expect(find.byType(CoinsTable), findsOneWidget);
    expect(stripView(tester), WalletView.coins);

    await press(tester, LogicalKeyboardKey.digit3);
    expect(find.byType(AddressesTable), findsOneWidget);
    expect(stripView(tester), WalletView.addresses);

    await tester.tap(
      find.descendant(
        of: find.byType(SegmentedButton<WalletView>),
        matching: find.text('Transactions'),
      ),
    );
    await settle(tester);
    expect(find.byType(TxTable), findsOneWidget);
    expect(stripView(tester), WalletView.transactions);
  }, variant: desktops);

  testWidgets('every wallet view fits at the minimum size', (tester) async {
    await loadAppFonts(tester);
    for (final (digit, table) in [
      (LogicalKeyboardKey.digit2, CoinsTable),
      (LogicalKeyboardKey.digit3, AddressesTable),
    ]) {
      final (problems, rows) = await collectingOverflows(() async {
        await pumpHome(tester, desktopMinWindowSize);
        await press(tester, digit);
        return (cutOff(tester), visibleRows(tester, table));
      });
      expect(problems, isEmpty, reason: '$table');
      expect(rows, greaterThanOrEqualTo(minimumRows), reason: '$table');
    }
  }, variant: desktops);

  testWidgets(
    'freezing several reports the ones that failed',
    (tester) async {
      await loadAppFonts(tester);
      final wallet = busiestWallet(refuseFreezing: {'${'ab' * 32}:3'});
      tester.view.physicalSize = desktopDefaultWindowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        fakeHome([wallet], theme: appTheme(darkColorScheme())),
      );
      await settle(tester);
      await press(tester, LogicalKeyboardKey.digit2);

      final modifier = defaultTargetPlatform == TargetPlatform.macOS
          ? LogicalKeyboardKey.metaLeft
          : LogicalKeyboardKey.controlLeft;
      await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:2')));
      await tester.sendKeyDownEvent(modifier);
      await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:3')));
      await tester.sendKeyUpEvent(modifier);
      await tester.pump();
      await tester.tap(find.text('Freeze selected'));
      await tester.pump();

      expect(wallet.frozenCalls, ['${'ab' * 32}:2 frozen: true']);
      expect(
        find.textContaining('Freezing 1 of 2 coins failed.'),
        findsOneWidget,
      );
      // The table shows what the wallet says, not what was asked: the coin
      // it froze shows frozen, and the one it refused does not.
      Finder frozenIn(int vout) => find.descendant(
        of: find.byKey(ValueKey('coin ${'ab' * 32}:$vout')),
        matching: find.text('Frozen'),
      );
      expect(frozenIn(2), findsOneWidget);
      expect(frozenIn(3), findsNothing);
      await tester.pump(const Duration(seconds: 5));
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'Select All picks every coin straight after ⌘2, and after a freeze',
    (tester) async {
      await loadAppFonts(tester);
      final menu = NativeMenu(tester);
      final wallet = busiestWallet();
      await pumpHome(tester, desktopDefaultWindowSize, wallet: wallet);
      await press(tester, LogicalKeyboardKey.digit2);
      Set<String> chosen() =>
          tester.state<CoinsTableState>(find.byType(CoinsTable)).selection;

      // Nothing clicked yet: the Edit menu and the key both reach the table.
      await menu.select(tester, 'Select All');
      expect(chosen(), hasLength(12));
      await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:2')));
      await tester.pump();
      expect(chosen(), hasLength(1));
      await press(tester, LogicalKeyboardKey.keyA);
      expect(chosen(), hasLength(12));

      // Freezing relabels the button that had the keyboard.
      await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:2')));
      await tester.pump();
      await tester.tap(find.text('Freeze selected'));
      await settle(tester);
      expect(find.text('Freeze selected'), findsNothing);
      await press(tester, LogicalKeyboardKey.keyA);
      expect(chosen(), hasLength(12));
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'picking a frozen and an unfrozen coin keeps the minimum size',
    (tester) async {
      await loadAppFonts(tester);
      final (problems, rows) = await collectingOverflows(() async {
        await pumpHome(tester, desktopMinWindowSize);
        await press(tester, LogicalKeyboardKey.digit2);
        await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:1')));
        await tester.pump();
        final modifier = defaultTargetPlatform == TargetPlatform.macOS
            ? LogicalKeyboardKey.metaLeft
            : LogicalKeyboardKey.controlLeft;
        await tester.sendKeyDownEvent(modifier);
        await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:2')));
        await tester.sendKeyUpEvent(modifier);
        await tester.pump();
        return (cutOff(tester), visibleRows(tester, CoinsTable));
      });
      expect(problems, isEmpty);
      expect(rows, greaterThanOrEqualTo(minimumRows));
    },
    variant: desktops,
  );

  testWidgets(
    'Spend selected says so when a send is still unfinished',
    (tester) async {
      await loadAppFonts(tester);
      await pumpHome(tester, desktopDefaultWindowSize);
      await press(tester, LogicalKeyboardKey.digit2);
      await tester.tap(find.byKey(ValueKey('coin ${'ab' * 32}:2')));
      await tester.pump();
      await tester.tap(find.text('Spend selected'));
      await settle(tester);

      expect(find.text('Finish the send you started'), findsOneWidget);
      await tester.tap(find.text('Not now'));
      await tester.pumpAndSettle();
      expect(find.text('Finish the send you started'), findsNothing);
      expect(find.text('Transaction Details'), findsNothing);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'copying a receive address hands it out, like Receive does',
    (tester) async {
      await loadAppFonts(tester);
      final clipboard = FakeClipboard(tester);
      final wallet = busiestWallet();
      tester.view.physicalSize = desktopDefaultWindowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        fakeHome([wallet], theme: appTheme(darkColorScheme())),
      );
      await settle(tester);
      await press(tester, LogicalKeyboardKey.digit3);

      // The last row is the next address.
      await tester.dragUntilVisible(
        find.text('120'),
        find.byType(ListView).last,
        const Offset(0, -400),
      );
      await tester.tap(find.text('120'), buttons: kSecondaryButton);
      await tester.pumpAndSettle();
      expect(find.text('121'), findsNothing);
      await tester.tap(find.text('Copy address'));
      await settle(tester);

      await tester.tap(find.text('Later'));
      await settle(tester);
      expect(clipboard.text, isNotNull);
      expect(wallet.shared, [120]);

      // The wallet's update re-reads the table, so Next moves on. The fake
      // wallet derives only #24, so no Receive sheet covers the table.
      await tester.dragUntilVisible(
        find.text('121'),
        find.byType(ListView).last,
        const Offset(0, -400),
      );
      final next = find.ancestor(
        of: find.text('Next'),
        matching: find.byType(InkWell),
      );
      expect(
        find.descendant(of: next, matching: find.text('121')),
        findsOneWidget,
      );
      await tester.pump(const Duration(seconds: 3));
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'copying a receive address asks about the backup, then checks it on a device',
    (tester) async {
      await loadAppFonts(tester);
      final clipboard = FakeClipboard(tester);
      final wallet = busiestWallet();
      tester.view.physicalSize = desktopDefaultWindowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        fakeHome([wallet], theme: appTheme(darkColorScheme())),
      );
      await settle(tester);
      await press(tester, LogicalKeyboardKey.digit3);
      await tester.dragUntilVisible(
        find.text('24'),
        find.byType(ListView).last,
        const Offset(0, -200),
      );
      await tester.tap(find.text('24'), buttons: kSecondaryButton);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Copy address'));
      await settle(tester);

      // As in Receive, the unfinished backup comes up before anything is
      // handed out.
      expect(find.text('Secure your wallet'), findsOneWidget);
      expect(clipboard.text, isNull);
      expect(wallet.shared, isEmpty);
      await tester.tap(find.text('Later'));
      await settle(tester);
      expect(clipboard.text, isNotNull);
      expect(wallet.shared, [24]);

      // Then, as after Copy in Receive, the device checks it, in a prompt
      // over everything else.
      await tester.pump(const Duration(seconds: 1));
      expect(wallet.verified, [24]);
      expect(find.text('Verify address on device'), findsOneWidget);
      expect(
        ModalRoute.of(tester.element(find.byType(ReceivePage)))!.isCurrent,
        isFalse,
      );
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'a copy that fails hands nothing out',
    (tester) async {
      await loadAppFonts(tester);
      FakeClipboard(tester).works = false;
      final wallet = busiestWallet(backupsUnfinished: false);
      tester.view.physicalSize = desktopDefaultWindowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        fakeHome([wallet], theme: appTheme(darkColorScheme())),
      );
      await settle(tester);
      await press(tester, LogicalKeyboardKey.digit3);
      await tester.dragUntilVisible(
        find.text('24'),
        find.byType(ListView).last,
        const Offset(0, -200),
      );
      await tester.ensureVisible(find.text('24'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('24'), buttons: kSecondaryButton);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Copy address'));
      await settle(tester);
      expect(wallet.shared, isEmpty);
      expect(find.byType(ReceivePage), findsNothing);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'Verify on device opens Receive and asks the device for that address',
    (tester) async {
      await loadAppFonts(tester);
      final wallet = busiestWallet();
      tester.view.physicalSize = desktopDefaultWindowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        fakeHome([wallet], theme: appTheme(darkColorScheme())),
      );
      await settle(tester);
      await press(tester, LogicalKeyboardKey.digit3);

      await tester.dragUntilVisible(
        find.text('24'),
        find.byType(ListView).last,
        const Offset(0, -200),
      );
      await tester.tap(find.text('24'), buttons: kSecondaryButton);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Verify on device'));
      await settle(tester);
      expect(find.text('Secure your wallet'), findsOneWidget);
      expect(find.byType(ReceivePage), findsNothing);
      await tester.tap(find.text('Later'));
      await settle(tester);
      await tester.pump(const Duration(seconds: 1));

      expect(find.byType(ReceivePage), findsOneWidget);
      expect(wallet.verified, [24]);
      // The device prompt sits over the Receive sheet, which waits under it.
      expect(find.text('Verify address on device'), findsOneWidget);
      expect(
        ModalRoute.of(tester.element(find.byType(ReceivePage)))!.isCurrent,
        isFalse,
      );
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets(
    'a signing session starting or ending re-reads the addresses',
    (tester) async {
      await loadAppFonts(tester);
      final wallet = busiestWallet();
      tester.view.physicalSize = desktopDefaultWindowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        fakeHome([wallet], theme: appTheme(darkColorScheme())),
      );
      await settle(tester);
      await press(tester, LogicalKeyboardKey.digit3);
      final reads = wallet.addressReads;

      // A signature arriving holds no new change address.
      wallet.signingSignals.add(null);
      await settle(tester);
      expect(wallet.addressReads, reads);

      // A new session does: which change address is next depends on it.
      wallet.unbroadcasted.add(FakeTx('another', delta: -5, seconds: null));
      wallet.signingSignals.add(null);
      await settle(tester);
      expect(wallet.addressReads, reads + 1);

      // The same sessions listed in another order hold the same addresses.
      final reordered = wallet.unbroadcasted.reversed.toList();
      wallet.unbroadcasted
        ..clear()
        ..addAll(reordered);
      wallet.signingSignals.add(null);
      await settle(tester);
      expect(wallet.addressReads, reads + 1);

      // A wallet update reads them once, however the signals replay.
      await wallet.superWallet.markAddressShared(
        masterAppkey: wallet.masterAppkey,
        derivationIndex: 500,
      );
      await settle(tester);
      expect(wallet.addressReads, reads + 2);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets('the wallet menu\'s Coins entry opens the Coins tab', (
    tester,
  ) async {
    await loadAppFonts(tester);
    await pumpHome(tester, desktopDefaultWindowSize);
    await tester.tap(find.byTooltip('More actions'));
    await tester.pumpAndSettle();
    await tester.tap(find.textContaining('Coins ('));
    await settle(tester);
    await tester.pumpAndSettle();

    expect(find.byType(CoinsTable), findsOneWidget);
    expect(stripView(tester), WalletView.coins);
    expect(find.textContaining('Coins ('), findsNothing, reason: 'menu shut');
  }, variant: desktops);
}
