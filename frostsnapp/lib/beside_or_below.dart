import 'dart:math' as math;

import 'package:flutter/rendering.dart';
import 'package:flutter/widgets.dart';

/// Puts [end] beside [start], at the end of the line, while it fits there. [start] wraps to make
/// room, but never inside a word. When [end] doesn't fit beside [start]'s longest word, as at
/// large text sizes on a phone, it goes on its own line below [start].
///
/// A Row would squeeze [start] until its words broke, or overflow. A ListTile's leading or
/// trailing widget that is too wide fails the whole tile.
///
/// The decision rests on [start]'s minimum intrinsic width. A Row lays out its inflexible
/// children at full width whatever that minimum says, so a Row [start] should keep to one word
/// beside Flexible children, as a label with a chip does.
class BesideOrBelow extends MultiChildRenderObjectWidget {
  BesideOrBelow({
    super.key,
    required Widget start,
    required Widget end,
    this.spacing = 0,
  }) : assert(spacing >= 0),
       super(children: [start, end]);

  /// The least room between [start] and [end] when they share a line.
  final double spacing;

  @override
  RenderObject createRenderObject(BuildContext context) => _RenderBesideOrBelow(
    spacing: spacing,
    textDirection: Directionality.of(context),
  );

  @override
  void updateRenderObject(
    BuildContext context,
    _RenderBesideOrBelow renderObject,
  ) {
    renderObject
      ..spacing = spacing
      ..textDirection = Directionality.of(context);
  }
}

class _ParentData extends ContainerBoxParentData<RenderBox> {}

/// This box's size, and the constraints and offset each child gets.
typedef _Plan = ({
  Size size,
  (BoxConstraints, Offset) start,
  (BoxConstraints, Offset) end,
});

class _RenderBesideOrBelow extends RenderBox
    with
        ContainerRenderObjectMixin<RenderBox, _ParentData>,
        RenderBoxContainerDefaultsMixin<RenderBox, _ParentData> {
  _RenderBesideOrBelow({
    required double spacing,
    required TextDirection textDirection,
  }) : _spacing = spacing,
       _textDirection = textDirection;

  double _spacing;
  set spacing(double value) {
    if (value == _spacing) return;
    _spacing = value;
    markNeedsLayout();
  }

  TextDirection _textDirection;
  set textDirection(TextDirection value) {
    if (value == _textDirection) return;
    _textDirection = value;
    markNeedsLayout();
  }

  RenderBox get _start => firstChild!;
  RenderBox get _end => lastChild!;

  @override
  void setupParentData(RenderBox child) {
    if (child.parentData is! _ParentData) child.parentData = _ParentData();
  }

  double get _startMinWidth => _start.getMinIntrinsicWidth(double.infinity);
  double get _endWidth => _end.getMaxIntrinsicWidth(double.infinity);

  bool _fitsBeside(double width) =>
      _startMinWidth + _spacing + _endWidth <= width;

  /// The width to lay out in: all of it, or one line's worth when nothing bounds it.
  double _widthFor(BoxConstraints constraints) => constraints.hasBoundedWidth
      ? constraints.maxWidth
      : constraints.constrainWidth(
          _start.getMaxIntrinsicWidth(double.infinity) + _spacing + _endWidth,
        );

  /// Sizes both children with [layoutChild] and works out where each goes and how big this box
  /// is. Real layout, dry layout and the dry baseline all follow the same plan.
  _Plan _plan(BoxConstraints constraints, ChildLayouter layoutChild) {
    final width = _widthFor(constraints);
    final rtl = _textDirection == TextDirection.rtl;
    double startX(Size child) => rtl ? width - child.width : 0;
    double endX(Size child) => rtl ? 0 : width - child.width;

    if (_fitsBeside(width)) {
      // An end that would fill whatever it's given still leaves start its longest word.
      final endConstraints = BoxConstraints(
        maxWidth: width - _spacing - _startMinWidth,
      );
      final end = layoutChild(_end, endConstraints);
      final startConstraints = BoxConstraints(
        maxWidth: width - _spacing - end.width,
      );
      final start = layoutChild(_start, startConstraints);
      final height = math.max(start.height, end.height);
      return (
        size: constraints.constrain(Size(width, height)),
        start: (
          startConstraints,
          Offset(startX(start), (height - start.height) / 2),
        ),
        end: (endConstraints, Offset(endX(end), (height - end.height) / 2)),
      );
    }

    final childConstraints = BoxConstraints(maxWidth: width);
    final start = layoutChild(_start, childConstraints);
    final end = layoutChild(_end, childConstraints);
    return (
      size: constraints.constrain(Size(width, start.height + end.height)),
      start: (childConstraints, Offset(startX(start), 0)),
      end: (childConstraints, Offset(startX(end), start.height)),
    );
  }

  @override
  void performLayout() {
    final plan = _plan(constraints, ChildLayoutHelper.layoutChild);
    (_start.parentData! as _ParentData).offset = plan.start.$2;
    (_end.parentData! as _ParentData).offset = plan.end.$2;
    size = plan.size;
  }

  @override
  Size computeDryLayout(BoxConstraints constraints) =>
      _plan(constraints, ChildLayoutHelper.dryLayoutChild).size;

  @override
  double? computeDryBaseline(
    BoxConstraints constraints,
    TextBaseline baseline,
  ) {
    final plan = _plan(constraints, ChildLayoutHelper.dryLayoutChild);
    for (final (child, (childConstraints, offset)) in [
      (_start, plan.start),
      (_end, plan.end),
    ]) {
      final distance = child.getDryBaseline(childConstraints, baseline);
      if (distance != null) return distance + offset.dy;
    }
    return null;
  }

  // The children get no height limit in layout, so their widths are measured without one too.
  @override
  double computeMinIntrinsicWidth(double height) =>
      math.max(_startMinWidth, _end.getMinIntrinsicWidth(double.infinity));

  @override
  double computeMaxIntrinsicWidth(double height) =>
      _start.getMaxIntrinsicWidth(double.infinity) + _spacing + _endWidth;

  @override
  double computeMinIntrinsicHeight(double width) => _plan(
    BoxConstraints(maxWidth: width),
    ChildLayoutHelper.dryLayoutChild,
  ).size.height;

  @override
  double computeMaxIntrinsicHeight(double width) =>
      computeMinIntrinsicHeight(width);

  @override
  double? computeDistanceToActualBaseline(TextBaseline baseline) =>
      defaultComputeDistanceToFirstActualBaseline(baseline);

  @override
  void paint(PaintingContext context, Offset offset) =>
      defaultPaint(context, offset);

  @override
  bool hitTestChildren(BoxHitTestResult result, {required Offset position}) =>
      defaultHitTestChildren(result, position: position);
}
