import 'dart:io';

import 'package:flutter/foundation.dart';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/desktop_layout.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/desktop/desktop_wallet_view.dart';
import 'package:frostsnap/desktop/status_bar.dart';
import 'package:frostsnap/desktop/tx_table.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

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
FakeHomeWallet busiestWallet() => FakeHomeWallet(
  'Family savings',
  backupsUnfinished: true,
  strandedCoins: 2,
  unbroadcasted: [
    FakeTx('unsent', delta: -(12 * btc + 34567890), seconds: null),
  ],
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

/// Three wallets in the sidebar, the busiest one selected.
Future<void> pumpHome(WidgetTester tester, Size window) async {
  tester.view.physicalSize = window;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  final quiet = TxState(txs: const [], balance: 0, untrustedPendingBalance: 0);
  await tester.pumpWidget(
    fakeHome([
      busiestWallet(),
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
const _mayShorten = {'ssl://bitcoin-mainnet.blockstream.info:50002'};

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

/// Transaction rows shown in full.
int visibleRows(WidgetTester tester) {
  final list = tester.getRect(
    find.descendant(of: find.byType(TxTable), matching: find.byType(ListView)),
  );
  return tester
      .widgetList(
        find.descendant(
          of: find.byType(TxTable),
          matching: find.byType(InkWell),
        ),
      )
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
        if (!fitsAll(tester)) return false;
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
}
