import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_colors.dart';
import 'package:frostsnap/global.dart';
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
import 'package:google_fonts/google_fonts.dart';

final _keyId = KeyId(field0: U8Array32(Uint8List(32)));

class _FakePsbt implements Psbt {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Records what reaches the parser, which is where the clipboard's text has to end up.
class _FakeApi implements RustLibApi {
  final parsed = <List<int>>[];

  @override
  Psbt crateApiBitcoinParseImportedPsbt({required List<int> bytes}) {
    parsed.add(bytes);
    return _FakePsbt();
  }

  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) => _keyId;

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
  /// Devices still to choose. Zero is a complete choice.
  int stillToChoose = 0;

  @override
  UnitBcast changes() => _FakeUnitBcast();

  @override
  int threshold() => 2;

  @override
  int remaining() => stillToChoose;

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
  final selection = _FakeSelection();

  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      selection;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Validation never finishes, so a test sees the load start and nothing after it.
class _FakeSuperWallet implements SuperWallet {
  @override
  Future<UnsignedTx> psbtToUnsignedTx({
    required Psbt psbt,
    required MasterAppkey masterAppkey,
    required SignerSelection signers,
  }) => Completer<UnsignedTx>().future;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A PSBT as Bitcoin Core prints it, line breaks and all.
const _pastedPsbt = 'cHNidP8BAH0CAAAAAQ\r\n';

late _FakeApi _api;
late _FakeCoordinator _coord;

/// Serves `text` as the clipboard's plain text. `null` is an empty clipboard. With `answer`, the
/// clipboard answers only once `answer` completes.
void _setClipboard(WidgetTester tester, String? text, {Future<void>? answer}) {
  tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
    SystemChannels.platform,
    (call) async {
      // A text field asks whether there is text before it pastes.
      if (call.method == 'Clipboard.hasStrings') {
        return <String, dynamic>{'value': text != null};
      }
      if (call.method != 'Clipboard.getData') return null;
      await answer;
      return text == null ? null : <String, dynamic>{'text': text};
    },
  );
  addTearDown(
    () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      null,
    ),
  );
}

/// Opens the page over a home screen, as the More menu opens it.
Future<void> _openPage(WidgetTester tester, {ThemeData? theme}) async {
  final wallet = Wallet(
    superWallet: _FakeSuperWallet(),
    masterAppkey: MasterAppkey(field0: U8Array65(Uint8List(65))),
  );
  await tester.pumpWidget(
    MaterialApp(
      navigatorKey: rootNavKey,
      theme: theme,
      home: const Scaffold(body: Text('home')),
    ),
  );
  rootNavKey.currentState!.push(
    MaterialPageRoute<void>(
      builder: (_) => Scaffold(body: LoadPsbtPage(wallet: wallet)),
    ),
  );
  await tester.pumpAndSettle();
}

Future<void> _pressPasteKeys(WidgetTester tester) async {
  final apple = {TargetPlatform.macOS, TargetPlatform.iOS};
  final modifier = apple.contains(defaultTargetPlatform)
      ? LogicalKeyboardKey.metaLeft
      : LogicalKeyboardKey.controlLeft;
  await tester.sendKeyDownEvent(modifier);
  await tester.sendKeyEvent(LogicalKeyboardKey.keyV);
  await tester.sendKeyUpEvent(modifier);
  await tester.pump();
}

/// Lets a message's auto-dismiss timer run out, so no timer outlives the test.
Future<void> _waitOutMessages(WidgetTester tester) =>
    tester.pump(const Duration(seconds: 5));

void main() {
  setUpAll(() {
    _api = _FakeApi();
    RustLib.initMock(api: _api);
    caseAccentSource = (devices: const Stream.empty(), recorded: (_) => null);
  });

  setUp(() {
    _api.parsed.clear();
    _coord = _FakeCoordinator();
    coord = _coord;
  });

  testWidgets('Paste hands the clipboard\'s exact text to the parser', (
    tester,
  ) async {
    _setClipboard(tester, _pastedPsbt);
    await _openPage(tester);

    await tester.tap(find.text('Paste'));
    await tester.pump();

    expect(_api.parsed, [utf8.encode(_pastedPsbt)]);
  });

  testWidgets(
    'the platform\'s paste keys load the clipboard',
    (tester) async {
      _setClipboard(tester, _pastedPsbt);
      await _openPage(tester);

      await _pressPasteKeys(tester);

      expect(_api.parsed, [utf8.encode(_pastedPsbt)]);
    },
    variant: const TargetPlatformVariant({
      TargetPlatform.macOS,
      TargetPlatform.iOS,
      TargetPlatform.linux,
      TargetPlatform.windows,
    }),
  );

  testWidgets('an empty clipboard says so and keeps the page', (tester) async {
    _setClipboard(tester, null);
    await _openPage(tester);

    await tester.tap(find.text('Paste'));
    await tester.pump();

    expect(_api.parsed, isEmpty);
    expect(
      find.text('The clipboard is empty. Copy a PSBT first.'),
      findsOneWidget,
    );
    expect(find.byType(LoadPsbtPage), findsOneWidget);
    await _waitOutMessages(tester);
  });

  testWidgets(
    'the paste keys wait for enough devices and say why',
    (tester) async {
      _setClipboard(tester, _pastedPsbt);
      _coord.selection.stillToChoose = 1;
      await _openPage(tester);

      final paste = tester.widget<TextButton>(
        find.ancestor(
          of: find.text('Paste'),
          matching: find.bySubtype<TextButton>(),
        ),
      );
      expect(paste.onPressed, isNull);

      await _pressPasteKeys(tester);

      expect(_api.parsed, isEmpty);
      expect(find.text('Select 2 devices to sign with first.'), findsOneWidget);
      await _waitOutMessages(tester);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );

  testWidgets('a clipboard that can\'t be read says so, and a retry works', (
    tester,
  ) async {
    var refuse = true;
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method != 'Clipboard.getData') return null;
        // What Windows does while another app holds the clipboard open.
        if (refuse) throw PlatformException(code: 'Clipboard error');
        return <String, dynamic>{'text': _pastedPsbt};
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    await _openPage(tester);

    await tester.tap(find.text('Paste'));
    await tester.pump();
    expect(find.textContaining('couldn\'t read the PSBT'), findsOneWidget);
    expect(_api.parsed, isEmpty);
    await _waitOutMessages(tester);

    refuse = false;
    await tester.tap(find.text('Paste'));
    await tester.pump();
    expect(_api.parsed, [utf8.encode(_pastedPsbt)]);
  });

  testWidgets('an empty clipboard that answers after Back shows nothing', (
    tester,
  ) async {
    final answer = Completer<void>();
    _setClipboard(tester, null, answer: answer.future);
    await _openPage(tester);

    await tester.tap(find.text('Paste'));
    await tester.pump();
    rootNavKey.currentState!.pop();
    await tester.pump(const Duration(milliseconds: 50));
    expect(find.byType(LoadPsbtPage), findsOneWidget, reason: 'still leaving');
    answer.complete();
    await tester.pumpAndSettle();

    expect(find.textContaining('The clipboard is empty'), findsNothing);
    expect(find.text('home'), findsOneWidget);
  });

  testWidgets(
    'a second press while the clipboard answers loads once',
    (tester) async {
      final answer = Completer<void>();
      _setClipboard(tester, _pastedPsbt, answer: answer.future);
      await _openPage(tester);

      await _pressPasteKeys(tester);
      await _pressPasteKeys(tester);
      answer.complete();
      await tester.pump();

      expect(_api.parsed, [utf8.encode(_pastedPsbt)]);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.linux),
  );

  group('PasteKeys', () {
    testWidgets(
      'the keys still work after a focused control lets go of focus',
      (tester) async {
        var pastes = 0;
        final button = FocusNode();
        addTearDown(button.dispose);
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PasteKeys(
                onPaste: () => pastes++,
                child: TextButton(
                  focusNode: button,
                  onPressed: () {},
                  child: const Text('Scan'),
                ),
              ),
            ),
          ),
        );
        button.requestFocus();
        await tester.pump();
        expect(button.hasPrimaryFocus, isTrue);

        // A text field lets go this way on a tap outside it: focus moves to the nearest scope.
        button.unfocus();
        await tester.pump();
        await _pressPasteKeys(tester);

        expect(pastes, 1);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.linux),
    );

    testWidgets(
      'a focused text field keeps the paste keys for itself',
      (tester) async {
        _setClipboard(tester, 'a label');
        var pastes = 0;
        final field = TextEditingController();
        addTearDown(field.dispose);
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PasteKeys(
                onPaste: () => pastes++,
                child: Column(
                  children: [
                    TextField(controller: field),
                    const Text('page'),
                  ],
                ),
              ),
            ),
          ),
        );

        await tester.tap(find.byType(TextField));
        await tester.pump();
        await _pressPasteKeys(tester);
        await tester.pumpAndSettle();
        expect(field.text, 'a label');
        expect(pastes, 0);

        FocusManager.instance.primaryFocus!.unfocus();
        await tester.pump();
        await _pressPasteKeys(tester);
        expect(pastes, 1);
      },
      variant: const TargetPlatformVariant({
        TargetPlatform.macOS,
        TargetPlatform.linux,
      }),
    );
  });

  for (final textScale in [1.0, 1.3, 2.0]) {
    testWidgets(
      'Scan, Open file and Paste fit a 320-wide phone at ${textScale}x text',
      (tester) async {
        GoogleFonts.config.allowRuntimeFetching = false;
        tester.view.physicalSize = const Size(320, 640);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.reset);
        tester.platformDispatcher.textScaleFactorTestValue = textScale;
        addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
        await tester.runAsync(
          () => GoogleFonts.pendingFonts([GoogleFonts.notoSansTextTheme()]),
        );

        await _openPage(
          tester,
          theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
        );

        expect(tester.takeException(), isNull);
        for (final label in ['Scan', 'Open file', 'Paste']) {
          expect(find.text(label).hitTestable(), findsOneWidget);
        }
      },
    );
  }
}
