//! A restrained, airy theme: slate grays with a single blue accent.

use cpui::{BaseColor, Color, Theme};

/// Returns `(light, dark)` themes. Colors follow semantic roles rather than
/// fixed hex values, so the whole UI follows system appearance changes.
pub fn themes() -> (Theme, Theme) {
    let light = Theme::light()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x2563EB))
        .with_radius(8.0)
        .with_font_size(14.0);

    let dark = Theme::dark()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x60A5FA))
        .with_radius(8.0)
        .with_font_size(14.0);

    (light, dark)
}
