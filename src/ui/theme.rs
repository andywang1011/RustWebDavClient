//! ClearDesk: slate neutrals, one teal accent, tinted status colors.
//!
//! The tokens mirror `docs/visual-style-spec.md`. Two choices there are not
//! cosmetic and are kept here deliberately:
//!
//! * secondary text is `#475569`, not Slate's own `#64748B`, because the
//!   latter reaches only 4.34:1 on the hover fill (`#F1F5F9`) and WCAG AA
//!   wants 4.5:1 for body text;
//! * service-card status badges use a tinted background with dark text, while
//!   the solid green/red WinFsp prerequisite badge uses darker fills that keep
//!   white text above the 4.5:1 AA threshold (see `solid_badge_colors`).
//!
//! `tests` below re-computes the contrast of every pair the interface paints.

use cpui::{Color, Theme};

/// Card corner radius, in logical pixels.
pub const CARD_RADIUS: f32 = 12.0;

/// Status badge height: `control_height_sm`.
pub const BADGE_HEIGHT: f32 = 24.0;

/// The four states a service badge can carry.
///
/// `cpui::Tone` has no info tone, and its accent tone would paint "starting"
/// in the brand teal that the design keeps for primary actions, so the app
/// names its own states and maps them to the palette here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    /// Saved but idle.
    Neutral,
    /// Work in progress: connecting or starting a mount.
    Info,
    /// Mounted and healthy.
    Success,
    /// Failed, or unreachable with the stored credentials.
    Danger,
}

/// The light skin.
pub fn light() -> Theme {
    let hex = Color::hex;
    Theme {
        background: hex(0xF8FAFC),
        foreground: hex(0x0F172A),
        surface: hex(0xFFFFFF),
        muted: hex(0xF1F5F9),
        muted_foreground: hex(0x475569),
        border: hex(0xE2E8F0),
        border_strong: hex(0xCBD5E1),
        accent: hex(0x0F766E),
        accent_hover: hex(0x115E59),
        accent_active: hex(0x134E4A),
        accent_foreground: hex(0xFFFFFF),
        secondary: hex(0xF1F5F9),
        secondary_foreground: hex(0x0F172A),
        danger: hex(0xB91C1C),
        danger_hover: hex(0x991B1B),
        danger_active: hex(0x7F1D1D),
        danger_foreground: hex(0xFFFFFF),
        success: hex(0x15803D),
        success_foreground: hex(0xFFFFFF),
        warning: hex(0xB45309),
        warning_foreground: hex(0xFFFFFF),
        ring: hex(0x0F766E).alpha(0.28),
        shadow: hex(0x0F172A).alpha(0.07),
        scrim: hex(0x000000).alpha(0.32),
        tooltip: hex(0x0F172A),
        tooltip_foreground: hex(0xF8FAFC),
        selection: hex(0x0F766E).alpha(0.22),
        radius_sm: 4.0,
        radius: 4.0,
        radius_lg: CARD_RADIUS,
        ..Theme::light()
    }
}

/// The dark skin. It is chosen and checked on its own: inverting the light
/// palette would push green and amber below the AA threshold.
pub fn dark() -> Theme {
    let hex = Color::hex;
    Theme {
        background: hex(0x0F172A),
        foreground: hex(0xF1F5F9),
        surface: hex(0x162032),
        muted: hex(0x1E293B),
        muted_foreground: hex(0x94A3B8),
        border: hex(0x243043),
        border_strong: hex(0x3A485C),
        accent: hex(0x2DD4BF),
        accent_hover: hex(0x5EEAD4),
        accent_active: hex(0x99F6E4),
        accent_foreground: hex(0x052E2B),
        secondary: hex(0x283548),
        secondary_foreground: hex(0xF1F5F9),
        danger: hex(0xFCA5A5),
        danger_hover: hex(0xFECACA),
        danger_active: hex(0xFEE2E2),
        danger_foreground: hex(0x450A0A),
        success: hex(0x86EFAC),
        success_foreground: hex(0x052E16),
        warning: hex(0xFCD34D),
        warning_foreground: hex(0x451A03),
        ring: hex(0x2DD4BF).alpha(0.4),
        shadow: hex(0x000000).alpha(0.35),
        scrim: hex(0x000000).alpha(0.6),
        tooltip: hex(0xF1F5F9),
        tooltip_foreground: hex(0x0F172A),
        selection: hex(0x2DD4BF).alpha(0.38),
        radius_sm: 4.0,
        radius: 4.0,
        radius_lg: CARD_RADIUS,
        ..Theme::dark()
    }
}

/// The pair for [`cpui::Options::themes`].
pub fn themes() -> (Theme, Theme) {
    (light(), dark())
}

/// Badge background and text color for `tone`.
///
/// The tints have no field in [`Theme`], so they live here: `#F0FDF4` /
/// `#EFF6FF` / `#FEF2F2` / `#F1F5F9` in the light skin and their deep
/// counterparts in the dark one.
pub fn badge_colors(tone: BadgeTone, theme: &Theme) -> (Color, Color) {
    let hex = Color::hex;
    let dark = theme.is_dark();
    match tone {
        BadgeTone::Neutral => (
            if dark { hex(0x1E293B) } else { hex(0xF1F5F9) },
            theme.muted_foreground,
        ),
        BadgeTone::Info => (
            if dark { hex(0x172554) } else { hex(0xEFF6FF) },
            if dark { hex(0x93C5FD) } else { hex(0x1D4ED8) },
        ),
        BadgeTone::Success => (
            if dark { hex(0x052E16) } else { hex(0xF0FDF4) },
            theme.success,
        ),
        BadgeTone::Danger => (
            if dark { hex(0x450A0A) } else { hex(0xFEF2F2) },
            theme.danger,
        ),
    }
}

/// Solid background and white text for badges that must be unmistakable at a
/// glance, such as the WinFsp installed / not-installed state in About.
///
/// Unlike `badge_colors`, the fill is opaque. Each color is chosen so white
/// text reaches WCAG AA (>= 4.5:1) and the pill itself stays distinguishable
/// from the dialog surface (>= 3:1) in both skins. Dark mode uses a brighter
/// red because the light-skin `#B91C1C` would sink into the dark surface.
pub fn solid_badge_colors(tone: BadgeTone, theme: &Theme) -> (Color, Color) {
    let hex = Color::hex;
    let white = hex(0xFFFFFF);
    let dark = theme.is_dark();
    match tone {
        BadgeTone::Neutral => (if dark { hex(0x64748B) } else { hex(0x475569) }, white),
        BadgeTone::Info => (if dark { hex(0x2563EB) } else { hex(0x1D4ED8) }, white),
        BadgeTone::Success => (hex(0x15803D), white),
        BadgeTone::Danger => (if dark { hex(0xDC2626) } else { hex(0xB91C1C) }, white),
    }
}

/// Background and text color for the one window-level message strip.
///
/// The strip reports a missing local prerequisite, so it uses the warning
/// tint. Failures that belong to a single service stay on that card's badge:
/// painting them twice would give the same fact two different weights.
pub fn banner_colors(theme: &Theme) -> (Color, Color) {
    let hex = Color::hex;
    (
        if theme.is_dark() {
            hex(0x422006)
        } else {
            hex(0xFFFBEB)
        },
        theme.warning,
    )
}

/// Border of a card whose service failed: a tint of the danger color, so the
/// card reads as "needs attention" without turning the whole surface red.
pub fn failed_border(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x7F1D1D)
    } else {
        Color::hex(0xFCA5A5)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BadgeTone, badge_colors, banner_colors, dark, failed_border, light, solid_badge_colors,
    };
    use cpui::{Color, Theme};

    /// WCAG 2.1 relative luminance.
    fn luminance(color: Color) -> f32 {
        let channel = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
    }

    /// WCAG 2.1 contrast ratio, 1 to 21.
    fn contrast(a: Color, b: Color) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Every pair the interface actually paints, at body-text strength.
    fn pairs(theme: &Theme) -> Vec<(&'static str, Color, Color)> {
        let mut pairs = vec![
            ("body on page", theme.foreground, theme.background),
            ("body on surface", theme.foreground, theme.surface),
            (
                "secondary on surface",
                theme.muted_foreground,
                theme.surface,
            ),
            (
                "secondary on hover fill",
                theme.muted_foreground,
                theme.muted,
            ),
            (
                "button label on accent",
                theme.accent_foreground,
                theme.accent,
            ),
            ("danger button label", theme.danger_foreground, theme.danger),
            ("accent text on page", theme.accent, theme.background),
            ("danger text on page", theme.danger, theme.background),
        ];
        for tone in [
            BadgeTone::Neutral,
            BadgeTone::Info,
            BadgeTone::Success,
            BadgeTone::Danger,
        ] {
            let (background, text) = badge_colors(tone, theme);
            pairs.push((tone_name(tone), text, background));
        }
        let (background, text) = banner_colors(theme);
        pairs.push(("warning banner", text, background));
        pairs
    }

    fn tone_name(tone: BadgeTone) -> &'static str {
        match tone {
            BadgeTone::Neutral => "neutral badge",
            BadgeTone::Info => "info badge",
            BadgeTone::Success => "success badge",
            BadgeTone::Danger => "danger badge",
        }
    }

    #[test]
    fn every_text_pair_meets_wcag_aa() {
        for theme in [light(), dark()] {
            for (label, text, background) in pairs(&theme) {
                let ratio = contrast(text, background);
                assert!(
                    ratio >= 4.5,
                    "{label}: {ratio:.2}:1, below the 4.5:1 AA threshold"
                );
            }
        }
    }

    #[test]
    fn solid_badges_keep_white_text_and_skin_separation() {
        for theme in [light(), dark()] {
            for tone in [
                BadgeTone::Neutral,
                BadgeTone::Info,
                BadgeTone::Success,
                BadgeTone::Danger,
            ] {
                let (background, text) = solid_badge_colors(tone, &theme);
                assert_eq!(text, Color::hex(0xFFFFFF), "solid badges use white text");
                assert!(
                    contrast(text, background) >= 4.5,
                    "{tone:?} white text on {background:?} falls below AA"
                );
                assert!(
                    contrast(background, theme.surface) >= 3.0,
                    "{tone:?} solid badge blends into the dialog surface"
                );
            }
        }
    }

    #[test]
    fn skins_keep_the_shared_radius_ladder() {
        for theme in [light(), dark()] {
            assert_eq!(theme.radius, 4.0, "buttons and inputs");
            assert_eq!(theme.radius_sm, 4.0, "badges and checkboxes");
            assert_eq!(theme.radius_lg, 12.0, "cards");
            assert_eq!(theme.control_height, 32.0);
            assert_eq!(theme.row_height, 28.0);
        }
    }

    #[test]
    fn only_the_dark_skin_counts_as_dark() {
        assert!(!light().is_dark());
        assert!(dark().is_dark());
    }

    #[test]
    fn failed_card_border_stays_subtle() {
        // A tint of the danger color, not the danger color itself: it must be
        // clearly lighter than the text it accompanies in the light skin.
        let theme = light();
        assert!(luminance(failed_border(&theme)) > luminance(theme.danger));
        let theme = dark();
        assert!(luminance(failed_border(&theme)) > luminance(theme.background));
    }
}
