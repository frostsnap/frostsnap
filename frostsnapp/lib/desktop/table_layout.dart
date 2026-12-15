import 'dart:math' show max;

import 'package:flutter/material.dart';

/// The text size the fixed column widths were measured at.
const _measuredAt = 14.0;

/// How much wider a table's fixed columns get with the user's text size, so
/// their labels still fit at large text. Never narrower than measured.
double columnScale(BuildContext context) =>
    max(1.0, MediaQuery.textScalerOf(context).scale(_measuredAt) / _measuredAt);

/// An amount in a table cell. One too long for its column scales down to
/// fit, so an amount never loses a digit.
class FittedAmount extends StatelessWidget {
  final Widget child;

  const FittedAmount({super.key, required this.child});

  @override
  Widget build(BuildContext context) => FittedBox(
    fit: BoxFit.scaleDown,
    alignment: AlignmentDirectional.centerEnd,
    child: child,
  );
}

/// Lays a table out at [minWidth] or wider, and scrolls it sideways when the
/// space is narrower, as with large text in a small window, rather than
/// squeeze a column. Crossing [minWidth] keeps the table's own state, such
/// as how far down it is scrolled.
class ScrollsWhenNarrow extends StatefulWidget {
  final double minWidth;
  final Widget child;

  const ScrollsWhenNarrow({
    super.key,
    required this.minWidth,
    required this.child,
  });

  @override
  State<ScrollsWhenNarrow> createState() => _ScrollsWhenNarrowState();
}

class _ScrollsWhenNarrowState extends State<ScrollsWhenNarrow> {
  final _scroll = ScrollController();
  final _table = GlobalKey();

  @override
  void dispose() {
    _scroll.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => LayoutBuilder(
    builder: (context, constraints) {
      final table = KeyedSubtree(key: _table, child: widget.child);
      // Only when needed: a scroll view would take every click in the
      // table, and a click on empty space should close a row's menu.
      if (constraints.maxWidth >= widget.minWidth) return table;
      return Scrollbar(
        controller: _scroll,
        child: SingleChildScrollView(
          controller: _scroll,
          scrollDirection: Axis.horizontal,
          child: SizedBox(
            width: widget.minWidth,
            height: constraints.maxHeight,
            child: table,
          ),
        ),
      );
    },
  );
}

/// [top] over [fill], which takes the height left over. When large text or a
/// short window leaves [fill] less than [minFillHeight], the whole page
/// scrolls instead, so [fill] never shrinks to nothing.
class ScrollsWhenShort extends StatelessWidget {
  final List<Widget> top;
  final Widget fill;
  final double minFillHeight;

  const ScrollsWhenShort({
    super.key,
    required this.top,
    required this.fill,
    required this.minFillHeight,
  });

  @override
  Widget build(BuildContext context) => CustomScrollView(
    slivers: [
      for (final widget in top) SliverToBoxAdapter(child: widget),
      SliverLayoutBuilder(
        builder: (context, constraints) {
          // What the page leaves below [top], however far it is scrolled.
          final left =
              constraints.viewportMainAxisExtent -
              constraints.precedingScrollExtent;
          return SliverToBoxAdapter(
            child: SizedBox(height: max(left, minFillHeight), child: fill),
          );
        },
      ),
    ],
  );
}
