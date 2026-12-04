use crate::{
    palette::PALETTE, prelude::*, DefaultTextStyle, HoldToConfirm, FONT_LARGE, FONT_MED,
    FONT_SMALL, HOLD_TO_CONFIRM_TIME_SHORT_MS,
};
use alloc::{format, string::String};
use embedded_graphics::{geometry::Size, pixelcolor::Rgb565, prelude::*, text::Alignment};

/// Asks the user to approve a health check. Deliberately shows nothing a spend would (no amount,
/// address or fee) so it can't be mistaken for one.
pub struct HealthCheckConfirm {
    hold_to_confirm: HoldToConfirm<Column<(Text, Text, Column<(Text, Text)>)>>,
}

impl HealthCheckConfirm {
    pub fn new(key_name: String, share_index: u16) -> Self {
        let title = Text::new(
            "Health check",
            DefaultTextStyle::new(FONT_LARGE, PALETTE.on_background),
        )
        .with_alignment(Alignment::Center);

        let explanation = Text::new(
            "Proves this device\ncan sign.\nMoves no funds.",
            DefaultTextStyle::new(FONT_SMALL, PALETTE.text_secondary),
        )
        .with_alignment(Alignment::Center);

        let key_name = Text::new(
            key_name,
            DefaultTextStyle::new(FONT_MED, PALETTE.on_surface_variant),
        )
        .with_alignment(Alignment::Center);
        let key_index = Text::new(
            format!("Key #{share_index}"),
            DefaultTextStyle::new(FONT_SMALL, PALETTE.text_secondary),
        )
        .with_alignment(Alignment::Center);
        let key =
            Column::new((key_name, key_index)).with_main_axis_alignment(MainAxisAlignment::Start);

        let content = Column::new((title, explanation, key))
            .with_main_axis_alignment(MainAxisAlignment::SpaceEvenly);

        Self {
            hold_to_confirm: HoldToConfirm::new(HOLD_TO_CONFIRM_TIME_SHORT_MS, content),
        }
    }

    pub fn is_confirmed(&self) -> bool {
        self.hold_to_confirm.is_confirmed()
    }

    pub fn is_finished(&self) -> bool {
        self.hold_to_confirm.is_finished()
    }
}

impl crate::DynWidget for HealthCheckConfirm {
    fn set_constraints(&mut self, max_size: Size) {
        self.hold_to_confirm.set_constraints(max_size)
    }

    fn sizing(&self) -> crate::Sizing {
        self.hold_to_confirm.sizing()
    }

    fn handle_touch(
        &mut self,
        point: Point,
        current_time: crate::Instant,
        lift_up: bool,
    ) -> Option<crate::KeyTouch> {
        self.hold_to_confirm
            .handle_touch(point, current_time, lift_up)
    }

    fn handle_vertical_drag(&mut self, prev_y: Option<u32>, new_y: u32, is_release: bool) {
        self.hold_to_confirm
            .handle_vertical_drag(prev_y, new_y, is_release)
    }

    fn force_full_redraw(&mut self) {
        self.hold_to_confirm.force_full_redraw()
    }
}

impl crate::Widget for HealthCheckConfirm {
    type Color = Rgb565;

    // Not derived: the device's WidgetTree::draw inlines every screen's draw into one frame, and
    // this one would add ~700 B to a frame that is already close to the stack budget.
    #[inline(never)]
    fn draw<D>(
        &mut self,
        target: &mut crate::SuperDrawTarget<D, Self::Color>,
        current_time: crate::Instant,
    ) -> Result<(), D::Error>
    where
        D: DrawTarget<Color = Self::Color>,
    {
        self.hold_to_confirm.draw(target, current_time)
    }
}
