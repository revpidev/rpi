//! Port of `first_time_setup.ts` @ pi v1.7.0 (`fb0fe823`; `f8149d1ab`
//! "simplify first-time setup with colored logo and default system theme").
//!
//! The first-run dialog asks one question — the analytics opt-in. The theme
//! step of earlier upstream versions is gone: the theme setting defaults to
//! the system theme, which follows the terminal's colors, so there is
//! nothing to pick here.
//!
//! Intentional differences:
//! - The theme is passed explicitly (`Arc<Theme>`) instead of read from the
//!   global `theme` getter (theme.ts).
//! - The options render through a themed
//!   [`rpi_tui::components::select_list::SelectList`] (per the local spec)
//!   instead of upstream's manual `addOptionList` Text rows
//!   (first-time-setup.ts:81-92). The list drives selection marks and
//!   scrolling; note that unselected options render in the default terminal
//!   color — `SelectList` has no unselected-text theme callback, upstream
//!   wraps them in `theme.fg("text", ...)`.
//! - The analytics copy says "rpi" instead of "Pi"
//!   (first-time-setup.ts:61-67); `APP_NAME` comes from
//!   `crate::config::APP_NAME`. The logo/wordmark is
//!   [`super::app_logo`] (rpi wordmark instead of upstream's `Pi`).
//! - No telemetry is sent from the component: upstream submits the result
//!   and the caller persists it (`setEnableAnalytics`); the port reports
//!   [`FirstTimeSetupResult`] via `on_submit` and the integration layer
//!   applies it. Install telemetry (`/api/report-install`) was removed
//!   upstream in v1.7.0 (`484da3a86`) and in rpi with V110-02 FR-A.
//! - The literal `k` / `j` / `\n` key fallbacks are kept
//!   (first-time-setup.ts:105-109).

use std::sync::Arc;

use rpi_tui::components::select_list::{SelectItem, SelectList, SelectListTheme};
use rpi_tui::components::text::Text;
use rpi_tui::tui::{Component, Focusable};

use crate::core::themes::Theme;

use super::app_logo;
use super::dynamic_border::DynamicBorder;
use super::keybinding_hints::{key_hint, raw_key_hint};

/// `FirstTimeSetupResult` (first-time-setup.ts:8-10 @ fb0fe823): the
/// analytics opt-in. `analytics == true` means the user opted in.
pub struct FirstTimeSetupResult {
    pub analytics: bool,
}

/// `FIRST_TIME_SETUP_QUESTION` (first-time-setup.ts:16 @ fb0fe823).
pub const FIRST_TIME_SETUP_QUESTION: &str = "Opt-in to anonymous usage data sharing?";

/// `ANALYTICS_OPTIONS` (first-time-setup.ts:18-21 @ fb0fe823).
const ANALYTICS_OPTIONS: [(&str, &str); 2] = [
    ("true", "Share anonymous usage data"),
    ("false", "Don't share"),
];

/// `FirstTimeSetupComponent` (first-time-setup.ts:30-111 @ fb0fe823): the
/// first-run dialog — colored logo (or wordmark), welcome line, the analytics
/// question and its two options. The options render through a
/// [`SelectList`]; Enter submits, Escape skips the setup, up/down (+ `k`/`j`)
/// navigate.
pub struct FirstTimeSetupComponent {
    theme: Arc<Theme>,
    analytics_index: usize,
    analytics_list: SelectList,
    on_submit: Option<Box<dyn FnMut(FirstTimeSetupResult) + Send>>,
    on_cancel: Option<Box<dyn FnMut() + Send>>,
    /// TUI focus flag (the component's TUI entry delegates focus here).
    focused: bool,
}

/// A `SelectListTheme` styled with the current theme: accent selection,
/// muted descriptions/scroll info/no-match (upstream styles its option rows
/// with `theme.fg("accent"|"text")`, first-time-setup.ts:81-92).
fn select_list_theme(theme: &Arc<Theme>) -> SelectListTheme {
    let selected_text = Arc::clone(theme);
    let description = Arc::clone(theme);
    let scroll_info = Arc::clone(theme);
    let no_match = Arc::clone(theme);
    SelectListTheme {
        selected_prefix: Box::new(|text: &str| text.to_string()),
        selected_text: Box::new(move |text: &str| selected_text.fg("accent", text)),
        description: Box::new(move |text: &str| description.fg("muted", text)),
        scroll_info: Box::new(move |text: &str| scroll_info.fg("muted", text)),
        no_match: Box::new(move |text: &str| no_match.fg("muted", text)),
    }
}

fn analytics_items() -> Vec<SelectItem> {
    ANALYTICS_OPTIONS
        .iter()
        .map(|(value, label)| SelectItem {
            value: (*value).to_string(),
            label: (*label).to_string(),
            description: None,
        })
        .collect()
}

impl FirstTimeSetupComponent {
    /// `constructor` (first-time-setup.ts:36-44 @ fb0fe823).
    pub fn new(
        theme: Arc<Theme>,
        on_submit: Box<dyn FnMut(FirstTimeSetupResult) + Send>,
        on_cancel: Box<dyn FnMut() + Send>,
    ) -> Self {
        let list_theme = Arc::new(select_list_theme(&theme));
        let analytics_list = SelectList::new(analytics_items(), 10, list_theme, None);
        Self {
            theme,
            analytics_index: 0,
            analytics_list,
            on_submit: Some(on_submit),
            on_cancel: Some(on_cancel),
            focused: false,
        }
    }

    /// The currently selected analytics value (true = opt in).
    pub fn selected_analytics(&self) -> bool {
        self.analytics_index == 0
    }

    /// `moveSelection` (first-time-setup.ts:94-96 @ fb0fe823): clamp-move
    /// the selection.
    fn move_selection(&mut self, delta: i64) {
        self.analytics_index = (self.analytics_index as i64 + delta).clamp(0, 1) as usize;
        self.analytics_list.set_selected_index(self.analytics_index);
    }

    fn border_line(&self, width: usize) -> String {
        let theme = Arc::clone(&self.theme);
        DynamicBorder::new(Box::new(move |s: &str| theme.fg("border", s)))
            .render(width)
            .pop()
            .unwrap_or_default()
    }
}

impl Component for FirstTimeSetupComponent {
    /// `update` (first-time-setup.ts:46-79 @ fb0fe823): rebuilds the whole
    /// dialog on every render so a theme change recolors all text — border,
    /// logo, welcome, question, options (SelectList), hint, border.
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        lines.push(self.border_line(width)); // DynamicBorder
        lines.push(String::new()); // Spacer(1)
        lines.extend(Text::new(app_logo::logo_text(), 1, 0, None).render(width));
        lines.push(String::new()); // Spacer(1)
        let welcome = format!(
            "Welcome to {}, the minimal coding agent.",
            crate::config::APP_NAME
        );
        lines.extend(
            Text::new(self.theme.fg("accent", &Theme::bold(&welcome)), 1, 0, None).render(width),
        );
        lines.push(String::new()); // Spacer(1)

        lines.extend(
            Text::new(self.theme.fg("text", FIRST_TIME_SETUP_QUESTION), 1, 0, None).render(width),
        );
        lines.extend(
            Text::new(
                self.theme.fg(
                    "muted",
                    "Opting in stores a tracking identifier in settings.json and enables anonymous\nusage analytics. This helps us to better debug, reproduce, and resolve issues\nand bugs within rpi. You can observe what is shared using /privacy and make\nchanges anytime in settings.json.",
                ),
                1,
                0,
                None,
            )
            .render(width),
        );
        lines.push(String::new()); // Spacer(1)
        lines.extend(self.analytics_list.render(width));

        lines.push(String::new()); // Spacer(1)
        // Key hints (first-time-setup.ts:73-83 @ fb0fe823).
        let hint = format!(
            "{}  {}  {}",
            raw_key_hint(&self.theme, "↑↓", "navigate"),
            key_hint(&self.theme, "tui.select.confirm", "finish"),
            key_hint(&self.theme, "tui.select.cancel", "skip setup"),
        );
        lines.extend(Text::new(hint, 1, 0, None).render(width));
        lines.push(String::new()); // Spacer(1)
        lines.push(self.border_line(width)); // DynamicBorder
        lines
    }

    /// `handleInput` (first-time-setup.ts:98-111 @ fb0fe823): up/down (with
    /// literal `k`/`j`), confirm (with literal `\n`) submits, cancel skips
    /// the setup.
    fn handle_input(&mut self, data: &str) {
        let kb = rpi_tui::keybindings::get_keybindings();
        let read = kb.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        if read.matches_id(data, "tui.select.up") || data == "k" {
            self.move_selection(-1);
        } else if read.matches_id(data, "tui.select.down") || data == "j" {
            self.move_selection(1);
        } else if read.matches_id(data, "tui.select.confirm") || data == "\n" {
            let result = FirstTimeSetupResult {
                analytics: self.selected_analytics(),
            };
            if let Some(on_submit) = self.on_submit.as_mut() {
                on_submit(result);
            }
        } else if read.matches_id(data, "tui.select.cancel")
            && let Some(on_cancel) = self.on_cancel.as_mut()
        {
            on_cancel();
        }
    }

    fn invalidate(&mut self) {
        self.analytics_list.invalidate();
    }
}

impl Focusable for FirstTimeSetupComponent {
    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn theme() -> Arc<Theme> {
        Arc::new(crate::core::themes::load_theme("dark", None).expect("builtin dark theme"))
    }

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

    struct Captures {
        submitted: Arc<Mutex<Option<bool>>>,
        cancelled: Arc<Mutex<u32>>,
    }

    fn component_with() -> (FirstTimeSetupComponent, Captures) {
        let submitted = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(Mutex::new(0u32));
        let submitted_thread = Arc::clone(&submitted);
        let cancelled_thread = Arc::clone(&cancelled);
        let component = FirstTimeSetupComponent::new(
            theme(),
            Box::new(move |result: FirstTimeSetupResult| {
                *submitted_thread.lock().unwrap() = Some(result.analytics);
            }),
            Box::new(move || {
                *cancelled_thread.lock().unwrap() += 1;
            }),
        );
        (
            component,
            Captures {
                submitted,
                cancelled,
            },
        )
    }

    /// first-time-setup.ts:46-79 @ fb0fe823 — the dialog asks only about
    /// analytics (no theme step); the logo, welcome and question render.
    #[test]
    fn renders_logo_welcome_and_the_analytics_question_only() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        let (component, _) = component_with();
        assert!(
            component.selected_analytics(),
            "opt-in is the default selection"
        );

        let lines: Vec<String> = component.render(80).iter().map(|l| strip_ansi(l)).collect();
        assert!(lines.iter().any(|l| l.contains('─')), "borders rendered");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Welcome to rpi, the minimal coding agent."))
        );
        assert!(lines.iter().any(|l| l.contains(FIRST_TIME_SETUP_QUESTION)));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Share anonymous usage data"))
        );
        assert!(lines.iter().any(|l| l.contains("Don't share")));
        assert!(lines.iter().any(|l| l.contains("finish")));
        assert!(lines.iter().any(|l| l.contains("skip setup")));
        assert!(lines.iter().any(|l| l.contains("tracking identifier")));
        // The theme step is gone (f8149d1ab).
        assert!(!lines.iter().any(|l| l.contains("Pick a theme.")));
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("Detected system appearance"))
        );
        // Logo or wordmark (Apple Terminal) is rendered as the second block.
        assert!(
            lines
                .iter()
                .any(|l| l.contains('\u{2580}') || l.contains("rpi")),
            "logo/wordmark rendered"
        );
    }

    #[test]
    fn confirm_submits_the_default_opt_in_without_an_intermediate_step() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        let (mut component, captures) = component_with();

        component.handle_input("\r"); // submit (default: analytics on)
        assert_eq!(*captures.submitted.lock().unwrap(), Some(true));
        assert_eq!(*captures.cancelled.lock().unwrap(), 0);
    }

    #[test]
    fn jk_navigation_controls_the_result_flag() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        let (mut component, captures) = component_with();

        component.handle_input("j"); // literal j = down → "Don't share"
        assert!(!component.selected_analytics());
        component.handle_input("j"); // clamped
        assert!(!component.selected_analytics());
        component.handle_input("k"); // literal k = up → share
        assert!(component.selected_analytics());
        component.handle_input("\x1b[B"); // down → "Don't share"
        component.handle_input("\r"); // submit
        assert_eq!(*captures.submitted.lock().unwrap(), Some(false));
    }

    #[test]
    fn escape_skips_setup() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        let (mut component, captures) = component_with();

        component.handle_input("\x1b");
        assert_eq!(*captures.cancelled.lock().unwrap(), 1);
        assert_eq!(captures.submitted.lock().unwrap().as_ref(), None);

        component.handle_input("\x03"); // ctrl+c also cancels
        assert_eq!(*captures.cancelled.lock().unwrap(), 2);
    }

    #[test]
    fn literal_newline_confirms() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        let (mut component, captures) = component_with();

        component.handle_input("\n"); // literal newline → submit
        assert_eq!(*captures.submitted.lock().unwrap(), Some(true));
    }
}
