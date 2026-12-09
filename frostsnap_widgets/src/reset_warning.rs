use crate::{
    gray4_style::Gray4TextStyle, palette::PALETTE, prelude::*, GrayToAlpha, Image, PageSlider,
};
use embedded_graphics::{
    geometry::Size,
    pixelcolor::{Gray8, Rgb565},
};
use tinybmp::Bmp;

type Line = Text<Gray4TextStyle>;

#[derive(Clone, frostsnap_macros::Widget)]
pub struct ResetWarningPage {
    #[widget_delegate]
    center: Center<
        Column<(
            Row<(Image<GrayToAlpha<Bmp<'static, Gray8>, Rgb565>>, Line)>,
            Column<(Line, Line, Line, Line)>,
        )>,
    >,
}

impl ResetWarningPage {
    fn new() -> Self {
        let icon = Image::new(GrayToAlpha::new(
            Bmp::<Gray8>::from_slice(crate::icons::WARNING_ICON)
                .expect("Failed to load warning BMP"),
            PALETTE.warning,
        ));
        let title = Text::new(
            "Reset by computer!",
            Gray4TextStyle::new(&frostsnap_fonts::NOTO_SANS_18_MEDIUM, PALETTE.warning),
        );
        let title_row = Row::builder()
            .push(icon)
            .gap(4)
            .push(title)
            .with_main_axis_alignment(MainAxisAlignment::Center)
            .with_cross_axis_alignment(CrossAxisAlignment::End);

        let line = |s: &str| {
            Text::new(
                s,
                Gray4TextStyle::new(
                    &frostsnap_fonts::NOTO_SANS_17_REGULAR,
                    PALETTE.on_background,
                ),
            )
        };
        let body = Column::new((
            line("If this happens"),
            line("frequently do not use"),
            line("this device and contact"),
            line("frostsnap support"),
        ))
        .with_cross_axis_alignment(CrossAxisAlignment::Center);

        let column = Column::builder()
            .push(title_row)
            .gap(16)
            .push(body)
            .with_main_axis_alignment(MainAxisAlignment::Center)
            .with_cross_axis_alignment(CrossAxisAlignment::Center);

        Self {
            center: Center::new(column),
        }
    }
}

#[derive(frostsnap_macros::Widget)]
pub struct ResetWarning {
    #[widget_delegate]
    page_slider: PageSlider<(ResetWarningPage, SizedBox<Rgb565>)>,
}

impl ResetWarning {
    pub fn new() -> Self {
        let mut page_slider =
            PageSlider::new((ResetWarningPage::new(), SizedBox::new(Size::zero())));
        page_slider.enable_swipe_up_chevron();
        Self { page_slider }
    }

    pub fn is_dismissed(&self) -> bool {
        self.page_slider.current_index() == 1
    }
}

impl Default for ResetWarning {
    fn default() -> Self {
        Self::new()
    }
}
