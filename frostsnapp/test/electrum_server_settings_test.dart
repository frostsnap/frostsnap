import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/electrum_server_settings.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';

class _FakeApi implements RustLibApi {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSettings implements Settings {
  final probes = <Completer<ConnectionResult>>[];
  final saves = <Completer<void>>[];

  @override
  Future<ConnectionResult> probeElectrumServer({
    required BitcoinNetwork network,
    required String url,
  }) {
    probes.add(Completer());
    return probes.last.future;
  }

  @override
  Future<void> setElectrumServer({
    required BitcoinNetwork network,
    required String url,
    required bool isBackup,
  }) {
    saves.add(Completer());
    return saves.last.future;
  }

  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Future<_FakeSettings> _openDialog(WidgetTester tester) async {
  final settings = _FakeSettings();
  await tester.pumpWidget(
    SettingsContext(
      settings: settings,
      child: MaterialApp(
        home: Scaffold(
          body: Builder(
            builder: (context) => TextButton(
              onPressed: () => showDialog(
                context: context,
                builder: (_) => const EditServerDialog(
                  network: BitcoinNetwork.regtest,
                  initialUrl: 'tcp://127.0.0.1:1',
                  isBackup: false,
                ),
              ),
              child: const Text('open'),
            ),
          ),
        ),
      ),
    ),
  );
  await tester.tap(find.text('open'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('Connect & Save'));
  await tester.pump();
  expect(settings.probes, hasLength(1));
  return settings;
}

Future<void> _tapOutsideTheDialog(WidgetTester tester) async {
  await tester.tapAt(const Offset(5, 5));
  await tester.pump();
}

void main() {
  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  testWidgets('a probe that succeeds after Cancel saves nothing', (
    tester,
  ) async {
    final settings = await _openDialog(tester);

    await tester.tap(find.text('Cancel'));
    await tester.pump();
    settings.probes.single.complete(const ConnectionResult.success());
    await tester.pumpAndSettle();

    expect(settings.saves, isEmpty);
    expect(find.text('Connect & Save'), findsOneWidget);
  });

  testWidgets('a probe that succeeds while the dialog closes saves nothing', (
    tester,
  ) async {
    final settings = await _openDialog(tester);

    await _tapOutsideTheDialog(tester);
    expect(find.byType(EditServerDialog), findsOneWidget, reason: 'closing');
    settings.probes.single.complete(const ConnectionResult.success());
    await tester.pumpAndSettle();

    expect(settings.saves, isEmpty);
    expect(find.byType(EditServerDialog), findsNothing);
  });

  testWidgets(
    'once saving has begun it can be neither cancelled nor dismissed',
    (tester) async {
      final settings = await _openDialog(tester);
      settings.probes.single.complete(const ConnectionResult.success());
      await tester.pump();
      expect(settings.saves, hasLength(1));

      final cancel = tester.widget<TextButton>(
        find.widgetWithText(TextButton, 'Cancel'),
      );
      expect(cancel.onPressed, isNull);
      await _tapOutsideTheDialog(tester);
      await tester.pump(const Duration(seconds: 1));
      expect(find.byType(EditServerDialog), findsOneWidget);

      settings.saves.single.complete();
      await tester.pumpAndSettle();
      expect(find.text('Server saved'), findsOneWidget);
    },
  );
}
