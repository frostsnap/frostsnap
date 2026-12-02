import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_action.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/main.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:google_fonts/google_fonts.dart';

/// WCAG contrast ratio between two opaque colours.
double contrast(Color a, Color b) {
  final la = a.computeLuminance(), lb = b.computeLuminance();
  final (hi, lo) = la > lb ? (la, lb) : (lb, la);
  return (hi + 0.05) / (lo + 0.05);
}

/// Settings whose display settings the test sends, with nothing stored yet.
class _DisplaySettings implements Settings {
  final Stream<DisplaySettings> display;

  _DisplaySettings(this.display);

  @override
  Stream<DisplaySettings> subDisplaySettings() => display;

  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Appearance? appearance() => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test('light and dark schemes come from the seed', () {
    final light = lightColorScheme();
    final dark = darkColorScheme();

    expect(light.brightness, Brightness.light);
    expect(dark.brightness, Brightness.dark);
    expect(
      light,
      ColorScheme.fromSeed(seedColor: seedColor, brightness: Brightness.light),
    );
    expect(
      dark,
      ColorScheme.fromSeed(seedColor: seedColor, brightness: Brightness.dark),
    );
  });

  test('theme mode follows the appearance setting', () {
    expect(themeModeFor(null, isDesktop: true), ThemeMode.system);
    expect(themeModeFor(null, isDesktop: false), ThemeMode.dark);
    expect(themeModeFor(Appearance.light, isDesktop: false), ThemeMode.light);
    expect(themeModeFor(Appearance.light, isDesktop: true), ThemeMode.light);
    expect(themeModeFor(Appearance.dark, isDesktop: true), ThemeMode.dark);
    expect(themeModeFor(Appearance.system, isDesktop: false), ThemeMode.system);
  });

  test('accents keep their dark-theme colour and are legible on light', () {
    final dark = ThemeData(colorScheme: darkColorScheme());
    final light = ThemeData(colorScheme: lightColorScheme());

    for (final accent in [
      cautionColor,
      Colors.orange,
      Colors.green,
      Colors.redAccent,
    ]) {
      expect(legibleAccent(dark, accent), accent);
      expect(
        contrast(legibleAccent(light, accent), light.colorScheme.surface),
        greaterThanOrEqualTo(4.5),
        reason: '$accent on the light surface',
      );
    }
  });

  testWidgets('device prompts keep their dark look in the light theme', (
    tester,
  ) async {
    late ThemeData inside;
    await tester.pumpWidget(
      MaterialApp(
        theme: ThemeData(colorScheme: lightColorScheme()),
        home: DevicePromptTheme(
          child: Builder(
            builder: (context) {
              inside = Theme.of(context);
              return const SizedBox();
            },
          ),
        ),
      ),
    );
    expect(inside.brightness, Brightness.dark);
    expect(inside.colorScheme, darkColorScheme());
    expect(
      contrast(inside.textTheme.bodyLarge!.color!, Colors.black),
      greaterThanOrEqualTo(4.5),
    );
  });

  testWidgets(
    'the app follows the appearance setting as it changes',
    (tester) async {
      // The app waits for its fonts before it builds anything.
      GoogleFonts.config.allowRuntimeFetching = false;
      await tester.runAsync(
        () => GoogleFonts.pendingFonts([
          GoogleFonts.notoSansMono(),
          GoogleFonts.notoSansTextTheme(),
        ]),
      );
      final display = StreamController<DisplaySettings>();
      addTearDown(display.close);
      await tester.pumpWidget(
        SettingsContext(
          settings: _DisplaySettings(display.stream),
          child: const MyApp(startupError: 'shown under the theme'),
        ),
      );
      await tester.pump();

      Brightness shown() =>
          Theme.of(tester.element(find.byType(StartupErrorWidget))).brightness;
      Future<void> pick(Appearance appearance) async {
        display.add(
          DisplaySettings(hideBalance: false, appearance: appearance),
        );
        await tester.pump(Duration.zero);
        await tester.pumpAndSettle();
      }

      // Nothing picked yet: phones keep the dark theme.
      expect(shown(), Brightness.dark);
      await pick(Appearance.light);
      expect(shown(), Brightness.light);
      await pick(Appearance.dark);
      expect(shown(), Brightness.dark);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );

  testWidgets('the nonce limit button reads on a light surface', (
    tester,
  ) async {
    await tester.pumpWidget(
      MaterialApp(
        theme: ThemeData(colorScheme: lightColorScheme()),
        home: const Scaffold(
          body: NonceLimitWarning(
            action: NonceLimitedAction.send,
            maxInputs: 8,
            spendable: 1000,
            total: 2000,
          ),
        ),
      ),
    );
    final context = tester.element(find.byType(NonceLimitWarning));
    final icon = tester.widget<Icon>(find.byIcon(Icons.warning_amber_rounded));
    expect(
      contrast(
        icon.color ?? IconTheme.of(context).color!,
        tintSurfaceContainer(context, tint: cautionColor),
      ),
      greaterThanOrEqualTo(4.5),
    );
  });

  test('light accents clear 4.5:1 on every surface they are drawn on', () {
    final light = ThemeData(colorScheme: lightColorScheme());
    final scheme = light.colorScheme;
    final backgrounds = {
      'surface': scheme.surface,
      'surfaceContainer': scheme.surfaceContainer,
      'surfaceContainerHigh': scheme.surfaceContainerHigh,
      'surfaceContainerHighest': scheme.surfaceContainerHighest,
      'caution-tinted container': ElevationOverlay.applySurfaceTint(
        scheme.surfaceContainer,
        cautionColor,
        3.0,
      ),
    };
    for (final accent in [
      cautionColor,
      Colors.orange,
      Colors.green,
      Colors.redAccent,
    ]) {
      for (final MapEntry(key: name, value: background)
          in backgrounds.entries) {
        expect(
          contrast(legibleAccent(light, accent), background),
          greaterThanOrEqualTo(4.5),
          reason: '$accent on $name',
        );
      }
    }
  });

  testWidgets('device dialog headers and footers read on a light surface', (
    tester,
  ) async {
    await tester.pumpWidget(
      MaterialApp(
        theme: ThemeData(colorScheme: lightColorScheme()),
        home: const Material(
          child: Column(
            children: [
              DialogHeader(child: Text('header')),
              DialogFooter(child: Text('footer')),
            ],
          ),
        ),
      ),
    );
    final surface = lightColorScheme().surfaceContainer;
    for (final text in ['header', 'footer']) {
      final color = tester
          .renderObject<RenderParagraph>(find.text(text))
          .text
          .style
          ?.color;
      expect(color, isNotNull, reason: text);
      expect(
        contrast(color!, surface),
        greaterThanOrEqualTo(4.5),
        reason: text,
      );
    }
  });

  for (final (where, window) in [
    ('dialog on a desktop', const Size(1280, 800)),
    ('bottom sheet on a phone', const Size(390, 844)),
  ]) {
    testWidgets('an open $where follows the system turning dark', (
      tester,
    ) async {
      tester.platformDispatcher.platformBrightnessTestValue = Brightness.light;
      addTearDown(tester.platformDispatcher.clearPlatformBrightnessTestValue);
      tester.view.physicalSize = window;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      late BuildContext home;
      await tester.pumpWidget(
        MaterialApp(
          theme: ThemeData(colorScheme: lightColorScheme()),
          darkTheme: ThemeData(colorScheme: darkColorScheme()),
          themeMode: ThemeMode.system,
          home: Builder(
            builder: (context) {
              home = context;
              return const SizedBox();
            },
          ),
        ),
      );
      showBottomSheetOrDialog<void>(
        home,
        title: const Text('Sheet'),
        builder: (context, _) => const Text('body'),
      );
      await tester.pumpAndSettle();
      // The colour the sheet's content sits on.
      Color sheet() => Material.of(tester.element(find.text('body'))).color!;
      expect(sheet(), lightColorScheme().surface);

      tester.platformDispatcher.platformBrightnessTestValue = Brightness.dark;
      await tester.pumpAndSettle();
      expect(sheet(), darkColorScheme().surface);
    });
  }

  testWidgets('a phone sheet paints its colour under the home indicator', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(390, 844);
    tester.view.devicePixelRatio = 1;
    tester.view.padding = const FakeViewPadding(bottom: 34);
    addTearDown(tester.view.reset);
    late BuildContext home;
    await tester.pumpWidget(
      MaterialApp(
        theme: ThemeData(colorScheme: lightColorScheme()),
        home: Builder(
          builder: (context) {
            home = context;
            return const SizedBox();
          },
        ),
      ),
    );
    showBottomSheetOrDialog<void>(
      home,
      title: const Text('Sheet'),
      builder: (context, _) => const Text('body'),
    );
    await tester.pumpAndSettle();

    final surface = find.ancestor(
      of: find.text('body'),
      matching: find.byWidgetPredicate(
        (widget) =>
            widget is Material && widget.color == lightColorScheme().surface,
      ),
    );
    expect(tester.getRect(surface.last).bottom, 844);
  });

  testWidgets('a device prompt builds its body under the dark prompt theme', (
    tester,
  ) async {
    final device = DeviceId(field0: U8Array33(Uint8List(33)..[0] = 2));
    late BuildContext home;
    Brightness? bodyBrightness;
    await tester.pumpWidget(
      MaterialApp(
        theme: ThemeData(colorScheme: lightColorScheme()),
        home: Builder(
          builder: (context) {
            home = context;
            return const SizedBox();
          },
        ),
      ),
    );
    final connected = StreamController<Set<DeviceId>>();
    addTearDown(connected.close);
    final controller = FullscreenActionDialogController<void>(
      context: home,
      devices: [device],
      title: 'Check the device',
      body: (context) {
        bodyBrightness = Theme.of(context).brightness;
        return const Text('prompt body');
      },
      connectedDevices: connected.stream,
    );
    addTearDown(controller.dispose);
    connected.add({device});
    // The prompt's device art animates forever.
    for (var i = 0; i < 10; i++) {
      await tester.pump(const Duration(milliseconds: 100));
    }

    expect(find.text('prompt body'), findsOneWidget);
    expect(bodyBrightness, Brightness.dark);
  });

  testWidgets('a phone device prompt asks for light system icons', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(390, 844);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final device = DeviceId(field0: U8Array33(Uint8List(33)..[0] = 2));
    late BuildContext home;
    await tester.pumpWidget(
      MaterialApp(
        theme: ThemeData(colorScheme: lightColorScheme()),
        home: Builder(
          builder: (context) {
            home = context;
            return const SizedBox();
          },
        ),
      ),
    );
    final connected = StreamController<Set<DeviceId>>();
    addTearDown(connected.close);
    final controller = FullscreenActionDialogController<void>(
      context: home,
      devices: [device],
      title: 'Check the device',
      body: (context) => const Text('prompt body'),
      connectedDevices: connected.stream,
    );
    addTearDown(controller.dispose);
    connected.add({device});
    for (var i = 0; i < 10; i++) {
      await tester.pump(const Duration(milliseconds: 100));
    }

    // The prompt paints black edge to edge, so dark icons from the light
    // page under it would vanish.
    final style = tester
        .widget<AnnotatedRegion<SystemUiOverlayStyle>>(
          find
              .ancestor(
                of: find.text('prompt body'),
                matching: find.byType(AnnotatedRegion<SystemUiOverlayStyle>),
              )
              .first,
        )
        .value;
    expect(style.statusBarIconBrightness, Brightness.light);
    expect(style.statusBarBrightness, Brightness.dark);
    expect(style.systemNavigationBarIconBrightness, Brightness.light);
  });
}
