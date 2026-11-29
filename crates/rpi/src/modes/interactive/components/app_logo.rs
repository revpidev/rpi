//! Port of `pi-logo.ts` @ pi v1.7.0 (`fb0fe823`, first-time-setup.ts
//! `f8149d1ab`).
//!
//! The start-up logo: 4 cells wide and 2 lines tall, each cell showing two
//! square pixels with half blocks. The brand colors stay fixed across themes
//! and follow the terminal's color mode.
//!
//! Intentional differences:
//! - The wordmark fallback is the rpi name (`crate::config::APP_NAME`) with
//!   the same coral/yellow coloring, instead of upstream's `Pi` wordmark
//!   (ADR-0001 naming).
//! - Colors come from `rpi_tui::colors` (`Color::Rgb`, `foreground_ansi`,
//!   `background_ansi`) with the capability-derived color mode
//!   (`rpi_tui::terminal_image::get_terminal_color_mode`), the same source
//!   the theme system uses (`crate::core::themes::terminal_color_mode`).

use rpi_tui::colors::{Color, Rgb, TerminalColorMode, background_ansi, foreground_ansi};

const RESET: &str = "\x1b[0m";

/// `rgbColor(228, 138, 122)` (pi-logo.ts:9).
const CORAL: Color = Color::Rgb(Rgb {
    r: 228.0,
    g: 138.0,
    b: 122.0,
});
/// `rgbColor(79, 142, 179)` (pi-logo.ts:10).
const BLUE: Color = Color::Rgb(Rgb {
    r: 79.0,
    g: 142.0,
    b: 179.0,
});
/// `rgbColor(234, 182, 93)` (pi-logo.ts:11).
const YELLOW: Color = Color::Rgb(Rgb {
    r: 234.0,
    g: 182.0,
    b: 93.0,
});

fn coral(mode: TerminalColorMode) -> String {
    foreground_ansi(&CORAL, mode)
}

fn yellow(mode: TerminalColorMode) -> String {
    foreground_ansi(&YELLOW, mode)
}

/// `piLogoLines()` (pi-logo.ts:16-25): the two logo lines.
///
/// ```text
///   coral coral coral .
///   blue  .     coral .
///   blue  blue  .     yellow
///   blue  .     .     yellow
/// ```
///
/// The fourth cell of the top line is empty, so it is padded to the same
/// width as the bottom line.
pub fn logo_lines() -> [String; 2] {
    let mode = rpi_tui::terminal_image::get_terminal_color_mode();
    let top = format!(
        "{}{}\u{2580}{RESET}{}\u{2580}\u{2588}{RESET} ",
        coral(mode),
        background_ansi(&BLUE, mode),
        coral(mode)
    );
    let bottom = format!(
        "{}\u{2588}\u{2580}{RESET} {}\u{2588}{RESET}",
        foreground_ansi(&BLUE, mode),
        yellow(mode)
    );
    [top, bottom]
}

/// `supportsPiLogo()` (pi-logo.ts:32-34): Apple Terminal draws gaps between
/// rows and misaligns the half blocks, so it gets the text wordmark instead.
pub fn supports_logo() -> bool {
    !rpi_tui::terminal::is_apple_terminal_session()
}

/// `piWordmark()` (pi-logo.ts:37-40): the text fallback — the app name with
/// the logo's coral and yellow (rpi: coral `r`, yellow `pi`).
pub fn wordmark() -> String {
    let mode = rpi_tui::terminal_image::get_terminal_color_mode();
    let name = crate::config::APP_NAME;
    let (first, rest) = name.split_at(1.min(name.len()));
    format!("{}{first}{RESET}{}{rest}{RESET}", coral(mode), yellow(mode))
}

/// The logo as `supports_logo()` decides: the two half-block lines joined
/// with newlines, or the wordmark (first-time-setup.ts:53).
pub fn logo_text() -> String {
    if supports_logo() {
        logo_lines().join("\n")
    } else {
        wordmark()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// pi-logo.ts:16-25 — the top line is three coral pixels over blue and a
    /// padded empty cell; the bottom line is a blue pixel, an empty cell and
    /// a yellow pixel. Both lines have the same visible width.
    #[test]
    fn logo_lines_shape_and_equal_width() {
        let [top, bottom] = logo_lines();
        let top = strip_ansi(&top);
        let bottom = strip_ansi(&bottom);
        assert_eq!(top, "\u{2580}\u{2580}\u{2588} ");
        assert_eq!(bottom, "\u{2588}\u{2580} \u{2588}");
        assert_eq!(top.chars().count(), bottom.chars().count());
    }

    /// The brand colors are emitted as ANSI and the sequences are reset.
    #[test]
    fn logo_lines_carry_brand_colors() {
        let [top, _bottom] = logo_lines();
        assert!(top.contains("\x1b["));
        assert!(top.contains(RESET));
    }

    /// pi-logo.ts:37-40 — the wordmark spells the app name.
    #[test]
    fn wordmark_spells_the_app_name() {
        let wordmark = strip_ansi(&wordmark());
        assert_eq!(wordmark, crate::config::APP_NAME);
    }

    /// first-time-setup.ts:53 — `logo_text()` picks one of the two forms.
    #[test]
    fn logo_text_is_logo_or_wordmark() {
        let text = strip_ansi(&logo_text());
        assert!(text == wordmark_strip() || text.contains('\u{2580}'));
    }

    fn wordmark_strip() -> String {
        strip_ansi(&wordmark())
    }
}
