use crate::{
    palette::PALETTE, prelude::*, DefaultTextStyle, Frac, Padding, ProgressIndicator, FONT_MED,
    FONT_SMALL,
};
use alloc::boxed::Box;
use embedded_graphics::text::Alignment;

#[derive(frostsnap_macros::Widget)]
pub struct EraseProgress {
    #[widget_delegate]
    widget: Box<Column<(Text, Padding<ProgressIndicator>)>>,
}

impl EraseProgress {
    pub fn new(progress: Frac) -> Self {
        let title = Text::new(
            "Erasing...",
            DefaultTextStyle::new(FONT_MED, PALETTE.on_background),
        )
        .with_alignment(Alignment::Center);

        let mut progress_indicator = ProgressIndicator::new();
        progress_indicator.set_progress(progress);

        let padded_progress = Padding::symmetric(20, 0, progress_indicator);

        let widget = Column::new((title, padded_progress))
            .with_main_axis_alignment(MainAxisAlignment::SpaceEvenly);

        Self {
            widget: Box::new(widget),
        }
    }

    pub fn update_progress(&mut self, progress: Frac) {
        self.widget.children.1.child.set_progress(progress);
    }
}

/// Shown when the erase is done but the device is still waiting for the app to read that it is
/// resetting. An app that has stopped reading may never do so, and unplugging is then the way out.
#[derive(frostsnap_macros::Widget)]
pub struct EraseComplete {
    #[widget_delegate]
    widget: Box<Column<(Text, Text)>>,
}

impl EraseComplete {
    pub fn new() -> Self {
        let title = Text::new(
            "Erased",
            DefaultTextStyle::new(FONT_MED, PALETTE.on_background),
        )
        .with_alignment(Alignment::Center);

        let hint = Text::new(
            "You can unplug\nthis device.",
            DefaultTextStyle::new(FONT_SMALL, PALETTE.text_secondary),
        )
        .with_alignment(Alignment::Center);

        let widget =
            Column::new((title, hint)).with_main_axis_alignment(MainAxisAlignment::SpaceEvenly);

        Self {
            widget: Box::new(widget),
        }
    }
}

impl Default for EraseComplete {
    fn default() -> Self {
        Self::new()
    }
}
