import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/labels_file.dart';
import 'package:frostsnap/src/rust/api/labels.dart';

ImportSummaryFfi _summary({
  int labelsSet = 0,
  int freezesChanged = 0,
  int skippedMalformed = 0,
  int skippedNotStored = 0,
  int skippedUnknownType = 0,
  int skippedNotInWallet = 0,
  int skippedOtherWallet = 0,
  int labelsTruncated = 0,
  int addressesRevealed = 0,
  int skippedAmbiguous = 0,
  int keptSendLabels = 0,
}) => ImportSummaryFfi(
  labelsSet: labelsSet,
  freezesChanged: freezesChanged,
  skippedMalformed: skippedMalformed,
  skippedNotStored: skippedNotStored,
  skippedUnknownType: skippedUnknownType,
  skippedNotInWallet: skippedNotInWallet,
  skippedOtherWallet: skippedOtherWallet,
  labelsTruncated: labelsTruncated,
  addressesRevealed: addressesRevealed,
  skippedAmbiguous: skippedAmbiguous,
  keptSendLabels: keptSendLabels,
);

void main() {
  group('importSummaryText', () {
    test('says what changed in plain sentences', () {
      expect(
        importSummaryText(_summary(labelsSet: 12, freezesChanged: 2)),
        'The file updated 12 labels. The file froze or unfroze 2 coins.',
      );
    });

    test('uses the singular for one', () {
      expect(
        importSummaryText(_summary(labelsSet: 1, freezesChanged: 1)),
        'The file updated 1 label. The file froze or unfroze 1 coin.',
      );
    });

    test('says why records were skipped', () {
      expect(
        importSummaryText(
          _summary(
            labelsSet: 3,
            skippedMalformed: 1,
            skippedNotStored: 4,
            skippedUnknownType: 1,
            skippedNotInWallet: 2,
            skippedOtherWallet: 5,
            labelsTruncated: 1,
          ),
        ),
        'The file updated 3 labels. '
        '1 label was longer than 255 characters and was cut short. '
        '2 records name transactions, addresses or coins this wallet doesn\'t '
        'have, so they were skipped. If the wallet is still syncing, import the '
        'file again once syncing finishes. '
        '5 records belong to another wallet, so they were skipped. '
        '4 records are of a type Frostsnap doesn\'t store, so they were skipped. '
        '1 record has a type BIP-329 doesn\'t define, so the record was skipped. '
        '1 line wasn\'t a label record and was skipped.',
      );
    });

    /// An import that only marks addresses used changed the wallet, and says so.
    test('says how many addresses the file marked used', () {
      expect(
        importSummaryText(_summary(addressesRevealed: 3)),
        'The file marked 3 addresses as used.',
      );
      expect(
        importSummaryText(_summary(labelsSet: 1, addressesRevealed: 1)),
        'The file updated 1 label. The file marked 1 address as used.',
      );
    });

    test('says why a transaction or a send\'s label was left alone', () {
      expect(
        importSummaryText(
          _summary(labelsSet: 1, skippedAmbiguous: 2, keptSendLabels: 1),
        ),
        'The file updated 1 label. '
        '2 records name transactions another wallet here holds too, and the '
        'file doesn\'t show which wallet wrote them, so they were skipped. '
        '1 record would have cleared a send\'s label, which a send keeps, so '
        'the record was skipped.',
      );
    });

    test('says when the file changed nothing', () {
      expect(
        importSummaryText(_summary()),
        'The file changed nothing in this wallet.',
      );
      expect(
        importSummaryText(_summary(skippedNotInWallet: 1)),
        'The file changed nothing in this wallet. '
        '1 record names transactions, addresses or coins this wallet doesn\'t '
        'have, so the record was skipped. If the wallet is still syncing, '
        'import the file again once syncing finishes.',
      );
    });

    test('ends every sentence on a word that carries meaning', () {
      final text = importSummaryText(
        _summary(
          labelsSet: 2,
          freezesChanged: 2,
          skippedMalformed: 2,
          skippedNotStored: 2,
          skippedUnknownType: 2,
          skippedNotInWallet: 2,
          skippedOtherWallet: 2,
          labelsTruncated: 2,
          addressesRevealed: 2,
          skippedAmbiguous: 2,
          keptSendLabels: 2,
        ),
      );
      final weakEnding = RegExp(
        r"\b(it|that|this|them|one|ones|be|does|did|would|can|will|is|so|there|next|for|on|to|from|with|in|of|about|against|at|by|up|out)\.",
      );
      expect(weakEnding.hasMatch(text), isFalse, reason: text);
      expect(text, isNot(contains(';')));
    });
  });

  group('importErrorText', () {
    test('says the file belongs to another wallet', () {
      expect(
        importErrorText(ImportLabelsError.otherWallet),
        'This file belongs to another wallet, so nothing was imported.',
      );
    });

    test('names what the database refused, and that no label changed', () {
      expect(
        importErrorText(ImportLabelsError.labelsNotSaved),
        'Saving the labels failed, so no label or frozen coin changed. '
        'Try the import again.',
      );
      expect(
        importErrorText(ImportLabelsError.freezesNotSaved),
        'Saving the frozen coins failed, so no label or frozen coin changed. '
        'Try the import again.',
      );
      expect(
        importErrorText(ImportLabelsError.notCommitted),
        'Saving the import failed, so no label or frozen coin changed. '
        'Try the import again.',
      );
    });
  });

  group('labelsFileName', () {
    test('names the file after the wallet', () {
      expect(labelsFileName('Savings'), 'Savings-labels.jsonl');
    });

    test('keeps characters a file name cannot hold out of the name', () {
      expect(
        labelsFileName('Mum/Dad: "joint"'),
        'Mum-Dad- -joint--labels.jsonl',
      );
    });

    test('falls back to a plain name for a blank wallet name', () {
      expect(labelsFileName('  '), 'wallet-labels.jsonl');
    });
  });

  test('the export warning is one sentence about what the file shows', () {
    expect(
      exportWarning,
      'Anyone who opens the file can see this wallet\'s addresses, '
      'transactions, labels and frozen coins.',
    );
  });
}
