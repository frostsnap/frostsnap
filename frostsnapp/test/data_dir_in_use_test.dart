import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/data_dir_in_use.dart';

void main() {
  testWidgets('the in-use screen says why and offers to quit', (tester) async {
    var quits = 0;
    await tester.pumpWidget(
      MaterialApp(home: DataDirInUseScreen(quit: () => quits++)),
    );
    expect(
      find.text(
        'Another Frostsnap window already has this wallet data open, so close the other window first.',
      ),
      findsOneWidget,
    );

    await tester.tap(find.widgetWithText(FilledButton, 'Quit'));
    expect(quits, 1);
  });

  testWidgets('large text in a small window still reaches Quit', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(320, 320);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);

    var quits = 0;
    await tester.pumpWidget(
      MaterialApp(
        builder: (context, child) => MediaQuery(
          data: MediaQuery.of(
            context,
          ).copyWith(textScaler: const TextScaler.linear(3)),
          child: child!,
        ),
        home: DataDirInUseScreen(quit: () => quits++),
      ),
    );

    final quit = find.widgetWithText(FilledButton, 'Quit');
    await tester.ensureVisible(quit);
    await tester.tap(quit);
    expect(quits, 1);
  });
}
