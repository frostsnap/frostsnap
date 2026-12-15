import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';

import 'support/receive_page.dart';

bool _focusIsOnCopyAgain() =>
    FocusManager.instance.primaryFocus?.context
        ?.findAncestorWidgetOfExactType<Tooltip>()
        ?.message ==
    'Copy again';

/// Each kind of address, and what its chip says on the collapsed card. A
/// change address keeps its name there, which is the only sign it's change.
final _addressKinds = [
  ('a receive address', () => SuperWallet.testAddressInfo(), '#24'),
  (
    'a change address',
    () => SuperWallet.testAddressInfo()..external = false,
    'Change #24',
  ),
];

/// Checks that every line of [label] shows. A paragraph keeps to the size its
/// parent allows and clips the rest, so this compares that size with the
/// height its text needs at that width.
void _expectWholeLabelShows(WidgetTester tester, Finder label) {
  final paragraph = tester.renderObject<RenderParagraph>(
    find.descendant(of: label, matching: find.byType(RichText)),
  );
  final neededHeight = paragraph.getMinIntrinsicHeight(paragraph.size.width);
  expect(paragraph.size.height, moreOrLessEquals(neededHeight, epsilon: 0.5));
}

void main() {
  setUpAll(setUpReceivePageTests);

  for (final (kind, address, collapsedChip) in _addressKinds) {
    testWidgets('at 360 dp the collapsed title of $kind stays on one line', (
      tester,
    ) async {
      setScreen(tester, width: 360);
      recordClipboard(tester);
      await pumpReceivePage(tester, address());
      expect(shareTitleLines(tester), 1);

      await copyFromShareCard(tester);

      expect(find.text(collapsedChip).hitTestable(), findsOneWidget);
      expect(shareTitleLines(tester), 1);
    });

    testWidgets(
      'at 320 dp the collapsed title of $kind wraps no more than the open one',
      (tester) async {
        setScreen(tester, width: 320);
        recordClipboard(tester);
        await pumpReceivePage(tester, address());
        // The open card's header has the same layout as on master.
        final openLines = shareTitleLines(tester);

        await copyFromShareCard(tester);

        expect(find.text(collapsedChip).hitTestable(), findsOneWidget);
        expect(shareTitleLines(tester), lessThanOrEqualTo(openLines));
      },
    );
  }

  for (final width in [320.0, 360.0]) {
    for (final index in [24, 1234]) {
      for (final external in [true, false]) {
        final kind = external ? 'receive' : 'change';
        testWidgets(
          'at ${width.round()} dp and 2x text, both headers of $kind #$index fit',
          (tester) async {
            setScreen(tester, width: width, textScale: 2);
            recordClipboard(tester);
            await pumpReceivePage(
              tester,
              receiveAddress(index)..external = external,
            );
            expect(tester.takeException(), isNull);

            await copyFromShareCard(tester);

            final nextStep = external
                ? verifyPrompt
                : 'Waiting for transactions...';
            expect(find.text(nextStep), findsOneWidget);
            expect(tester.takeException(), isNull);
            _expectWholeLabelShows(
              tester,
              find.text(external ? '#$index' : 'Change #$index').hitTestable(),
            );
          },
        );
      }
    }
  }

  testWidgets('both header chips get a bounded width to wrap their label in', (
    tester,
  ) async {
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());

    // The page builds the open and the collapsed card at once.
    for (final label in ['Address #24', '#24']) {
      final chip = tester.renderObject<RenderBox>(
        find.ancestor(
          of: find.text(label),
          matching: find.bySubtype<ButtonStyleButton>(),
        ),
      );
      expect(chip.constraints.hasBoundedWidth, isTrue, reason: label);
    }
  });

  testWidgets('Tab never lands on the hidden Copy again while Share is open', (
    tester,
  ) async {
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final visited = <FocusNode>{};

    for (var i = 0; i < 12; i++) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      expect(_focusIsOnCopyAgain(), isFalse);
      visited.add(FocusManager.instance.primaryFocus!);
    }

    // The open card's chip, Copy, QR Code and the Verify and Activity headers.
    expect(visited.length, greaterThanOrEqualTo(5));
  });

  testWidgets('Tab reaches Copy again on the collapsed card and Enter copies', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    await copyFromShareCard(tester);

    var tabs = 0;
    while (!_focusIsOnCopyAgain() && tabs < 12) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      tabs++;
    }
    expect(_focusIsOnCopyAgain(), isTrue);

    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await letPageMoveOn(tester);

    expect(clipboard.texts, hasLength(2));
    expect(clipboard.texts.last, clipboard.texts.first);
  });

  testWidgets('the collapsed card names its buttons in full', (tester) async {
    final semantics = tester.ensureSemantics();
    recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    await copyFromShareCard(tester);

    expect(
      tester.getSemantics(
        find.descendant(of: copyAgain, matching: find.byType(IconButton)),
      ),
      containsSemantics(
        label: 'Copy again',
        tooltip: '',
        isButton: true,
        isFocusable: true,
        hasTapAction: true,
      ),
    );
    expect(
      tester.getSemantics(find.text('#24').hitTestable()),
      containsSemantics(label: 'Address #24', isButton: true),
    );
    semantics.dispose();
  });
}
