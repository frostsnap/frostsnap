import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_action.dart';

Future<BuildContext> _home(WidgetTester tester) async {
  late BuildContext home;
  await tester.pumpWidget(
    MaterialApp(
      home: Builder(
        builder: (context) {
          home = context;
          return const SizedBox();
        },
      ),
    ),
  );
  return home;
}

Future<String?> _showSheet(BuildContext context, Future<String?> complete) =>
    showDeviceActionDialog<String>(
      context: context,
      complete: complete,
      builder: (_) => const Text('sheet'),
    );

void main() {
  testWidgets('a sheet completed before it first builds still closes', (
    tester,
  ) async {
    final home = await _home(tester);

    final result = _showSheet(home, Future.value('done'));
    await tester.pumpAndSettle();

    expect(find.text('sheet'), findsNothing);
    expect(await result, 'done');
  });

  testWidgets('completing a covered sheet closes it, not the route above', (
    tester,
  ) async {
    final home = await _home(tester);
    final complete = Completer<String?>();
    final result = _showSheet(home, complete.future);
    await tester.pumpAndSettle();
    Navigator.of(
      home,
    ).push(MaterialPageRoute<void>(builder: (_) => const Text('above')));
    await tester.pumpAndSettle();

    complete.complete('done');
    await tester.pumpAndSettle();

    expect(find.text('above'), findsOneWidget);
    expect(find.text('sheet', skipOffstage: false), findsNothing);
    expect(await result, 'done');
  });

  testWidgets(
    'closeOwnRoute removes a covered route and leaves the one above',
    (tester) async {
      final home = await _home(tester);
      late BuildContext covered;
      Navigator.of(home).push(
        MaterialPageRoute<void>(
          builder: (context) {
            covered = context;
            return const Text('covered');
          },
        ),
      );
      await tester.pumpAndSettle();
      Navigator.of(
        home,
      ).push(MaterialPageRoute<void>(builder: (_) => const Text('above')));
      await tester.pumpAndSettle();

      closeOwnRoute(covered);
      await tester.pumpAndSettle();

      expect(find.text('above'), findsOneWidget);
      expect(find.text('covered', skipOffstage: false), findsNothing);
    },
  );
}
