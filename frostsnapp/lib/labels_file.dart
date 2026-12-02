import 'dart:convert';
import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api/labels.dart';
import 'package:path_provider/path_provider.dart';

/// Shown before an export is saved. A BIP-329 file is not encrypted, and it holds the wallet's
/// whole history.
const exportWarning =
    'Anyone who opens the file can see this wallet\'s addresses, '
    'transactions, labels and frozen coins.';

/// Shown for a file that is not UTF-8, which BIP-329 requires. Decoding it anyway would replace
/// the bytes it cannot read, and the import would overwrite good labels with the damaged text.
const notUtf8 = 'This file isn\'t UTF-8 text, so nothing was imported.';

/// Shown when an import fails for a reason no other message covers.
const importFailed = 'Importing the labels failed. Try the import again.';

/// Shown when the user switched wallets while the picker was open. The file was picked for the
/// wallet the import started from, so it isn't applied to the one showing now.
const walletChanged =
    'The wallet changed while the file was being picked, so nothing was imported.';

/// Where the iOS file picker leaves its own copy of a file it saves. A test has no app documents
/// folder, so it points this at a folder of its own.
@visibleForTesting
Future<Directory> Function() pickerSaveFolder =
    getApplicationDocumentsDirectory;

/// Where the app notes the copy the iOS picker is about to leave in the documents folder: its
/// name and a hash of its bytes, never the bytes. When the app is killed while the picker's
/// dialog is open, the next launch finds the note and removes the copy.
@visibleForTesting
Future<File> Function() stagedExportNote = () async => File(
  '${(await getApplicationSupportDirectory()).path}/labels-export-staged.json',
);

/// Characters that Windows, macOS or Linux refuse in a file name.
final _unsafeInFileName = RegExp(r'[/\\:*?"<>|]');

/// `<wallet name>-labels.jsonl`, with anything a file name cannot hold replaced.
String labelsFileName(String walletName) {
  final name = walletName.trim().replaceAll(_unsafeInFileName, '-');
  return '${name.isEmpty ? 'wallet' : name}-labels.jsonl';
}

String _count(int n, String one, String many) => '$n ${n == 1 ? one : many}';

/// `n` records, with the verb that follows agreeing: "1 record is", "3 records are".
String _records(int n, String one, String many) =>
    '$n ${n == 1 ? 'record $one' : 'records $many'}';

/// ", so the record was skipped." or ", so they were skipped.", agreeing with `n`.
String _soSkipped(int n) =>
    ', so ${n == 1 ? 'the record was' : 'they were'} skipped.';

/// What an import did, in plain sentences. Counts that are zero say nothing.
String importSummaryText(ImportSummaryFfi summary) {
  final sentences = [
    if (summary.labelsSet == 0 &&
        summary.freezesChanged == 0 &&
        summary.addressesRevealed == 0)
      'The file changed nothing in this wallet.',
    if (summary.labelsSet > 0)
      'The file updated ${_count(summary.labelsSet, 'label', 'labels')}.',
    if (summary.freezesChanged > 0)
      'The file froze or unfroze '
          '${_count(summary.freezesChanged, 'coin', 'coins')}.',
    if (summary.addressesRevealed > 0)
      'The file marked '
          '${_count(summary.addressesRevealed, 'address', 'addresses')} as used.',
    if (summary.labelsTruncated > 0)
      '${summary.labelsTruncated == 1 ? '1 label was' : '${summary.labelsTruncated} labels were'} '
          'longer than 255 characters and '
          '${summary.labelsTruncated == 1 ? 'was' : 'were'} cut short.',
    if (summary.skippedNotInWallet > 0)
      '${_records(summary.skippedNotInWallet, 'names', 'name')} '
          'transactions, addresses or coins this wallet doesn\'t have'
          '${_soSkipped(summary.skippedNotInWallet)} '
          'If the wallet is still syncing, import the file again once '
          'syncing finishes.',
    if (summary.skippedAmbiguous > 0)
      '${_records(summary.skippedAmbiguous, 'names a transaction', 'name transactions')} '
          'another wallet here holds too, and the file doesn\'t show which wallet '
          'wrote ${summary.skippedAmbiguous == 1 ? 'the record' : 'them'}'
          '${_soSkipped(summary.skippedAmbiguous)}',
    if (summary.keptSendLabels > 0)
      '${_records(summary.keptSendLabels, 'would have', 'would have')} '
          'cleared a send\'s label, which a send keeps'
          '${_soSkipped(summary.keptSendLabels)}',
    if (summary.skippedOtherWallet > 0)
      '${_records(summary.skippedOtherWallet, 'belongs', 'belong')} '
          'to another wallet${_soSkipped(summary.skippedOtherWallet)}',
    if (summary.skippedNotStored > 0)
      '${_records(summary.skippedNotStored, 'is', 'are')} of a type '
          'Frostsnap doesn\'t store${_soSkipped(summary.skippedNotStored)}',
    if (summary.skippedUnknownType > 0)
      '${_records(summary.skippedUnknownType, 'has', 'have')} a type '
          'BIP-329 doesn\'t define${_soSkipped(summary.skippedUnknownType)}',
    if (summary.skippedMalformed > 0)
      '${summary.skippedMalformed == 1 ? '1 line wasn\'t a label record and was' : '${summary.skippedMalformed} lines weren\'t label records and were'} '
          'skipped.',
  ];
  return sentences.join(' ');
}

/// Why an import changed nothing. An import lands whole or not at all, so every refusal leaves
/// the wallet as it was.
String importErrorText(ImportLabelsError error) {
  final failed = switch (error) {
    ImportLabelsError.otherWallet => null,
    ImportLabelsError.labelsNotSaved => 'the labels',
    ImportLabelsError.freezesNotSaved => 'the frozen coins',
    ImportLabelsError.notCommitted => 'the import',
  };
  if (failed == null) {
    return 'This file belongs to another wallet, so nothing was imported.';
  }
  return 'Saving $failed failed, so no label or frozen coin changed. '
      'Try the import again.';
}

/// Whether the page that started a file flow still shows the wallet the flow started from. A
/// desktop picker leaves the app usable, so the user can switch wallets while it's open.
bool _stillShowing(BuildContext context, WalletContext started) =>
    context.mounted &&
    WalletContext.of(context)?.masterAppkey == started.masterAppkey;

/// Whether the file picker reads and writes files itself, in the app's own storage. A desktop
/// picker only names a path.
bool get _isPhone =>
    defaultTargetPlatform == TargetPlatform.android ||
    defaultTargetPlatform == TargetPlatform.iOS;

/// Warn what the file shows, then save the wallet's labels where the user picks.
Future<void> exportLabels(BuildContext context) async {
  final walletCtx = WalletContext.of(context)!;
  final walletName = walletCtx.wallet.frostKey()?.keyName() ?? '';
  final save = await showDialog<bool>(
    context: context,
    builder: (context) => AlertDialog(
      title: Text('Export labels'),
      content: ConstrainedBox(
        constraints: BoxConstraints(maxWidth: 480),
        child: Text(exportWarning),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context, false),
          child: Text('Cancel'),
        ),
        TextButton(
          onPressed: () => Navigator.pop(context, true),
          child: Text('Save'),
        ),
      ],
    ),
  );
  if (save != true || !context.mounted) return;

  final List<int> bytes;
  try {
    bytes = utf8.encode(
      await walletCtx.superWallet.exportLabels(
        coord: coord,
        masterAppkey: walletCtx.masterAppkey,
      ),
    );
  } catch (e) {
    if (context.mounted) {
      showErrorSnackbar(context, 'Exporting the labels failed. $e');
    }
    return;
  }
  final fileName = labelsFileName(walletName);
  final ios = defaultTargetPlatform == TargetPlatform.iOS;
  try {
    // The iOS picker writes a copy into the app's documents folder before its dialog shows.
    // Noting the copy first lets the next launch remove it if the app dies with the dialog open.
    if (ios) await _noteStagedExport(fileName, bytes);
    // Phones save `bytes` themselves and return where. Desktops only return a path.
    final path = await FilePicker.platform.saveFile(
      dialogTitle: 'Export labels',
      fileName: fileName,
      bytes: Uint8List.fromList(bytes),
    );
    if (path == null) return;
    // A desktop picker leaves the app usable. The file holds the wallet the export started
    // from, so nothing is written once the user has switched wallets.
    if (!_isPhone && !_stillShowing(context, walletCtx)) {
      if (context.mounted) {
        showErrorSnackbar(
          context,
          'The wallet changed while the file was being picked, so nothing was saved.',
        );
      }
      return;
    }
    if (!_isPhone) await File(path).writeAsBytes(bytes);
  } catch (e) {
    if (context.mounted) {
      showErrorSnackbar(context, 'Saving the labels failed. $e');
    }
    return;
  } finally {
    // Saved, cancelled or failed, whether or not the picker got as far as writing its copy.
    if (ios) {
      await _forgetPickerCopy(fileName, bytes);
      await forgetStagedLabelsExport();
    }
  }
  if (context.mounted) showMessageSnackbar(context, 'The labels were saved.');
}

/// Note the copy of `bytes` the iOS picker is about to write as `fileName`. A note that won't
/// write is logged and the export goes on: the copy is still removed when the picker returns.
Future<void> _noteStagedExport(String fileName, List<int> bytes) async {
  try {
    final note = await stagedExportNote();
    await note.writeAsString(
      jsonEncode({
        'file': fileName,
        'sha256': sha256.convert(bytes).toString(),
      }),
      flush: true,
    );
  } catch (e) {
    debugPrint('Failed to note the picker\'s copy of $fileName: $e');
  }
}

/// The iOS picker writes the file into the app's documents folder before the user picks where it
/// goes, and leaves it there, saved or cancelled. Removing it keeps the copy the user chose as the
/// only copy of the wallet's history. Only a file holding exactly this export is removed, so an
/// earlier file of the same name stays.
Future<void> _forgetPickerCopy(String fileName, List<int> bytes) async {
  try {
    final copy = File('${(await pickerSaveFolder()).path}/$fileName');
    if (!await copy.exists()) return;
    if (!listEquals(await copy.readAsBytes(), bytes)) return;
    await copy.delete();
  } catch (e) {
    debugPrint('Failed to remove the file picker\'s copy of $fileName: $e');
  }
}

/// Remove the copy a noted export left in the app's documents folder, for an export the app died
/// during, then the note. Runs at launch, and when an export ends. Only a file holding exactly
/// the noted export is removed, so a file of the same name that the export did not write stays.
Future<void> forgetStagedLabelsExport() async {
  try {
    final note = await stagedExportNote();
    if (!await note.exists()) return;
    final staged = jsonDecode(await note.readAsString());
    final name = staged is Map ? staged['file'] : null;
    if (name is String && !name.contains('/')) {
      final copy = File('${(await pickerSaveFolder()).path}/$name');
      if (await copy.exists() &&
          sha256.convert(await copy.readAsBytes()).toString() ==
              staged['sha256']) {
        await copy.delete();
      }
    }
    await note.delete();
  } catch (e) {
    // The user can do nothing about a copy in the app's own folder, so a failed removal is
    // logged and not shown.
    debugPrint('Failed to remove the file picker\'s copy of an export: $e');
  }
}

/// Remove the copy a phone's picker made of a file it opened, now the file is read. A copy that
/// won't go is logged: the import itself already has what it needs.
Future<void> _forgetOpenedCopy(File copy) async {
  try {
    await copy.delete();
  } catch (e) {
    debugPrint('Failed to remove the file picker\'s copy of ${copy.path}: $e');
  }
}

/// `bytes` as text, or null when they are not UTF-8.
String? decodeLabelsFile(List<int> bytes) {
  try {
    return utf8.decode(bytes);
  } on FormatException {
    return null;
  }
}

/// Open a BIP-329 file, apply it to the wallet and say what changed. A file picked after the
/// page closed is not applied, since nothing is left to say what it changed.
Future<void> importLabels(BuildContext context) async {
  final walletCtx = WalletContext.of(context)!;
  final String? text;
  try {
    final picked = await FilePicker.platform.pickFiles(
      dialogTitle: 'Import labels',
    );
    final path = picked?.files.single.path;
    if (path == null) return;
    final file = File(path);
    try {
      if (!context.mounted) return;
      text = decodeLabelsFile(await file.readAsBytes());
    } finally {
      // A phone's picker hands over its own copy of the file, in the app's storage, and
      // nothing needs the copy once the file is read.
      if (_isPhone) await _forgetOpenedCopy(file);
    }
  } catch (e) {
    if (context.mounted) {
      showErrorSnackbar(context, 'Opening the file failed. $e');
    }
    return;
  }
  if (!context.mounted) return;

  String message;
  if (!_stillShowing(context, walletCtx)) {
    message = walletChanged;
  } else if (text == null) {
    message = notUtf8;
  } else {
    try {
      final summary = await walletCtx.superWallet.importLabels(
        coord: coord,
        masterAppkey: walletCtx.masterAppkey,
        text: text,
      );
      message = importSummaryText(summary);
    } on ImportLabelsError catch (e) {
      message = importErrorText(e);
    } catch (e) {
      debugPrint('Importing labels failed: $e');
      message = importFailed;
    }
  }
  if (!context.mounted) return;
  await showDialog<void>(
    context: context,
    builder: (context) => AlertDialog(
      title: Text('Import labels'),
      content: ConstrainedBox(
        constraints: BoxConstraints(maxWidth: 480),
        child: SingleChildScrollView(child: Text(message)),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: Text('Done'),
        ),
      ],
    ),
  );
}
