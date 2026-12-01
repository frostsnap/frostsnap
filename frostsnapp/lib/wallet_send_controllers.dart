import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/theme.dart';

const satoshisInOneBtc = 100000000;

class AddressInputController with ChangeNotifier {
  late final TextEditingController controller;
  late final BuildTxState state;

  String? _errorText;
  String? _lastSubmitted;

  AddressInputController(BuildTxState state) {
    controller = TextEditingController();
    controller.addListener(onTextEdit);
    this.state = state;
  }

  @override
  void dispose() {
    controller.dispose();
    super.dispose();
  }

  onTextEdit() {
    if (_lastSubmitted == controller.text) return;
    if (_errorText == null) return;
    _errorText = null;
    notifyListeners();
  }

  bool submit(int recipient) {
    // TODO: There is the URI thing we're not doing here.
    _lastSubmitted = controller.text;

    try {
      state.setRecipientWithUri(recipient: recipient, uri: controller.text);
    } on String catch (e) {
      _errorText = e;
      return false;
    }

    // We always notify listeners on submit (don't check for changes) for simplicity and safety.
    notifyListeners();
    return true;
  }

  String? get errorText => _errorText;
}

final defaultTextInputBorder = OutlineInputBorder(
  borderSide: BorderSide.none,
  borderRadius: BorderRadius.circular(8.0),
);

class AddressInput extends StatelessWidget {
  final AddressInputController controller;
  final InputDecoration? decoration;
  final bool autofocus;
  final Function(String)? onSubmitted;

  const AddressInput({
    super.key,
    required this.controller,
    this.decoration,
    this.autofocus = false,
    this.onSubmitted,
  });

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: Listenable.merge([controller, controller.controller]),
      builder: (context, _) {
        return TextField(
          controller: controller.controller,
          onSubmitted: onSubmitted,
          autofocus: autofocus,
          style: TextStyle(fontFamily: monospaceTextStyle.fontFamily),
          decoration: (decoration ?? InputDecoration()).copyWith(
            errorText: controller.errorText,
            suffixIcon: controller.controller.text.isEmpty
                ? null
                : IconButton(
                    onPressed: () => controller.controller.clear(),
                    icon: Icon(Icons.clear),
                  ),
          ),
          keyboardType: TextInputType.text,
          textCapitalization: TextCapitalization.none,
          autocorrect: false,
          enableIMEPersonalizedLearning: false,
          enableSuggestions: false,
          smartQuotesType: SmartQuotesType.disabled,
          smartDashesType: SmartDashesType.disabled,
          minLines: 1,
          maxLines: 4,
        );
      },
    );
  }
}

enum AmountUnit {
  satoshi(suffixText: ' sat', hintText: '0', hasDecimal: false),
  bitcoin(suffixText: ' \u20BF', hintText: '0.0', hasDecimal: true);

  const AmountUnit({
    required this.suffixText,
    required this.hintText,
    required this.hasDecimal,
  });

  final String suffixText;
  final String hintText;
  final bool hasDecimal;

  AmountDenomination get denomination => switch (this) {
    AmountUnit.satoshi => AmountDenomination.satoshi,
    AmountUnit.bitcoin => AmountDenomination.bitcoin,
  };

  TextInputFormatter get formatter {
    switch (this) {
      case AmountUnit.satoshi:
        return FilteringTextInputFormatter.digitsOnly;
      case AmountUnit.bitcoin:
        return FilteringTextInputFormatter.allow(RegExp(r'^\d*\.?\d*$'));
    }
  }
}

class AmountInputController with ChangeNotifier {
  /// Told the amount in satoshis after every edit, or `null` when there is
  /// none, so the owner (a send form, a receive request) keeps its own copy.
  final void Function(int? sats) onAmountChanged;

  AmountInputController({
    required this.onAmountChanged,
    AmountUnit unit = AmountUnit.satoshi,
    int? amount,
    String? error,
  }) : _unit = unit,
       _amount = amount,
       _textError = error {
    _textEditingController = TextEditingController();
    _textEditingController.addListener(_onTextChanged);
  }

  // The text as of the last change, so a cursor move is not taken for an edit.
  String _lastText = '';
  // True while the controller itself rewrites the text, which is not an edit.
  bool _isSettingText = false;

  void _onTextChanged() {
    final text = _textEditingController.text;
    if (text != _lastText && !_isSettingText) _isFromRequest = false;
    _lastText = text;
    amountText = text;
  }

  void _setText(String text) {
    _isSettingText = true;
    _textEditingController.text = text;
    _isSettingText = false;
  }

  @override
  void dispose() {
    _textEditingController.dispose();
    super.dispose();
  }

  late final TextEditingController _textEditingController;
  get textEditingController => _textEditingController;

  // The amount unit to use. Currently, bitcoin, satoshis are supported. Fiat support planned.
  AmountUnit _unit;
  AmountUnit get unit => _unit;
  set unit(AmountUnit value) {
    if (value == _unit) return;
    _unit = value;
    _setText(amountText);
    // Parse and report in the new unit even when the text came out the same
    // and the listener stayed quiet: this is where a kept amount comes back.
    amountText = _textEditingController.text;
    notifyListeners();
  }

  // Bitcoin amount in satoshis. The `null` value means user has not yet provided any input.
  int? _amount;
  int? get amount => _amount;
  set amount(int? v) {
    _amount = v;
    _setText(amountText);
    notifyListeners();
  }

  // The BIP21 request whose amount last filled the field.
  String? _request;
  bool _isFromRequest = false;

  /// Whether the field shows a request's amount the user has not edited.
  bool get isFromRequest => _isFromRequest;

  /// Whether [request] is the one whose amount last filled the field.
  bool isSameRequest(String request) => request == _request;

  /// Fill the field with the amount a BIP21 [request] asks for.
  void fillFromRequest(String request, int sats) {
    _request = request;
    amount = sats;
    _isFromRequest = true;
    // Setting the text reports only when it changes; the owner hears anyway.
    onAmountChanged(sats);
  }

  /// Forget the request that filled the field, so pasting it again fills
  /// the field again. The amount it put there stays.
  void forgetRequest() => _request = null;

  /// Empty the field and forget the request that filled it.
  void clear() {
    _request = null;
    _isFromRequest = false;
    amount = null;
    onAmountChanged(null);
  }

  /// Report the field's amount again, for when the owner's copy was replaced.
  /// A field showing an error reports no amount, since the one it keeps is
  /// stale and the owner's copy may now hold something else.
  void reportAmount() => onAmountChanged(error == null ? _amount : null);

  // Error that can be set externally, and cleared with `null`. Any edit clears
  // it too, before `onAmountChanged` runs, so that callback can set it again.
  String? _customError;
  set customError(String? value) {
    if (value == _customError) return;
    _customError = value;
    notifyListeners();
  }

  // Error string for when user input is not a valid bitcoin/satoshi amount.
  String? _textError;
  // Error string for when amount specified surpasses available.
  String? _availableError;
  String? get error {
    if (_textEditingController.text.isEmpty) return null;
    if (_textError != null) return _textError;
    if (_availableError != null) return _availableError;
    if (_customError != null) return _customError;
    return null;
  }

  /// Switch to the next [unit].
  nextUnit() {
    unit = switch (_unit) {
      AmountUnit.satoshi => AmountUnit.bitcoin,
      AmountUnit.bitcoin => AmountUnit.satoshi,
    };
  }

  /// Amount as a text representation.
  String get amountText {
    if (_amount == null) return '';
    switch (_unit) {
      case AmountUnit.satoshi:
        return _amount.toString();
      case AmountUnit.bitcoin:
        return (_amount! / satoshisInOneBtc)
            .toStringAsFixed(8)
            // Remove trailing zeros and/or a trailing dot, but preserve significant digits
            .replaceAllMapped(
              RegExp(r'(\.[0-9]*?[1-9])0+$'),
              (match) => match.group(1)!,
            );
    }
  }

  /// Update state by applying an [text] from user input.
  set amountText(String text) {
    if (text.isEmpty) {
      _amount = null;
      _textError = null;
      _customError = null;
      onAmountChanged(null);
      notifyListeners();
      return;
    }

    int? newAmount;
    String? newError;

    try {
      newAmount = parseAmount(text: text, denomination: _unit.denomination);
      newError = null;
    } on ParseAmountError catch (e) {
      newAmount = _amount;
      newError = switch (e) {
        ParseAmountError.tooPrecise => 'Too many decimal places.',
        ParseAmountError.tooLarge => 'Amount is too large.',
        ParseAmountError.invalid => switch (_unit) {
          AmountUnit.satoshi => 'Invalid satoshi amount.',
          AmountUnit.bitcoin => 'Invalid bitcoin amount.',
        },
      };
    }

    var isChanged = newError != _textError || _customError != null;
    // The field keeps the last good amount through a parse error, so a unit
    // switch can still show it, but the owner hears "no amount".
    _amount = newAmount;
    _textError = newError;
    _customError = null;
    // Last, so the callback sees this edit's state and may set customError.
    onAmountChanged(newError == null ? newAmount : null);
    if (isChanged) notifyListeners();
  }
}

class AmountInput extends StatelessWidget {
  final AmountInputController model;
  final void Function(String)? onSubmitted;
  final InputDecoration? decoration;

  const AmountInput({
    super.key,
    required this.model,
    this.decoration,
    this.onSubmitted,
  });

  onUnitButtonPressed() => model.nextUnit();

  // The field keeps the last good amount through a parse error, so a submit
  // then would go ahead with an amount the field no longer shows.
  void _submitIfValid(String text) {
    if (model.error == null) onSubmitted?.call(text);
  }

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: model,
      builder: (context, child) => TextField(
        controller: model.textEditingController,
        style: TextStyle(fontFamily: monospaceTextStyle.fontFamily),
        decoration: (decoration ?? InputDecoration()).copyWith(
          error: model.error != null ? Text(model.error!) : null,
          suffixIcon: TextButton.icon(
            onPressed: onUnitButtonPressed,
            iconAlignment: IconAlignment.end,
            icon: Icon(
              Icons.swap_vert,
              color: Theme.of(context).colorScheme.onSurfaceVariant,
            ),
            label: Text(
              model.unit.suffixText.trim(),
              style: TextStyle(
                color: Theme.of(context).colorScheme.onSurfaceVariant,
              ),
            ),
          ),
          border: defaultTextInputBorder,
        ),
        keyboardType: TextInputType.numberWithOptions(
          signed: false,
          decimal: model.unit.hasDecimal,
        ),
        inputFormatters: [model.unit.formatter],
        autofocus: true,
        onSubmitted: onSubmitted == null ? null : _submitIfValid,
      ),
    );
  }
}

/// Whether the amount step may continue. The form must hold a valid amount,
/// and the field must not show an error: after a parse error the form still
/// holds the last good amount, not the one on screen. Send Max hides the
/// field, so its error does not count then.
bool canConfirmAmount({
  required int? formAmount,
  required bool isSendMax,
  required String? fieldError,
}) => formAmount != null && (isSendMax || fieldError == null);
