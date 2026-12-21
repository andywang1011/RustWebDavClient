//! Standalone cpui message window (kept, no longer used in production).
//!
//! Headless/GUI-less paths now post Windows system notifications from a
//! detached `--notify` child. This presenter is retained for reference and
//! possible future use, but no production path calls it anymore.
//!
//! When invoked, it owns its own winit event loop on the child's main thread
//! and shows the message with the same theme as the main window. A popup window
//! cannot be truly modal across process boundaries, but the component, colors
//! and radius come from the same theme, so it reads as part of the same app.

use cpui::{App, Appearance, Options, Ui, t};
use serde::{Deserialize, Serialize};

/// Which presentation to use for the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    Info,
    Error,
    Warning,
}

impl MessageKind {
    pub fn parse(value: &str) -> Self {
        match value {
            "error" => Self::Error,
            "warning" => Self::Warning,
            _ => Self::Info,
        }
    }
}

pub struct MessageApp {
    title: String,
    message: String,
    kind: MessageKind,
    opened: bool,
    dialog_seen: bool,
}

impl MessageApp {
    pub fn new(title: &str, message: &str, kind: MessageKind) -> Self {
        Self {
            title: title.to_owned(),
            message: message.to_owned(),
            kind,
            opened: false,
            dialog_seen: false,
        }
    }
}

impl App for MessageApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // Keep the message window on exactly the same visual theme as the
        // main window. cpui has no App::update hook, so initialize on frame 1.
        if !self.opened {
            // The main app applies 4px corners on its first frame; mirror it
            // here so buttons and cards look identical.
            ui.set_themes(
                cpui::Theme::light().with_radius(4.0),
                cpui::Theme::dark().with_radius(4.0),
            );
            ui.open_dialog("message");
            self.opened = true;
        }

        // Use a plain dialog with a single "知道了" button instead of
        // `alert_dialog`: the latter always renders a "Cancel" button (no API
        // to hide it), which clashes with the Chinese UI and adds a
        // meaningless cancel action to a read-only notification. `children`
        // returns None once the dialog is dismissed (button, Esc or scrim),
        // so the whole message window can close in every case.
        let kind = self.kind;
        let message = self.message.clone();
        let shown = ui
            .dialog("message")
            .title(self.title.clone())
            .children(|ui| {
                ui.text(message);
                let clicked = if kind == MessageKind::Error {
                    ui.button(t!("common-got-it")).danger().clicked()
                } else {
                    ui.button(t!("common-got-it")).primary().clicked()
                };
                if clicked {
                    ui.close_window();
                }
            })
            .is_some();
        // `children` is Some while the dialog is open (including the fade-out
        // frames). Only treat a None *after* it has been seen as a dismissal
        // via Esc or scrim; on the very first frame it may be None before the
        // dialog is laid out.
        if shown {
            self.dialog_seen = true;
        } else if self.dialog_seen {
            ui.close_window();
        }
    }
}

// cpui renders `Dialog` panels at a fixed DIALOG_WIDTH of 512 logical px,
// centered with a 16 px margin on each side. A larger window only adds empty
// scrim around the panel, so size the window to hug the dialog instead.
const DIALOG_WIDTH: f32 = 512.0;
const DIALOG_MARGIN: f32 = 16.0;
// Approximate logical px available for the message text: dialog width minus
// its internal padding (theme spacing * 2.5 on each side).
const TEXT_WIDTH: f32 = DIALOG_WIDTH - 40.0;

/// Approximate number of wrapped lines for `text` at the dialog's text width.
/// ASCII takes ~7 px per char at 14 px font, CJK ~14 px; count wide chars twice.
fn wrapped_lines(text: &str) -> usize {
    let capacity = (TEXT_WIDTH / 7.0).max(1.0);
    let units: f32 = text
        .chars()
        .map(|c| if c.is_ascii() { 1.0 } else { 2.0 })
        .sum();
    (units / capacity).ceil().max(1.0) as usize
}

/// Window content size that makes the dialog fill the client area.
///
/// Width is pinned to the dialog plus both margins. Height is estimated from
/// the title and message line counts plus the dialog's header, gap, button
/// row and padding, then clamped so short and very long messages both look
/// reasonable (long text scrolls inside the panel).
fn window_size(title: &str, message: &str) -> (f32, f32) {
    let width = DIALOG_WIDTH + 2.0 * DIALOG_MARGIN;
    let explicit_lines = message.lines().count().max(1);
    let message_lines = wrapped_lines(message).max(explicit_lines);
    let title_lines = wrapped_lines(title).max(1);

    // 14 px body / ~16 px heading, 6 px header gap, 16 px panel gap,
    // 32 px button row, 2.5 * spacing padding top/bottom, plus 16 px margins.
    let height = 24.0 * (title_lines + message_lines) as f32
        + 22.0
        + 16.0
        + 32.0
        + 40.0
        + 2.0 * DIALOG_MARGIN;
    let height = height.clamp(200.0, 520.0);
    (width, height)
}

/// Run the message window in this process. Blocks until the user dismisses it.
///
/// Kept for reference; production code no longer calls this.
#[allow(dead_code)]
pub fn run(title: &str, message: &str, kind: MessageKind) -> Result<(), cpui::Error> {
    let (width, height) = window_size(title, message);
    let options = Options::new(title)
        .size(width, height)
        .min_size(width, height)
        .max_size(width, height)
        .appearance(Appearance::System);
    cpui::run(options, MessageApp::new(title, message, kind))
}

#[cfg(test)]
mod tests {
    use super::{MessageKind, window_size, wrapped_lines};

    #[test]
    fn message_kind_parses_known_values() {
        assert_eq!(MessageKind::parse("error"), MessageKind::Error);
        assert_eq!(MessageKind::parse("warning"), MessageKind::Warning);
        assert_eq!(MessageKind::parse("info"), MessageKind::Info);
        assert_eq!(MessageKind::parse("unknown"), MessageKind::Info);
    }

    #[test]
    fn window_width_hugs_dialog() {
        // 512 dialog + 16 margin on each side.
        let (width, _) = window_size("标题", "正文");
        assert_eq!(width, 544.0);
    }

    #[test]
    fn window_height_grows_with_message() {
        let (_, short) = window_size("标题", "短消息");
        let long = "这是一段非常长的错误消息，用于验证窗口高度会随着换行数量增加而增大，".repeat(6);
        let (_, tall) = window_size("标题", &long);
        assert!(tall > short, "tall={tall}, short={short}");
        assert!(tall <= 520.0, "height must stay clamped: {tall}");
    }

    #[test]
    fn wrapped_lines_counts_cjk_wide() {
        // CJK counts double; at 472/7 ~= 67 units per line both fit on one line.
        let ascii = wrapped_lines(&"a".repeat(60));
        let cjk = wrapped_lines(&"中".repeat(30));
        assert_eq!(ascii, 1);
        assert_eq!(cjk, 1);
    }
}
