//! Port of `packages/tui/src/components/text.ts` @ pi 0.82.1 (2efa728).
//!
//! Intentional differences:
//! - The render cache uses interior mutability (`RefCell`) because
//!   `Component::render` takes `&self`; the component stays `Send` (but not
//!   `Sync`), which matches the single-threaded render loop.
//! - The color callback is `Box<dyn Fn(&str) -> String + Send + Sync>` instead
//!   of the upstream TS `(text: string) => string` type.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

use crate::tui::Component;
use crate::utils::{TextWrapState, apply_background_to_line, visible_width, wrap_text_with_ansi};

/// Color callback type, mirroring the upstream TS `(text: string) => string`
/// functions (e.g. `chalk.cyan`).
pub type ColorFn = Box<dyn Fn(&str) -> String + Send + Sync>;

/// Text component - displays multi-line text with word wrapping
/// (upstream `Text`, text.ts:7).
pub struct Text {
    text: String,
    padding_x: usize, // Left/right padding
    padding_y: usize, // Top/bottom padding
    custom_bg_fn: Option<ColorFn>,

    // Cache for rendered output
    cache: RefCell<Option<TextCache>>,
    /// Monotonic content revision (V19-04 FR-E).
    revision: Cell<u64>,
    /// Process-unique instance id (V19-06).
    instance_id: u64,
    /// Shared append-wrap state (V110-07 R4.1.1): set by
    /// [`Text::new_with_wrap_state`] for a text that grows by appends while
    /// it streams; `None` keeps the whole-text wrap.
    wrap_state: Option<Arc<Mutex<TextWrapState>>>,
}

struct TextCache {
    text: String,
    width: usize,
    lines: Vec<String>,
}

impl Text {
    pub fn new(
        text: impl Into<String>,
        padding_x: usize,
        padding_y: usize,
        custom_bg_fn: Option<ColorFn>,
    ) -> Self {
        Self::new_with_wrap_state(text, padding_x, padding_y, custom_bg_fn, None)
    }

    /// `Text::new` with a shared append-wrap state (V110-07 R4.1.1). The
    /// owner keeps the state across the per-update rebuilds of a streaming
    /// preview component (tool-call previews are rebuilt on every update,
    /// T17), so a text that extends the previous one at the same width only
    /// wraps its new tail: a growing 25–41 KiB single-line `write` preview
    /// re-wraps its open line instead of the whole text. The output is
    /// byte-identical to the whole-text wrap (`resumed_wrap_matches_the_full_wrap`);
    /// a non-append rewrite, a width change or a CR payload wraps the whole
    /// text and restarts the state.
    pub fn new_with_wrap_state(
        text: impl Into<String>,
        padding_x: usize,
        padding_y: usize,
        custom_bg_fn: Option<ColorFn>,
        wrap_state: Option<Arc<Mutex<TextWrapState>>>,
    ) -> Self {
        Self {
            text: text.into(),
            padding_x,
            padding_y,
            custom_bg_fn,
            cache: RefCell::new(None),
            revision: Cell::new(0),
            instance_id: crate::tui::next_cache_instance_id(),
            wrap_state,
        }
    }

    /// The shared append-wrap state, if any (V110-07).
    pub fn wrap_state(&self) -> Option<&Arc<Mutex<TextWrapState>>> {
        self.wrap_state.as_ref()
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        // Upstream 0f21a3319: renderers often set the same text on every
        // update; keep the wrapped lines then.
        let text: String = text.into();
        if text == self.text {
            return;
        }
        self.text = text;
        self.invalidate();
    }

    pub fn set_custom_bg_fn(&mut self, custom_bg_fn: Option<ColorFn>) {
        self.custom_bg_fn = custom_bg_fn;
        self.invalidate();
    }

    /// `setPaddingX` (text.ts:39-42 @ 18336987a, #10557): runtime padding
    /// change for the outputPad walk.
    pub fn set_padding_x(&mut self, padding_x: usize) {
        if padding_x == self.padding_x {
            return;
        }
        self.padding_x = padding_x;
        self.invalidate();
    }

    fn invalidate_cache(&self) {
        *self.cache.borrow_mut() = None;
    }

    fn bump_revision(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
        crate::tui::mark_dirty(self.instance_id);
    }

    /// Shared render pipeline for an arbitrary text and width, with the same
    /// cache semantics as upstream `Text.render` (text.ts:45-104). `Loader`
    /// computes its display text at render time and reuses this (and the
    /// cache keyed on the text value).
    pub(crate) fn render_text(&self, text: &str, width: usize) -> Vec<String> {
        // Check cache
        if let Some(cache) = self.cache.borrow().as_ref()
            && cache.text == text
            && cache.width == width
        {
            return cache.lines.clone();
        }

        // Don't render anything if there's no actual text
        if text.trim().is_empty() {
            let result: Vec<String> = Vec::new();
            *self.cache.borrow_mut() = Some(TextCache {
                text: text.to_string(),
                width,
                lines: result.clone(),
            });
            return result;
        }

        // Replace tabs with 3 spaces
        let normalized_text = text.replace('\t', "   ");

        // Reduce margins when necessary so content and padding fit within
        // the available width (f0c5d86d2, #8252; text.ts:63-65).
        let padding_x = self.padding_x.min(width.saturating_sub(1) / 2);
        // Calculate content width (subtract left/right margins)
        let content_width = width.saturating_sub(padding_x * 2).max(1);

        // Wrap text (this preserves ANSI codes but does NOT pad). A text
        // with a shared append-wrap state resumes from its previous wrap
        // when it only grew (V110-07); the resumed lines are the same bytes.
        let wrapped_lines = match &self.wrap_state {
            Some(state) => {
                let wrapped = state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .wrap(&normalized_text, content_width);
                if wrapped.resumed {
                    crate::benchmark::note_preview_rewrapped_lines(wrapped.rewrapped_lines);
                }
                wrapped.lines
            }
            None => wrap_text_with_ansi(&normalized_text, content_width),
        };

        // Add margins and background to each line
        let left_margin = " ".repeat(padding_x);
        let right_margin = " ".repeat(padding_x);
        let mut content_lines: Vec<String> = Vec::new();

        for line in &wrapped_lines {
            // Add margins
            let line_with_margins = format!("{left_margin}{line}{right_margin}");

            // Apply background if specified (this also pads to full width)
            if let Some(bg_fn) = &self.custom_bg_fn {
                content_lines.push(apply_background_to_line(&line_with_margins, width, bg_fn));
            } else {
                // No background - just pad to width with spaces
                let visible_len = visible_width(&line_with_margins);
                let padding_needed = width.saturating_sub(visible_len);
                content_lines.push(format!("{line_with_margins}{}", " ".repeat(padding_needed)));
            }
        }

        // Add top/bottom padding (empty lines)
        let empty_line = " ".repeat(width);
        let mut empty_lines: Vec<String> = Vec::new();
        for _ in 0..self.padding_y {
            let line = if let Some(bg_fn) = &self.custom_bg_fn {
                apply_background_to_line(&empty_line, width, bg_fn)
            } else {
                empty_line.clone()
            };
            empty_lines.push(line);
        }

        let mut result = empty_lines.clone();
        result.extend(content_lines);
        result.extend(empty_lines);

        let lines = if result.is_empty() {
            vec![String::new()]
        } else {
            result
        };

        // Update cache
        *self.cache.borrow_mut() = Some(TextCache {
            text: text.to_string(),
            width,
            lines: lines.clone(),
        });

        lines
    }
}

impl Component for Text {
    fn render(&self, width: usize) -> Vec<String> {
        self.render_text(&self.text, width)
    }

    fn invalidate(&mut self) {
        self.invalidate_cache();
        self.bump_revision();
    }

    fn cache_revision(&self) -> Option<u64> {
        Some(self.revision.get())
    }

    fn cache_instance_id(&self) -> Option<u64> {
        Some(self.instance_id)
    }

    fn cache_revision_marks_dirty(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::visible_width;

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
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

    #[test]
    fn empty_or_whitespace_text_renders_no_lines() {
        assert!(Text::new("", 1, 1, None).render(10).is_empty());
        assert!(Text::new("   \n  ", 1, 1, None).render(10).is_empty());
    }

    #[test]
    fn pads_content_to_full_width() {
        let text = Text::new("hi", 1, 0, None);
        let lines = text.render(10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0], format!(" hi {}", " ".repeat(6)));
        assert_eq!(visible_width(&lines[0]), 10);
    }

    #[test]
    fn wraps_long_text_to_content_width() {
        let text = Text::new("hello world", 1, 0, None);
        let lines = text.render(6); // content width 6 - 2 = 4
        assert_eq!(lines.len(), 4);
        for line in &lines {
            assert_eq!(visible_width(line), 6);
        }
        assert!(lines[0].contains("hell"));
    }

    #[test]
    fn replaces_tabs_with_three_spaces() {
        let text = Text::new("a\tb", 0, 0, None);
        let lines = text.render(20);
        assert_eq!(lines.len(), 1);
        assert_eq!(strip_ansi(&lines[0]).trim_end(), "a   b");
    }

    #[test]
    fn adds_vertical_padding_lines() {
        let text = Text::new("hi", 1, 2, None);
        let lines = text.render(10);
        assert_eq!(lines.len(), 5); // 2 top + 1 content + 2 bottom
        assert_eq!(lines[0], " ".repeat(10));
        assert_eq!(lines[4], " ".repeat(10));
        assert_eq!(visible_width(&lines[2]), 10);
    }

    #[test]
    fn applies_custom_background_to_all_lines() {
        let text = Text::new(
            "hi",
            1,
            1,
            Some(Box::new(|line: &str| format!("\x1b[48;5;1m{line}\x1b[0m"))),
        );
        let lines = text.render(10);
        assert_eq!(lines.len(), 3); // top pad + content + bottom pad
        for line in &lines {
            assert!(line.starts_with("\x1b[48;5;1m"));
            assert!(line.ends_with("\x1b[0m"));
            assert_eq!(visible_width(line), 10);
        }
    }

    #[test]
    fn render_cache_returns_same_output_for_same_text_and_width() {
        let text = Text::new("hello", 1, 0, None);
        assert_eq!(text.render(20), text.render(20));
        assert_eq!(text.render(10), text.render(10));
    }

    #[test]
    fn set_text_invalidates_cache() {
        let mut text = Text::new("hello", 1, 0, None);
        let before = text.render(20);
        text.set_text("world");
        let after = text.render(20);
        assert_ne!(before, after);
        assert!(strip_ansi(&after[0]).trim_end().ends_with("world"));
    }

    #[test]
    fn set_custom_bg_fn_invalidates_cache() {
        let mut text = Text::new("hi", 1, 0, None);
        let before = text.render(10);
        assert!(!before[0].contains('\x1b'));
        text.set_custom_bg_fn(Some(Box::new(|line: &str| {
            format!("\x1b[48;5;1m{line}\x1b[0m")
        })));
        let after = text.render(10);
        assert!(after[0].starts_with("\x1b[48;5;1m"));
    }

    #[test]
    fn invalidate_rebuilds_cache() {
        let mut text = Text::new("hi", 1, 0, None);
        let before = text.render(10);
        text.invalidate();
        assert_eq!(before, text.render(10));
    }

    /// Narrow terminals shrink padding so content and padding fit (f0c5d86d2,
    /// #8252): effective paddingX = min(paddingX, floor((width-1)/2)).
    #[test]
    fn shrinks_padding_on_narrow_widths_so_content_fits() {
        // width 3, padding 2 → effective padding 1, content width 1.
        let text = Text::new("abcd", 2, 0, None);
        for line in text.render(3) {
            assert_eq!(visible_width(&line), 3, "line exceeds width: {line:?}");
            assert!(strip_ansi(&line).starts_with(' '), "left margin kept");
        }
        // width 1, any padding → effective padding 0, content width 1.
        let text = Text::new("ab", 5, 0, None);
        for line in text.render(1) {
            assert_eq!(visible_width(&line), 1, "line exceeds width: {line:?}");
        }
        // Wide widths keep the configured padding unchanged.
        let text = Text::new("hi", 2, 0, None);
        let lines = text.render(10);
        assert_eq!(strip_ansi(&lines[0]), "  hi      ");
    }

    // V17-05 FR-C R1 (#10557): runtime padding setter (upstream
    // `Text.setPaddingX`).
    #[test]
    fn set_padding_x_repads_and_invalidates() {
        let mut text = Text::new("hi", 1, 0, None);
        assert_eq!(strip_ansi(&text.render(10)[0]), " hi       ");
        text.set_padding_x(3);
        assert_eq!(strip_ansi(&text.render(10)[0]), "   hi     ");
    }

    // V19-04 FR-E: monotonic content revision for the layout cache.
    #[test]
    fn cache_revision_is_monotonic_and_tracks_content_state() {
        let mut text = Text::new("hi", 1, 0, None);
        let first = text.cache_revision().expect("Text is trusted");
        assert_eq!(text.cache_revision(), Some(first));

        // Same text is a no-op (upstream 0f21a3319 keeps the wrapped lines).
        text.set_text("hi");
        assert_eq!(text.cache_revision(), Some(first));

        text.set_text("hello");
        let second = text.cache_revision().expect("revision");
        assert!(second > first);

        text.set_padding_x(2);
        let third = text.cache_revision().expect("revision");
        assert!(third > second);

        text.set_custom_bg_fn(Some(Box::new(|line: &str| line.to_string())));
        let fourth = text.cache_revision().expect("revision");
        assert!(fourth > third);

        text.invalidate();
        assert!(text.cache_revision().expect("revision") > fourth);
    }

    #[test]
    fn wrap_state_resumes_a_growing_text_and_matches_the_whole_text_wrap() {
        // V110-07 R4.1.1: a Text rebuilt on every update with a shared wrap
        // state renders the same bytes as a fresh Text without one, and the
        // resumed frames re-wrap only the open line (the probe counter stays
        // bounded by the appended bytes, not the text length).
        let state = Arc::new(Mutex::new(TextWrapState::default()));
        let mut text = String::from("write /tmp/f.txt\n\n");
        for step in 0..120 {
            text.push_str(&"z".repeat(300));
            let resumed =
                Text::new_with_wrap_state(text.clone(), 0, 0, None, Some(Arc::clone(&state)));
            let whole = Text::new(text.clone(), 0, 0, None);
            let before = crate::benchmark::take_preview_rewrapped_lines();
            assert_eq!(resumed.render(80), whole.render(80), "step {step}");
            let rewrapped = crate::benchmark::take_preview_rewrapped_lines();
            let _ = before;
            if step == 0 {
                assert_eq!(rewrapped, 0);
            } else {
                assert!(rewrapped <= 300 / 80 + 2, "step {step}: {rewrapped}");
            }
        }
        // A width change is a full wrap that still matches; so is a rewrite.
        let text2 = format!("{text} tail");
        assert_eq!(
            Text::new_with_wrap_state(text2.clone(), 0, 0, None, Some(Arc::clone(&state)))
                .render(40),
            Text::new(text2.clone(), 0, 0, None).render(40)
        );
        assert_eq!(
            Text::new_with_wrap_state(
                text2.replace('z', "q"),
                0,
                0,
                None,
                Some(Arc::clone(&state))
            )
            .render(80),
            Text::new(text2.replace('z', "q"), 0, 0, None).render(80)
        );
    }
}
