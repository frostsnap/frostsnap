import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/theme.dart';
import 'package:pretty_qr_code/pretty_qr_code.dart';

/// The receive QR code, with the requested amount under it so the payer sees
/// what the code asks for.
///
/// The code takes the largest square the window leaves after the amount and
/// Done, at any text size, but never less than a scannable minimum; when
/// that does not fit, the dialog scrolls, so Done is always reachable.
/// Closes with `true` when the user taps Done.
class ReceiveQrDialog extends StatelessWidget {
  /// What the code encodes: an address or a BIP21 request.
  final String data;
  final RequestedAmount? amount;

  const ReceiveQrDialog({super.key, required this.data, this.amount});

  static const _maxWidth = 580.0;
  static const _padding = 16.0;
  static const _spacing = 20.0;

  /// Smaller codes get hard to scan; a window too short for this scrolls.
  static const _minQrSide = 160.0;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context).copyWith(
      colorScheme: ColorScheme.fromSeed(
        brightness: Brightness.light,
        seedColor: seedColor,
      ),
    );
    return Theme(
      data: theme,
      child: PopScope(
        canPop: false,
        child: Dialog(
          child: ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: _maxWidth),
            child: LayoutBuilder(
              builder: (context, constraints) => SingleChildScrollView(
                padding: const EdgeInsets.all(_padding),
                child: _QrAboveRest(
                  maxHeight: constraints.maxHeight - 2 * _padding,
                  minQrSide: _minQrSide,
                  spacing: _spacing,
                  qr: _qr(),
                  rest: _rest(context),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }

  /// The amount line and Done.
  Widget _rest(BuildContext context) {
    final theme = Theme.of(context);
    final amount = this.amount;
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      spacing: _spacing,
      children: [
        // Shown even when Hide balance is on: it is the payer's request, not
        // the wallet's balance, and the code carries it in the clear anyway.
        if (amount != null)
          Text(
            amount.text,
            textAlign: TextAlign.center,
            // The dialog swaps in a light colour scheme but keeps the app's
            // dark text theme, so the colour must be set here.
            style: theme.textTheme.headlineSmall?.copyWith(
              color: theme.colorScheme.onSurface,
            ),
          ),
        FilledButton(
          onPressed: () => Navigator.pop(context, true),
          child: const Text('Done'),
        ),
      ],
    );
  }

  /// Sizes itself to the largest square it is given, on a white quiet zone
  /// four modules wide, as QR readers expect. The code is static while
  /// shown, so it gets a layer of its own.
  Widget _qr() => RepaintBoundary(
    child: PrettyQrView(
      qrImage: QrImage(
        QrCode.fromData(
          // the BIP recommends uppercasing the the string before going into the QR
          // so it can pack it more efficiently but it doesn't seem to make too much
          // difference.
          data: data,
          errorCorrectLevel: QrErrorCorrectLevel.M,
        ),
      ),
      decoration: const PrettyQrDecoration(
        background: Colors.white,
        quietZone: PrettyQrQuietZone.modules(4),
      ),
    ),
  );
}

/// Lays out [qr] above [rest]. The code gets the largest square that leaves
/// room for [rest] within [maxHeight], measured at the real text size, but
/// never less than [minQrSide], unless the width or [maxHeight] itself is
/// smaller: the code is always visible whole. It is exactly as tall as it
/// needs, so the scroll view around it scrolls only when the code and
/// [rest] do not fit together.
class _QrAboveRest extends MultiChildRenderObjectWidget {
  final double maxHeight;
  final double minQrSide;
  final double spacing;

  _QrAboveRest({
    required this.maxHeight,
    required this.minQrSide,
    required this.spacing,
    required Widget qr,
    required Widget rest,
  }) : super(children: [qr, rest]);

  @override
  RenderObject createRenderObject(BuildContext context) => _RenderQrAboveRest()
    ..maxHeight = maxHeight
    ..minQrSide = minQrSide
    ..spacing = spacing;

  @override
  void updateRenderObject(
    BuildContext context,
    _RenderQrAboveRest renderObject,
  ) => renderObject
    ..maxHeight = maxHeight
    ..minQrSide = minQrSide
    ..spacing = spacing;
}

class _QrAboveRestParentData extends ContainerBoxParentData<RenderBox> {}

class _RenderQrAboveRest extends RenderBox
    with
        ContainerRenderObjectMixin<RenderBox, _QrAboveRestParentData>,
        RenderBoxContainerDefaultsMixin<RenderBox, _QrAboveRestParentData> {
  double _maxHeight = double.infinity;
  set maxHeight(double value) {
    if (value == _maxHeight) return;
    _maxHeight = value;
    markNeedsLayout();
  }

  double _minQrSide = 0;
  set minQrSide(double value) {
    if (value == _minQrSide) return;
    _minQrSide = value;
    markNeedsLayout();
  }

  double _spacing = 0;
  set spacing(double value) {
    if (value == _spacing) return;
    _spacing = value;
    markNeedsLayout();
  }

  @override
  void setupParentData(RenderBox child) {
    if (child.parentData is! _QrAboveRestParentData) {
      child.parentData = _QrAboveRestParentData();
    }
  }

  @override
  void performLayout() {
    final width = constraints.maxWidth;
    final qr = firstChild!;
    final rest = childAfter(qr)!;
    rest.layout(BoxConstraints.tightFor(width: width), parentUsesSize: true);
    final room = _maxHeight - _spacing - rest.size.height;
    // The minimum yields to the visible width and height: a code a scanner
    // cannot see whole in one frame is no use at any size.
    final side = [
      width,
      _maxHeight,
      math.max(room, _minQrSide),
    ].reduce(math.min).clamp(0.0, double.infinity);
    qr.layout(BoxConstraints.tight(Size.square(side)));
    (qr.parentData! as _QrAboveRestParentData).offset = Offset(
      (width - side) / 2,
      0,
    );
    (rest.parentData! as _QrAboveRestParentData).offset = Offset(
      0,
      side + _spacing,
    );
    size = constraints.constrain(
      Size(width, side + _spacing + rest.size.height),
    );
  }

  @override
  void paint(PaintingContext context, Offset offset) =>
      defaultPaint(context, offset);

  @override
  bool hitTestChildren(BoxHitTestResult result, {required Offset position}) =>
      defaultHitTestChildren(result, position: position);
}
