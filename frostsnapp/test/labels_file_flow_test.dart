import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/labels_file.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/labels.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

const _exported = '{"type":"tx","ref":"ab","label":"Rent"}\n';
const _fileName = 'wallet-labels.jsonl';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeApi extends _Stub implements RustLibApi {
  @override
  KeyId crateApiMasterAppkeyKeyId({required MasterAppkey that}) =>
      KeyId(field0: U8Array32(Uint8List(32)));
}

class _FakeCoordinator extends _Stub implements Coordinator {
  @override
  FrostKey? getFrostKey({required KeyId keyId}) => null;
}

class _FakeSuperWallet extends _Stub implements SuperWallet {
  /// What the bridge throws instead of answering, if anything.
  Object? exportFails;
  Object? importFails;
  final imported = <String>[];

  @override
  Future<String> exportLabels({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
  }) async {
    if (exportFails case final error?) throw error;
    return _exported;
  }

  @override
  Future<ImportSummaryFfi> importLabels({
    required Coordinator coord,
    required MasterAppkey masterAppkey,
    required String text,
  }) async {
    if (importFails case final error?) throw error;
    imported.add(text);
    return const ImportSummaryFfi(
      labelsSet: 1,
      freezesChanged: 0,
      skippedMalformed: 0,
      skippedNotStored: 0,
      skippedUnknownType: 0,
      skippedNotInWallet: 0,
      skippedOtherWallet: 0,
      labelsTruncated: 0,
      addressesRevealed: 0,
      skippedAmbiguous: 0,
      keptSendLabels: 0,
    );
  }
}

/// The system file picker as file_picker 8.1.2 drives it. Saving on iOS first writes the bytes
/// into the app's documents folder under the file's name, and leaves them there whatever the
/// user picks next.
class _FakePicker extends FilePicker {
  _FakePicker({
    required this.folder,
    this.saveTo,
    this.picked,
    this.fails,
    this.failsAfterWriting,
    this.dialog,
  });

  final Directory folder;

  /// Thrown by the save after it wrote its copy, the way presenting the dialog can fail.
  final Object? failsAfterWriting;

  /// The open dialog: the save answers when this completes.
  final Future<void>? dialog;

  /// Where the user saves, or null when they cancel.
  final String? saveTo;

  /// The file the user opens. The picker answers when this completes.
  final Future<String?>? picked;

  /// Thrown by the save before it writes anything, the way the plugin fails.
  final Object? fails;

  int saves = 0;

  @override
  Future<String?> saveFile({
    String? dialogTitle,
    String? fileName,
    String? initialDirectory,
    FileType type = FileType.any,
    List<String>? allowedExtensions,
    Uint8List? bytes,
    bool lockParentWindow = false,
  }) async {
    saves++;
    if (fails case final error?) throw error;
    if (defaultTargetPlatform == TargetPlatform.iOS) {
      File('${folder.path}/$fileName').writeAsBytesSync(bytes!);
    }
    if (failsAfterWriting case final error?) throw error;
    await dialog;
    return saveTo;
  }

  @override
  Future<FilePickerResult?> pickFiles({
    String? dialogTitle,
    String? initialDirectory,
    FileType type = FileType.any,
    List<String>? allowedExtensions,
    Function(FilePickerStatus)? onFileLoading,
    bool allowCompression = true,
    int compressionQuality = 30,
    bool allowMultiple = false,
    bool withData = false,
    bool withReadStream = false,
    bool lockParentWindow = false,
    bool readSequential = false,
  }) async {
    final path = await picked;
    if (path == null) return null;
    return FilePickerResult([
      PlatformFile(path: path, name: 'labels.jsonl', size: 0),
    ]);
  }
}

late Directory _folder;

/// The More menu's flow under test, started from a page holding the wallet.
class _Run {
  final _FakeSuperWallet superWallet = _FakeSuperWallet();
  late Future<void> flow;
  late Future<void> Function(BuildContext) _run;

  Widget _app(MasterAppkey masterAppkey) => MaterialApp(
    home: Scaffold(
      body: WalletContext(
        wallet: Wallet(superWallet: superWallet, masterAppkey: masterAppkey),
        txStream: const Stream.empty(),
        backupStream: const Stream.empty(),
        signingSessionSignals: const Stream.empty(),
        child: Builder(
          builder: (context) => TextButton(
            onPressed: () => flow = _run(context),
            child: const Text('go'),
          ),
        ),
      ),
    ),
  );

  Future<void> start(
    WidgetTester tester,
    Future<void> Function(BuildContext) run,
  ) async {
    _run = run;
    await tester.pumpWidget(
      _app(MasterAppkey(field0: U8Array65(Uint8List(65)))),
    );
    await tester.tap(find.text('go'));
    await tester.pumpAndSettle();
  }

  /// Switches the page to another wallet, the way a desktop user can while a picker is open.
  Future<void> switchWallet(WidgetTester tester) async {
    await tester.pumpWidget(
      _app(MasterAppkey(field0: U8Array65(Uint8List(65)..fillRange(0, 65, 1)))),
    );
  }

  /// Lets the flow's file IO run until `done`, drawing frames as it goes.
  Future<void> settle(WidgetTester tester, bool Function() done) async {
    for (var i = 0; i < 200 && !done(); i++) {
      await tester.runAsync(
        () => Future.delayed(const Duration(milliseconds: 5)),
      );
      await tester.pump();
    }
    await tester.pumpAndSettle();
  }

  /// Waits for the whole flow to end, failing the test if it threw. The flow runs in the
  /// test's clock, so it moves only as frames are drawn, while its file IO needs real time.
  Future<void> finish(WidgetTester tester) async {
    var done = false;
    Object? failure;
    flow.then(
      (_) => done = true,
      onError: (Object error) {
        failure = error;
        done = true;
      },
    );
    await settle(tester, () => done);
    expect(done, isTrue, reason: 'the flow ended');
    expect(failure, isNull, reason: 'the flow threw nothing');
  }
}

File _inFolder(String name) => File('${_folder.path}/$name');

void main() {
  setUpAll(() {
    RustLib.initMock(api: _FakeApi());
    coord = _FakeCoordinator();
  });

  setUp(() {
    _folder = Directory.systemTemp.createTempSync('labels_file_flow');
    pickerSaveFolder = () async => _folder;
    stagedExportNote = () async => File('${_folder.path}/staged-note.json');
  });

  tearDown(() => _folder.deleteSync(recursive: true));

  group('export', () {
    for (final saveTo in [null, 'saved']) {
      testWidgets(
        'leaves no copy in the app\'s documents when the user ${saveTo == null ? 'cancels' : 'saves'}',
        (tester) async {
          final picker = _FakePicker(
            folder: _folder,
            saveTo: saveTo == null ? null : '${_folder.path}/elsewhere.jsonl',
          );
          FilePicker.platform = picker;
          final run = _Run();
          await run.start(tester, exportLabels);
          await tester.tap(find.text('Save'));
          await run.finish(tester);

          expect(picker.saves, 1, reason: 'the save ran');
          expect(
            _inFolder(_fileName).existsSync(),
            isFalse,
            reason: 'the picker\'s copy of the wallet history is gone',
          );
        },
        variant: TargetPlatformVariant.only(TargetPlatform.iOS),
      );
    }

    testWidgets(
      'removes the picker\'s copy when the save fails after writing it',
      (tester) async {
        FilePicker.platform = _FakePicker(
          folder: _folder,
          failsAfterWriting: PlatformException(code: 'presentation failed'),
        );
        final run = _Run();
        await run.start(tester, exportLabels);
        await tester.tap(find.text('Save'));
        await run.finish(tester);

        expect(_inFolder(_fileName).existsSync(), isFalse);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    /// The app can be killed while the picker's dialog is open. The copy the picker wrote is
    /// noted before the dialog shows, so the next launch removes the copy.
    testWidgets(
      'a copy left by an app killed during the dialog goes at the next launch',
      (tester) async {
        FilePicker.platform = _FakePicker(
          folder: _folder,
          dialog: Completer<void>().future,
        );
        final run = _Run();
        await run.start(tester, exportLabels);
        await tester.tap(find.text('Save'));
        await run.settle(tester, () => _inFolder(_fileName).existsSync());
        expect(_inFolder(_fileName).existsSync(), isTrue, reason: 'staged');

        await tester.runAsync(forgetStagedLabelsExport);
        expect(_inFolder(_fileName).existsSync(), isFalse);
        expect(File('${_folder.path}/staged-note.json').existsSync(), isFalse);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    /// Only the export's own bytes are removed at launch, so a file of the same name that the
    /// export did not write stays.
    test(
      'the launch cleanup never removes a file the export did not write',
      () async {
        final mine = _inFolder(_fileName)
          ..writeAsStringSync('the user\'s own notes');
        File('${_folder.path}/staged-note.json').writeAsStringSync(
          jsonEncode({
            'file': _fileName,
            'sha256':
                'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855',
          }),
        );
        await forgetStagedLabelsExport();
        expect(mine.readAsStringSync(), 'the user\'s own notes');
        expect(File('${_folder.path}/staged-note.json').existsSync(), isFalse);
      },
    );

    testWidgets(
      'keeps an earlier file when the save fails before writing',
      (tester) async {
        final earlier = _inFolder(_fileName)..writeAsStringSync('earlier');
        FilePicker.platform = _FakePicker(
          folder: _folder,
          fails: PlatformException(code: 'Failed to write file'),
        );
        final run = _Run();
        await run.start(tester, exportLabels);
        await tester.tap(find.text('Save'));
        await run.finish(tester);

        expect(earlier.readAsStringSync(), 'earlier');
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    testWidgets(
      'on a desktop writes the chosen file and keeps it, even in the documents folder',
      (tester) async {
        final chosen = _inFolder(_fileName).path;
        FilePicker.platform = _FakePicker(folder: _folder, saveTo: chosen);
        final run = _Run();
        await run.start(tester, exportLabels);
        await tester.tap(find.text('Save'));
        await run.finish(tester);

        expect(File(chosen).readAsStringSync(), _exported);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.macOS),
    );

    /// The export was read from the wallet it started from. When the user switched wallets
    /// while picking where it goes, nothing is written.
    testWidgets(
      'writes nothing when the user switched wallets during the picker',
      (tester) async {
        final dialog = Completer<void>();
        final chosen = _inFolder(_fileName).path;
        FilePicker.platform = _FakePicker(
          folder: _folder,
          saveTo: chosen,
          dialog: dialog.future,
        );
        final run = _Run();
        await run.start(tester, exportLabels);
        await tester.tap(find.text('Save'));
        await tester.pump();
        await run.switchWallet(tester);
        dialog.complete();
        await run.finish(tester);

        expect(File(chosen).existsSync(), isFalse);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.macOS),
    );

    testWidgets('ends quietly when the wallet cannot write the file', (
      tester,
    ) async {
      final picker = _FakePicker(folder: _folder, saveTo: 'nowhere');
      FilePicker.platform = picker;
      final run = _Run();
      run.superWallet.exportFails = StateError('the wallet is gone');
      await run.start(tester, exportLabels);
      await tester.tap(find.text('Save'));
      await run.finish(tester);

      expect(picker.saves, 0, reason: 'nothing to save');
    });
  });

  group('import', () {
    testWidgets(
      'on a phone removes the copy the picker made',
      (tester) async {
        final copy = _inFolder('picked.jsonl')..writeAsStringSync(_exported);
        FilePicker.platform = _FakePicker(
          folder: _folder,
          picked: Future.value(copy.path),
        );
        final run = _Run();
        await run.start(tester, importLabels);
        await run.settle(tester, () => run.superWallet.imported.isNotEmpty);

        expect(run.superWallet.imported, [_exported]);
        expect(copy.existsSync(), isFalse);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.android),
    );

    testWidgets(
      'on a phone still imports when the picker\'s copy cannot be removed',
      (tester) async {
        final locked = Directory('${_folder.path}/locked')..createSync();
        final copy = File('${locked.path}/picked.jsonl')
          ..writeAsStringSync(_exported);
        Process.runSync('chmod', ['555', locked.path]);
        addTearDown(() => Process.runSync('chmod', ['755', locked.path]));
        FilePicker.platform = _FakePicker(
          folder: _folder,
          picked: Future.value(copy.path),
        );
        final run = _Run();
        await run.start(tester, importLabels);
        await run.settle(tester, () => find.text('Done').evaluate().isNotEmpty);

        expect(run.superWallet.imported, [_exported]);
        expect(find.text('The file updated 1 label.'), findsOneWidget);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.android),
    );

    testWidgets(
      'on a desktop leaves the user\'s file alone',
      (tester) async {
        final original = _inFolder('mine.jsonl')..writeAsStringSync(_exported);
        FilePicker.platform = _FakePicker(
          folder: _folder,
          picked: Future.value(original.path),
        );
        final run = _Run();
        await run.start(tester, importLabels);
        await run.settle(tester, () => run.superWallet.imported.isNotEmpty);

        expect(original.existsSync(), isTrue);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.macOS),
    );

    /// A desktop picker leaves the app usable, so the user can switch wallets while picking. The
    /// file was picked for the wallet the import started from, so nothing lands.
    testWidgets(
      'applies nothing when the user switched wallets during the picker',
      (tester) async {
        final picked = Completer<String?>();
        final file = _inFolder('mine.jsonl')..writeAsStringSync(_exported);
        FilePicker.platform = _FakePicker(
          folder: _folder,
          picked: picked.future,
        );
        final run = _Run();
        await run.start(tester, importLabels);
        await run.switchWallet(tester);
        picked.complete(file.path);
        await run.settle(tester, () => find.text('Done').evaluate().isNotEmpty);

        expect(run.superWallet.imported, isEmpty);
        expect(find.text(walletChanged), findsOneWidget);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.macOS),
    );

    testWidgets('refuses a file that is not UTF-8 and imports nothing', (
      tester,
    ) async {
      // "Café" written as Latin-1: valid JSON once a decoder papers over the é.
      final latin1 = _inFolder('latin1.jsonl')
        ..writeAsBytesSync([
          ...utf8.encode('{"type":"tx","ref":"ab","label":"Caf'),
          0xe9,
          ...utf8.encode('"}\n'),
        ]);
      FilePicker.platform = _FakePicker(
        folder: _folder,
        picked: Future.value(latin1.path),
      );
      final run = _Run();
      await run.start(tester, importLabels);
      await run.settle(tester, () => find.text(notUtf8).evaluate().isNotEmpty);

      expect(run.superWallet.imported, isEmpty);
      expect(find.text(notUtf8), findsOneWidget);
    });

    testWidgets('says plainly when the import fails for any other reason', (
      tester,
    ) async {
      final file = _inFolder('labels.jsonl')..writeAsStringSync(_exported);
      FilePicker.platform = _FakePicker(
        folder: _folder,
        picked: Future.value(file.path),
      );
      final run = _Run();
      run.superWallet.importFails = StateError('the bridge panicked');
      await run.start(tester, importLabels);
      await run.settle(
        tester,
        () => find.text(importFailed).evaluate().isNotEmpty,
      );

      expect(find.text(importFailed), findsOneWidget);
    });

    testWidgets('applies nothing when the page is gone by the time the file is '
        'picked', (tester) async {
      final file = _inFolder('labels.jsonl')..writeAsStringSync(_exported);
      final picked = Completer<String?>();
      FilePicker.platform = _FakePicker(folder: _folder, picked: picked.future);
      final run = _Run();
      await run.start(tester, importLabels);

      await tester.pumpWidget(const SizedBox());
      picked.complete(file.path);
      await run.finish(tester);

      expect(run.superWallet.imported, isEmpty);
    });
  });

  test('the not-UTF-8 message is one plain sentence', () {
    expect(notUtf8, 'This file isn\'t UTF-8 text, so nothing was imported.');
  });

  test('the import failure is plain sentences', () {
    expect(importFailed, 'Importing the labels failed. Try the import again.');
  });
}
