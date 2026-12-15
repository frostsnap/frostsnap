import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/theme.dart';

/// The longest label the wallet keeps: BIP-329's suggested 255, counted the way the wallet counts
/// it, in Unicode code points, so a label the field accepts is one the wallet stores.
const maxLabelChars = 255;

// The wallet's rule for a label, character for character (see `one_line` and `stored_label` in
// frostsnap_coordinator's labels.rs), so the field shows exactly what gets stored.

/// Rust's `char::is_whitespace`.
const _space =
    '\t\n\x0B\f\r \x85\xA0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000';

/// A line break: a control character, tabs included, or a line or paragraph separator.
const _break = '\x00-\x1F\x7F-\x9F\u2028\u2029';

/// Unicode's Default_Ignorable_Code_Point property: format characters, variation selectors,
/// fillers and tags, which show nothing on their own and stay inside a label.
const _ignorable =
    '\u00AD\u034F\u061C\u115F\u1160\u17B4\u17B5\u180B-\u180F\u200B-\u200F'
    '\u202A-\u202E\u2060-\u206F\u3164\uFE00-\uFE0F\uFEFF\uFFA0\uFFF0-\uFFF8'
    '\u{1BCA0}-\u{1BCA3}\u{1D173}-\u{1D17A}\u{E0000}-\u{E0FFF}';

/// A line break, with the spaces and other breaks around it.
final _lineBreak = RegExp('[$_space$_break]*[$_break][$_space$_break]*');

final _invisible = RegExp('^[$_space$_break$_ignorable]*\$', unicode: true);

/// Whether `text` holds something a person can read: a character that is not a space, a control
/// character or a default ignorable character. A label needs one, as the wallet requires.
bool hasVisibleText(String text) => !_invisible.hasMatch(text);

/// Turns a pasted line break, tab or other control character, with the spaces around it, into
/// one space. A label shows on one line everywhere, and the wallet stores the space in its place.
final _oneLine = FilteringTextInputFormatter.deny(
  _lineBreak,
  replacementString: ' ',
);

/// Cuts a label at [maxLabelChars] code points. Flutter's own limit counts what the eye sees as
/// one character, which lets an emoji sequence past the wallet's limit. Only a label over the
/// limit is trimmed first, as the wallet trims labels before counting, so spaces around it never
/// cost the label its last characters. A label within the limit keeps its spaces while the user
/// types.
final _withinLimit = TextInputFormatter.withFunction((oldValue, newValue) {
  if (newValue.text.runes.length <= maxLabelChars) return newValue;
  final runes = newValue.text.trim().runes;
  final text = String.fromCharCodes(runes.take(maxLabelChars));
  return TextEditingValue(
    text: text,
    selection: TextSelection.collapsed(offset: text.length),
  );
});

/// How much of the page under the field scrolls into view with the field: enough for the
/// buttons a label unlocks, which sit just below the field, so the keyboard never hides them.
const _scrollPadding = EdgeInsets.fromLTRB(20, 20, 20, 96);

/// Where the user writes a label: one line titled Label, at most [maxLabelChars] long.
class LabelField extends StatelessWidget {
  final TextEditingController controller;
  final ValueChanged<String>? onChanged;
  final bool autofocus;

  /// Shown while the field is empty: the label the record inherits, when it has none of its
  /// own.
  final String? hint;

  const LabelField({
    super.key,
    required this.controller,
    this.onChanged,
    this.autofocus = false,
    this.hint,
  });

  @override
  Widget build(BuildContext context) {
    return TextField(
      controller: controller,
      onChanged: onChanged,
      autofocus: autofocus,
      // Labels name the people and businesses the user deals with, which a keyboard has no
      // business learning.
      enableIMEPersonalizedLearning: false,
      // Not `maxLines: 1`: a single-line field drops a pasted line break, which glues the words
      // either side of it together. A long label wraps instead of scrolling out of sight.
      minLines: 1,
      maxLines: 3,
      keyboardType: TextInputType.text,
      textInputAction: TextInputAction.done,
      scrollPadding: _scrollPadding,
      textCapitalization: TextCapitalization.sentences,
      inputFormatters: [_oneLine, _withinLimit],
      decoration: InputDecoration(
        labelText: 'Label',
        hintText: hint,
        border: OutlineInputBorder(borderRadius: BorderRadius.circular(8.0)),
      ),
    );
  }
}

/// Ask for a new label for the record `title` names, starting from its own label, `current`.
/// A record with no label of its own shows the label it inherits, `inherited`, as the hint, so
/// clearing the field leaves the record showing exactly the hint. Saves what the user confirms
/// through `save`, where an empty label clears the record's own label, and says so when the
/// wallet refuses the label. Cancelling saves nothing.
///
/// A `required` label is replace-only: Save waits for one with something visible in it, so the
/// record's label can change but never go.
Future<void> editLabel(
  BuildContext context, {
  required String title,
  String? current,
  String? inherited,
  bool required = false,
  required void Function(String label) save,
}) async {
  final label = await showDialog<String>(
    context: context,
    builder: (context) => _LabelEditor(
      title: title,
      current: current,
      hint: current == null ? inherited : null,
      required: required,
    ),
  );
  if (label == null || !context.mounted) return;
  try {
    save(label);
  } catch (e) {
    showErrorSnackbar(
      context,
      'Saving the label failed. ${displayExceptionMessage(e)}',
    );
  }
}

/// How wide the label editor is wherever there is room for it.
const _editorWidth = 400.0;

class _LabelEditor extends StatefulWidget {
  final String title;
  final String? current;
  final String? hint;
  final bool required;

  const _LabelEditor({
    required this.title,
    this.current,
    this.hint,
    required this.required,
  });

  @override
  State<_LabelEditor> createState() => _LabelEditorState();
}

class _LabelEditorState extends State<_LabelEditor> {
  late final controller = TextEditingController(text: widget.current);

  @override
  void dispose() {
    controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return AlertDialog(
      title: Text(widget.title),
      // A fixed width, which the dialog narrows on a phone. A dialog sizes to its content, so
      // without one the editor would widen with every keystroke on a desktop.
      content: SizedBox(
        width: _editorWidth,
        child: LabelField(
          controller: controller,
          autofocus: true,
          hint: widget.hint,
          onChanged: (_) => setState(() {}),
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('Cancel'),
        ),
        TextButton(
          onPressed: widget.required && !hasVisibleText(controller.text)
              ? null
              : () => Navigator.pop(context, controller.text.trim()),
          child: const Text('Save'),
        ),
      ],
    );
  }
}
