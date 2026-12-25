//! Small pieces of the design that cpui does not ship as widgets: the status
//! badge, the key/value line of a service card, and the message banner.
//!
//! They are built from containers so that they use the same theme tokens as
//! everything else; no widget here paints a hard-coded color.

use cpui::{IconName, Response, Style, Ui};

use super::theme::{BADGE_HEIGHT, BadgeTone, badge_colors, banner_colors, solid_badge_colors};

/// A status badge: 24 px high, 8 px horizontal padding, 4 px radius, a tinted
/// background with dark text, and an icon beside the label.
///
/// Colour, text and icon say the same thing: the design asks for three-way
/// encoding so the state survives colour blindness and grayscale printing.
pub fn badge(
    ui: &mut Ui<'_>,
    tone: BadgeTone,
    icon: IconName,
    label: &str,
    hint: Option<&str>,
) -> Response {
    let (background, text) = badge_colors(tone, &ui.theme());
    let ((), response) = ui
        .container(
            Style::row()
                .h(BADGE_HEIGHT)
                .px(8)
                .gap(4)
                .items_center()
                .bg(background)
                .rounded(4),
        )
        .children_with_response(|ui| {
            ui.icon(icon).size(12).text_color(text);
            ui.text(label).text_sm().font_medium().text_color(text);
        });
    if let Some(hint) = hint {
        ui.tooltip(&response, hint);
    }
    response
}

/// A solid-fill badge with white text, sharing the status badge's shape.
///
/// Used where the state must read at a glance (such as WinFsp installed vs
/// missing in About); `theme::solid_badge_colors` keeps the pair AA-compliant
/// in both skins.
pub fn solid_badge(
    ui: &mut Ui<'_>,
    tone: BadgeTone,
    icon: IconName,
    label: impl std::fmt::Display,
) -> Response {
    let (background, text) = solid_badge_colors(tone, &ui.theme());
    let ((), response) = ui
        .container(
            Style::row()
                .h(BADGE_HEIGHT)
                .px(8)
                .gap(4)
                .items_center()
                .bg(background)
                .rounded(4),
        )
        .children_with_response(|ui| {
            ui.icon(icon).size(12).text_color(text);
            ui.text(label).text_sm().font_medium().text_color(text);
        });
    response
}

/// The staged-size pill that sits left of the status badge.
///
/// It reuses the badge shape and the neutral tone on purpose: the head row
/// then reads as one group of two equal pills, and only the right-hand one
/// carries a state. The hint spells out the file count, which the pill itself
/// leaves out so it stays narrow.
pub fn cache_pill(ui: &mut Ui<'_>, label: &str, hint: &str) -> Response {
    badge(
        ui,
        BadgeTone::Neutral,
        IconName::HardDrive,
        label,
        Some(hint),
    )
}

/// A full-width message strip: tinted background, warning icon, a line of
/// explanatory text and a single secondary action at the end.
///
/// It exists for conditions that belong to the window rather than to one
/// service, so there is exactly one tone. Returns `true` on the frame the
/// action was clicked; callers must still write `if needed && banner(..)` so
/// nothing is painted once the condition is over.
pub fn banner(
    ui: &mut Ui<'_>,
    icon: IconName,
    text: impl std::fmt::Display,
    action: impl std::fmt::Display,
) -> bool {
    let theme = ui.theme();
    let (background, foreground) = banner_colors(&theme);
    let mut clicked = false;
    ui.container(
        Style::row()
            .w_fill()
            .px(12)
            .py(8)
            .gap(10)
            .items_center()
            .bg(background)
            .rounded(theme.radius),
    )
    .children(|ui| {
        ui.icon(icon).size(16).text_color(foreground);
        ui.text(text).text_sm().text_color(foreground).w_fill();
        // Ghost keeps the strip a single signal: only the text carries the
        // tone, the action stays neutral so it reads as "here is the fix".
        clicked = ui.button(action).ghost().small().clicked();
    });
    clicked
}

/// A key/value line for a service card: a 40 px muted key, and a value that
/// ellipsizes instead of widening the card.
pub fn kv(ui: &mut Ui<'_>, key: impl std::fmt::Display, value: &str, mono: bool) {
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text(key).text_sm().muted().w(40);
        let text = ui.text(value).text_sm().w_fill().truncate().tooltip(value);
        let text = if mono { text.mono() } else { text };
        drop(text);
    });
}
