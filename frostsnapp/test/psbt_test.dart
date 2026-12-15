import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_colors.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/psbt.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakePsbt implements Psbt {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi implements RustLibApi {
  @override
  Psbt crateApiBitcoinParseImportedPsbt({required List<int> bytes}) =>
      _FakePsbt();

  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeValidationError implements PsbtValidationError {
  @override
  String toString() => 'not ours';

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeOpaqueBroadcast implements Broadcast {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUnitBcast extends UnitBcast {
  _FakeUnitBcast() : super(field0: _FakeOpaqueBroadcast());

  @override
  Stream<void> watch() => const Stream.empty();
}

class _FakeSelection implements SignerSelection {
  @override
  UnitBcast changes() => _FakeUnitBcast();

  @override
  int threshold() => 1;

  @override
  int remaining() => 0;

  @override
  List<SignerRow> rows() => const [];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAccessStructure implements AccessStructure {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeFrostKey implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSelection();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUnsignedTx implements UnsignedTx {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSuperWallet implements SuperWallet {
  final validation = Completer<UnsignedTx>();

  /// The labels saved for a PSBT's transaction, in order. Saving one is refused, which stops
  /// the flow before signing would start.
  final labelled = <String>[];

  @override
  void labelUnsignedTx({
    required MasterAppkey masterAppkey,
    required UnsignedTx unsignedTx,
    required String label,
  }) {
    labelled.add(label);
    throw StateError('stop before signing');
  }

  @override
  Future<UnsignedTx> psbtToUnsignedTx({
    required Psbt psbt,
    required MasterAppkey masterAppkey,
    required SignerSelection signers,
  }) => validation.future;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
    caseAccentSource = (devices: const Stream.empty(), recorded: (_) => null);
  });

  testWidgets(
    'a PSBT that fails validation after Back shows nothing and pops nothing',
    (tester) async {
      final superWallet = _FakeSuperWallet();
      final wallet = Wallet(
        superWallet: superWallet,
        masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
      );
      late BuildContext home;
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (context) {
              home = context;
              return const Text('home');
            },
          ),
        ),
      );
      Navigator.of(
        home,
      ).push(MaterialPageRoute<void>(builder: (_) => const Text('underneath')));
      await tester.pumpAndSettle();
      Navigator.of(home).push(
        MaterialPageRoute<void>(
          builder: (_) => Scaffold(body: LoadPsbtPage(wallet: wallet)),
        ),
      );
      await tester.pumpAndSettle();

      final page = find.byType(LoadPsbtPage);
      final loading = tester
          .state<LoadPsbtPageState>(page)
          .tryStartSigningPsbt(tester.element(page), Uint8List(1));
      Navigator.of(tester.element(page)).pop();
      await tester.pump(const Duration(milliseconds: 50));
      expect(page, findsOneWidget);

      superWallet.validation.completeError(_FakeValidationError());
      await tester.pumpAndSettle();

      expect(find.text('Unable to process PSBT'), findsNothing);
      expect(find.text('underneath'), findsOneWidget);
      await loading;
    },
  );

  Future<_FakeSuperWallet> openPage(WidgetTester tester) async {
    final superWallet = _FakeSuperWallet();
    final wallet = Wallet(
      superWallet: superWallet,
      masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: LoadPsbtPage(wallet: wallet)),
      ),
    );
    await tester.pumpAndSettle();
    return superWallet;
  }

  bool enabled(WidgetTester tester, String text) => tester
      .widget<ButtonStyleButton>(
        find.ancestor(
          of: find.text(text),
          matching: find.byWidgetPredicate((w) => w is ButtonStyleButton),
        ),
      )
      .enabled;

  /// A PSBT signed here is a send, so the page asks for a label before a PSBT can load.
  testWidgets('a PSBT waits for a label', (tester) async {
    await openPage(tester);
    final field = find.widgetWithText(TextField, 'Label');
    expect(field, findsOneWidget);
    expect(enabled(tester, 'Scan'), isFalse);
    expect(enabled(tester, 'Open file'), isFalse);

    await tester.enterText(field, '\u0001');
    await tester.pump();
    expect(enabled(tester, 'Open file'), isFalse, reason: 'nothing visible');

    await tester.enterText(field, 'Rent');
    await tester.pump();
    expect(enabled(tester, 'Scan'), isTrue);
    expect(enabled(tester, 'Open file'), isTrue);
  });

  /// The label is saved on the transaction before signing starts, and a label the wallet
  /// refuses starts no signing.
  testWidgets('the label of a PSBT is saved before signing starts', (
    tester,
  ) async {
    final superWallet = await openPage(tester);
    await tester.enterText(find.widgetWithText(TextField, 'Label'), '  Rent ');
    await tester.pump();

    final page = find.byType(LoadPsbtPage);
    final loading = tester
        .state<LoadPsbtPageState>(page)
        .tryStartSigningPsbt(tester.element(page), Uint8List(1));
    superWallet.validation.complete(_FakeUnsignedTx());
    await tester.pumpAndSettle();
    await loading;

    expect(superWallet.labelled, ['Rent']);
    expect(find.text('Transaction Details'), findsNothing);
  });

  /// Opens the page the way More opens it, in a dialog that fills a phone's screen, on a window
  /// of `size` with text at `textScale`.
  Future<void> openAsTheAppDoes(
    WidgetTester tester, {
    required Size size,
    double textScale = 1,
  }) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = size;
    tester.platformDispatcher.textScaleFactorTestValue = textScale;
    addTearDown(tester.view.reset);
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    final wallet = Wallet(
      superWallet: _FakeSuperWallet(),
      masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: Builder(
            builder: (context) => TextButton(
              onPressed: () => MaybeFullscreenDialog.show(
                context: context,
                child: LoadPsbtPage(wallet: wallet),
              ),
              child: const Text('open'),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.text('open'));
    await tester.pumpAndSettle();
  }

  /// The keyboard opens over the bottom of a phone's screen. The Label field and the buttons it
  /// unlocks stay above the keyboard.
  testWidgets('the keyboard leaves the Label field and its buttons in sight', (
    tester,
  ) async {
    const screen = Size(360, 640);
    const keyboard = 300.0;
    await openAsTheAppDoes(tester, size: screen);
    final field = find.widgetWithText(TextField, 'Label');
    await tester.tap(field);
    tester.view.viewInsets = const FakeViewPadding(bottom: keyboard);
    await tester.pumpAndSettle();

    for (final shown in [field, find.text('Scan'), find.text('Open file')]) {
      final rect = tester.getRect(shown);
      expect(rect.top, greaterThanOrEqualTo(0), reason: '$shown is on screen');
      expect(
        rect.bottom,
        lessThanOrEqualTo(screen.height - keyboard),
        reason: '$shown sits above the keyboard',
      );
      expect(
        shown.hitTestable(),
        findsOneWidget,
        reason: '$shown can be tapped',
      );
    }
  });

  /// On a desktop the page is a dialog sized to its content. A short window with large text
  /// scrolls the page instead of overflowing it, and the buttons stay below the page.
  testWidgets('a short window with large text scrolls the page', (
    tester,
  ) async {
    await openAsTheAppDoes(tester, size: const Size(700, 360), textScale: 2);
    expect(tester.takeException(), isNull, reason: 'nothing overflows');
    expect(find.text('Scan').hitTestable(), findsOneWidget);

    final field = find.widgetWithText(TextField, 'Label');
    await tester.ensureVisible(field);
    await tester.pumpAndSettle();
    expect(field.hitTestable(), findsOneWidget, reason: 'scrolled into sight');
    expect(find.text('Scan').hitTestable(), findsOneWidget);
  });
}
