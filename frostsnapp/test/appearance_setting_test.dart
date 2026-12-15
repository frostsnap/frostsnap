import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/desktop_layout.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/theme.dart';

/// Settings that store an appearance when the test completes the write, the
/// way the bridge finishes a call on a worker thread in its own time.
class _SlowSettings implements Settings {
  final writes = <(Appearance, Completer<void>)>[];
  Appearance? stored;

  @override
  Future<void> setAppearance({required Appearance value}) {
    final done = Completer<void>();
    writes.add((value, done));
    return done.future.then((_) => stored = value);
  }

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();

  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test(
    'an unset appearance is dark on phones and follows the system on desktop',
    () {
      expect(resolveAppearance(null, isDesktop: false), Appearance.dark);
      expect(resolveAppearance(null, isDesktop: true), Appearance.system);
      expect(
        resolveAppearance(Appearance.light, isDesktop: false),
        Appearance.light,
      );
    },
  );

  test('only macOS, Windows and Linux are desktop platforms', () {
    expect(isDesktopPlatform(TargetPlatform.macOS), isTrue);
    expect(isDesktopPlatform(TargetPlatform.windows), isTrue);
    expect(isDesktopPlatform(TargetPlatform.linux), isTrue);
    expect(isDesktopPlatform(TargetPlatform.android), isFalse);
    expect(isDesktopPlatform(TargetPlatform.iOS), isFalse);
  });

  testWidgets('the picker shows the current appearance and reports a new one', (
    tester,
  ) async {
    final picked = <Appearance>[];
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: AppearancePicker(
            value: Appearance.system,
            onChanged: picked.add,
          ),
        ),
      ),
    );

    final selected = tester.widget<SegmentedButton<Appearance>>(
      find.byType(SegmentedButton<Appearance>),
    );
    expect(selected.selected, {Appearance.system});

    await tester.tap(find.text('Light'));
    expect(picked, [Appearance.light]);
  });

  testWidgets('a second pick counts before the first one is stored', (
    tester,
  ) async {
    final picked = <Appearance>[];
    // The stored value lags, as it does while a write is in flight.
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: AppearancePicker(value: Appearance.dark, onChanged: picked.add),
        ),
      ),
    );
    Set<Appearance> shown() => tester
        .widget<SegmentedButton<Appearance>>(
          find.byType(SegmentedButton<Appearance>),
        )
        .selected;

    await tester.tap(find.text('Light'));
    await tester.pump();
    expect(shown(), {Appearance.light});
    await tester.tap(find.text('Dark'));
    await tester.pump();
    expect(picked, [Appearance.light, Appearance.dark]);
    expect(shown(), {Appearance.dark});
  });

  test('quick picks are stored in the order they were made', () async {
    final settings = _SlowSettings();
    final ctx = SettingsContext(settings: settings, child: const SizedBox());
    final light = ctx.setAppearance(Appearance.light);
    final dark = ctx.setAppearance(Appearance.dark);
    await pumpEventQueue();

    // Dark waits for Light, so it can never land first.
    expect(
      [for (final (value, _) in settings.writes) value],
      [Appearance.light],
    );
    settings.writes.single.$2.complete();
    await light;
    await pumpEventQueue();
    settings.writes.last.$2.complete();
    await dark;
    expect(settings.stored, Appearance.dark);
  });

  test('the appearance stream is made once', () {
    final ctx = SettingsContext(
      settings: _SlowSettings(),
      child: const SizedBox(),
    );
    expect(identical(ctx.appearance, ctx.appearance), isTrue);
  });

  for (final (scale, width, direction) in [
    (1.0, 360.0, Axis.horizontal),
    (2.0, 248.0, Axis.vertical),
  ]) {
    testWidgets(
      'the picker lays out ${direction.name}ly at ${scale}x text in $width px',
      (tester) async {
        final semantics = tester.ensureSemantics();
        tester.platformDispatcher.textScaleFactorTestValue = scale;
        addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: Align(
                alignment: Alignment.topLeft,
                child: SizedBox(
                  width: width,
                  child: AppearancePicker(
                    value: Appearance.system,
                    onChanged: (_) {},
                  ),
                ),
              ),
            ),
          ),
        );

        expect(tester.takeException(), isNull);
        final picker = tester.widget<SegmentedButton<Appearance>>(
          find.byType(SegmentedButton<Appearance>),
        );
        expect(picker.direction, direction);
        for (final label in ['System', 'Light', 'Dark']) {
          final text = tester.renderObject<RenderParagraph>(find.text(label));
          expect(
            text.size.width + 0.5,
            greaterThanOrEqualTo(text.getMaxIntrinsicWidth(double.infinity)),
            reason: '$label is cut or wrapped',
          );
        }
        expect(
          tester.getSemantics(find.byType(AppearancePicker)).label,
          'Appearance',
        );
        semantics.dispose();
      },
    );
  }

  for (final (scale, width) in [(1.0, 360.0), (2.0, 248.0)]) {
    testWidgets('the Appearance picker keeps its labels inside its outline at '
        '${scale}x text', (tester) async {
      tester.platformDispatcher.textScaleFactorTestValue = scale;
      addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: Align(
              alignment: Alignment.topLeft,
              child: SizedBox(
                width: width,
                child: AppearancePicker(
                  value: Appearance.system,
                  onChanged: (_) {},
                ),
              ),
            ),
          ),
        ),
      );
      final picker = tester.widget<SegmentedButton<Appearance>>(
        find.byType(SegmentedButton<Appearance>),
      );
      final shape = picker.style?.shape?.resolve({});
      if (picker.direction == Axis.horizontal) {
        // The default pill, whose round ends sit beside the labels.
        expect(shape, isNull);
      } else {
        // A pill as narrow as this one rounds its ends past the first and
        // last labels, and the outline clips them.
        expect(shape, isA<RoundedRectangleBorder>());
      }
    });
  }
}
