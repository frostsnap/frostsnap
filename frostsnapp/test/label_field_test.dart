import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/label_field.dart';

/// The cases the wallet's own rule is tested against too (`stored_label` in frostsnap_coordinator's
/// labels.rs), so the field and the wallet can't disagree on what counts as something to read.
const _cases =
    '../frostsnap_coordinator/tests/fixtures/labels/visible-text.json';

void main() {
  test('a label needs a character that shows, as the wallet requires', () {
    final cases = jsonDecode(File(_cases).readAsStringSync()) as List;
    expect(cases, isNotEmpty);
    for (final c in cases.cast<Map<String, dynamic>>()) {
      expect(
        hasVisibleText(c['text'] as String),
        c['visible'],
        reason: '${c['why']} (${jsonEncode(c['text'])})',
      );
    }
  });
}
