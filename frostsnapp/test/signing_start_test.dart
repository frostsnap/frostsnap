import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/signing_start.dart';

class _Page extends StatefulWidget {
  const _Page();

  @override
  State<_Page> createState() => _PageState();
}

class _PageState extends State<_Page> with SigningStart<_Page> {
  @override
  Widget build(BuildContext context) =>
      holdStill(Scaffold(body: Text(starting ? 'starting' : 'idle')));
}

void main() {
  testWidgets('a throw while reading the press leaves the page usable', (
    tester,
  ) async {
    await tester.pumpWidget(const MaterialApp(home: _Page()));
    final page = tester.state<_PageState>(find.byType(_Page));

    await expectLater(
      page.startSigning(
        tester.element(find.byType(_Page)),
        shows: () => throw StateError('no signers'),
        start: (_) async {},
      ),
      throwsStateError,
    );
    await tester.pump();

    expect(page.starting, isFalse);
    expect(find.text('idle'), findsOneWidget);
  });
}
