import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/settings.dart';

void main() {
  late List<Uri> opened;
  late List<String> copied;

  setUp(() {
    opened = [];
    copied = [];
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, (call) async {
          if (call.method == 'Clipboard.setData') {
            copied.add((call.arguments as Map)['text'] as String);
          }
          return null;
        });
  });

  tearDown(() {
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, null);
  });

  Future<void> pumpTile(WidgetTester tester, String buildVersion) async {
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: AppVersionTile(
            buildVersion: buildVersion,
            openUrl: (url) async => opened.add(url),
          ),
        ),
      ),
    );
  }

  testWidgets('the current version stays visible on the row', (tester) async {
    await pumpTile(tester, 'v0.4.1');

    expect(find.text('App version'), findsOneWidget);
    expect(find.text('v0.4.1'), findsOneWidget);
  });

  testWidgets('tapping the row offers copy and the latest release', (
    tester,
  ) async {
    await pumpTile(tester, 'v0.4.1');

    await tester.tap(find.text('App version'));
    await tester.pumpAndSettle();

    expect(find.text('Copy version'), findsOneWidget);
    expect(find.text('Check for latest version'), findsOneWidget);
  });

  testWidgets('checking for the latest version opens releases/latest', (
    tester,
  ) async {
    await pumpTile(tester, 'v0.4.1');

    await tester.tap(find.text('App version'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Check for latest version'));
    await tester.pumpAndSettle();

    expect(opened, [
      Uri.parse('https://github.com/frostsnap/frostsnap/releases/latest'),
    ]);
    expect(find.text('Check for latest version'), findsNothing);
  });

  testWidgets('copying puts the version on the clipboard', (tester) async {
    await pumpTile(tester, 'v0.4.1');

    await tester.tap(find.text('App version'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Copy version'));
    await tester.pumpAndSettle();

    expect(copied, ['v0.4.1']);
    expect(opened, isEmpty);
  });

  testWidgets('an unknown version can still check, but not copy', (
    tester,
  ) async {
    await pumpTile(tester, 'unknown');

    await tester.tap(find.text('App version'));
    await tester.pumpAndSettle();

    expect(find.text('Copy version'), findsNothing);
    expect(find.text('Check for latest version'), findsOneWidget);
  });
}
