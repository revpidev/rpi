//! Interactive-mode theme helpers — the Rust slice of
//! `packages/coding-agent/src/modes/interactive/theme/theme.ts` @ pi 0.82.1
//! (2efa728) needed by the S4a components.
//!
//! Upstream exposes the active theme as a process global (`theme` getter over
//! `globalThis`, theme.ts:799-816) and builds a `MarkdownTheme` from it
//! (`getMarkdownTheme`, theme.ts:1230-1271). Following the workspace's
//! explicit-injection convention (coding-standards §1.2), rpi components take
//! an `Arc<Theme>`/`Arc<MarkdownTheme>` in their constructors instead; the
//! interactive mode (S4b) owns the single shared instance.

use std::sync::Arc;

use rpi_tui::components::markdown::{
    HighlightFn, MarkdownTheme, StreamingHighlighterFactory, ThemeTextFn,
};

use crate::core::themes::Theme;

/// `getMarkdownTheme` (theme.ts:1230-1271): a `MarkdownTheme` whose style
/// callbacks resolve through the given `Theme`.
///
/// Intentional differences:
/// - `highlightCode` (theme.ts:1230-1255) is ported in
///   `crate::core::highlight` (syntect instead of highlight.js, ADR-0008 /
///   D-051); the hook is attached here so fenced code blocks render colored.
/// - V110-05 (ADR-0052 decision 1, rpi [VARIANT]): the theme also provides a
///   `streaming_highlighter` factory so the active code block is highlighted
///   incrementally (byte-identical to `highlightCode`); upstream re-highlights
///   the whole block every frame.
/// - The theme is passed explicitly instead of read from a global.
pub fn markdown_theme(theme: &Theme) -> Arc<MarkdownTheme> {
    build_markdown_theme(theme, None, true)
}

/// `getMarkdownThemeWithSettings` (interactive-mode.ts:1378-1383 @
/// b4afdddf): the base theme with `markdown.codeBlockIndent` applied.
/// `snapshots.rs` and `MarkdownTheme::identity()` keep the explicit `None`
/// fallback (byte-stable default extraction).
pub fn markdown_theme_with_settings(theme: &Theme, code_block_indent: &str) -> Arc<MarkdownTheme> {
    build_markdown_theme(theme, Some(code_block_indent.to_owned()), true)
}

/// The interactive theme with the incremental highlighter disabled: the
/// whole-block `highlight_code` path of V19-04 (test oracle for V110-05;
/// snapshots and third-party themes built without a factory behave the same).
#[cfg(test)]
pub(crate) fn markdown_theme_full_path_only(theme: &Theme) -> Arc<MarkdownTheme> {
    build_markdown_theme(theme, None, false)
}

fn build_markdown_theme(
    theme: &Theme,
    code_block_indent: Option<String>,
    streaming: bool,
) -> Arc<MarkdownTheme> {
    let fg = |color: &'static str| -> ThemeTextFn {
        let theme = theme.clone();
        Box::new(move |text: &str| theme.fg(color, text))
    };
    let highlight_code: HighlightFn = {
        let theme = theme.clone();
        Box::new(move |code: &str, lang: Option<&str>| -> Vec<String> {
            crate::core::highlight::highlight_code(code, lang, &theme)
        })
    };
    // V110-05: one resumable highlighter per active code block, bound to the
    // same `Theme` instance as `highlight_code` so both paths style alike.
    let streaming_highlighter: Option<StreamingHighlighterFactory> =
        streaming.then(|| -> StreamingHighlighterFactory {
            let theme = theme.clone();
            Box::new(move || {
                Box::new(crate::core::highlight::new_streaming_highlighter(
                    theme.clone(),
                ))
                    as Box<dyn rpi_tui::components::markdown::StreamingCodeHighlighter>
            })
        });
    Arc::new(MarkdownTheme {
        heading: fg("mdHeading"),
        link: fg("mdLink"),
        link_url: fg("mdLinkUrl"),
        code: fg("mdCode"),
        code_block: fg("mdCodeBlock"),
        code_block_border: fg("mdCodeBlockBorder"),
        quote: fg("mdQuote"),
        quote_border: fg("mdQuoteBorder"),
        hr: fg("mdHr"),
        list_bullet: fg("mdListBullet"),
        bold: Box::new(|text: &str| Theme::bold(text)),
        italic: Box::new(|text: &str| Theme::italic(text)),
        strikethrough: Box::new(|text: &str| Theme::strikethrough(text)),
        underline: Box::new(|text: &str| Theme::underline(text)),
        highlight_code: Some(highlight_code),
        streaming_highlighter,
        code_block_indent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::themes::load_theme;

    fn theme() -> Theme {
        load_theme("dark", None).expect("builtin dark theme must load")
    }

    #[test]
    fn markdown_theme_callbacks_resolve_theme_colors() {
        let md = markdown_theme(&theme());
        let heading = (md.heading)("Title");
        assert!(heading.starts_with("\x1b["));
        assert!(heading.ends_with("\x1b[39m"));
        assert!(heading.contains("Title"));
        // Bold callback is plain SGR bold (theme.ts:1262).
        assert_eq!((md.bold)("x"), "\x1b[1mx\x1b[22m");
        assert_eq!((md.italic)("x"), "\x1b[3mx\x1b[23m");
        assert_eq!((md.strikethrough)("x"), "\x1b[9mx\x1b[29m");
        assert_eq!((md.underline)("x"), "\x1b[4mx\x1b[24m");
        // The syntax-highlighting hook is wired (T17-W2, ADR-0008): valid
        // languages produce ANSI-colored lines, invalid ones fall back to the
        // mdCodeBlock color (theme.ts:1166-1168).
        let highlight = md.highlight_code.as_ref().expect("highlight hook wired");
        let rust_lines = highlight("fn main() {}", Some("rust"));
        assert!(rust_lines.len() == 1 && rust_lines[0].contains("\x1b["));
        let fallback = highlight("plain text", Some("notalang"));
        assert_eq!(fallback[0], theme().fg("mdCodeBlock", "plain text"));
        let no_lang = highlight("plain text", None);
        assert_eq!(no_lang[0], theme().fg("mdCodeBlock", "plain text"));
    }

    #[test]
    fn markdown_theme_wires_the_streaming_highlighter_for_the_active_block() {
        // V110-05 FR-B R3: the interactive theme injects the factory; the
        // whole-block-only variant (oracle) and identity themes do not.
        let loaded = theme();
        let _generation = crate::core::themes::THEME_GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let md = markdown_theme(&loaded);
        let factory = md
            .streaming_highlighter
            .as_ref()
            .expect("streaming highlighter factory wired");
        let mut state = factory();
        let first = state.highlight("fn main() {\n    1\n}", Some("rust"));
        assert!(!state.fell_back(), "a first call is a cold start");
        let second = state.highlight("fn main() {\n    1\n}\n", Some("rust"));
        assert!(!state.fell_back());
        // The trailing newline marks the last line complete and is not part
        // of the result (the renderer strips it before `highlight_code`).
        let oracle = (md.highlight_code.as_ref().expect("highlight hook"))(
            "fn main() {\n    1\n}",
            Some("rust"),
        );
        assert_eq!(second.as_ref(), oracle.as_slice());
        assert_eq!(first.len(), 3);
        // The oracle variant is built from a theme loaded before the lock
        // (loading a theme bumps the generation under the same test lock).
        let full_only = markdown_theme_full_path_only(&loaded);
        assert!(!full_only.streaming_highlighter.is_some());
        assert!(!MarkdownTheme::identity().streaming_highlighter.is_some());
    }

    /// V110-05 §4 `active_code_block_incremental_path_is_byte_identical`:
    /// every frame of a streamed code block rendered with the interactive
    /// theme (streaming highlighter) equals the same frame rendered by the
    /// whole-block-only theme — at 80 and 200 columns, across resizes, a
    /// theme switch, `invalidate()` and a transform rewrite of the block.
    /// The whole-block highlighter runs once per active block (cold start)
    /// and once when the transform rewrites it, never on an append frame.
    #[test]
    fn active_code_block_incremental_path_is_byte_identical() {
        use rpi_tui::components::markdown::{Markdown, MarkdownOptions};
        use rpi_tui::tui::Component as _;
        use std::sync::Arc as StdArc;

        let dark = theme();
        let light = load_theme("light", None).expect("builtin light theme");
        let _generation = crate::core::themes::THEME_GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let streaming_dark = markdown_theme(&dark);
        let full_dark = markdown_theme_full_path_only(&dark);
        let streaming_light = markdown_theme(&light);
        let full_light = markdown_theme_full_path_only(&light);
        let code: String = (0..14)
            .map(|i| {
                format!(
                    "pub fn f{i}(x: usize) -> usize {{ /* 注释 {i} 🚀 */ x * {} }}\n",
                    i + 1
                )
            })
            .collect();
        let document = format!("Intro paragraph.\n\n```rust\n{code}```\n\nOutro paragraph.\n");
        // Token-sized deltas so the open line changes every frame and a line
        // completes every ~2 frames; the last delta carries the closing
        // fence and the outro together (the Mermaid replay's shape).
        let mut frames: Vec<String> = Vec::new();
        let mut accumulated = String::new();
        let total = document.chars().count();
        for (i, ch) in document.chars().enumerate() {
            accumulated.push(ch);
            if (i + 1) % 29 == 0 || i + 1 == total {
                frames.push(accumulated.clone());
            }
        }
        assert_eq!(frames.last().map(String::as_str), Some(document.as_str()));
        let transform: rpi_tui::components::markdown::MarkdownTransformFn =
            StdArc::new(|source: &str, _width: usize| {
                // Rewrites the active block once it has grown: a non-prefix
                // change of the code text (fallback + rebuild on the
                // streaming side, a plain re-highlight on the oracle side).
                if source.len() > 300 {
                    source.replace("pub fn", "fn")
                } else {
                    source.to_string()
                }
            });
        let options = MarkdownOptions {
            transform: Some(transform),
            transform_revision: Some(StdArc::new(|| 1)),
            ..MarkdownOptions::default()
        };

        let mut cold_starts = 0usize;
        let mut previous: Option<&String> = None;
        for (index, text) in frames.iter().enumerate() {
            let last = index + 1 == frames.len();
            // Dark theme on every frame; the light theme on the last frame
            // (theme switch); resizes and `invalidate()` every 4th frame.
            let thorough = last || index % 4 == 0;
            for (streaming_theme, full_theme) in [
                (&streaming_dark, &full_dark),
                (&streaming_light, &full_light),
            ]
            .into_iter()
            .filter(|(theme, _)| thorough || StdArc::ptr_eq(theme, &streaming_dark))
            {
                for width in [80usize, 200] {
                    let render =
                        |theme: &StdArc<MarkdownTheme>, options: Option<MarkdownOptions>| {
                            let mut markdown =
                                Markdown::new("", 1, 0, StdArc::clone(theme), None, options);
                            // Emulate the assistant component: the text is
                            // trimmed and the owner reports the trimmed
                            // trailing newline (assistant-message.ts:155-158
                            // @ fb0fe823), so frames ending in `\n`
                            // exercise the complete-last-line shape; the
                            // streaming slot opts in while streaming.
                            markdown.set_streaming_highlight_enabled(true);
                            markdown.set_source_trailing_newline_trimmed(text.ends_with('\n'));
                            markdown.set_text(text.trim());
                            let first = markdown.render_shared(width);
                            if !thorough {
                                return (first.clone(), first.clone(), first.clone(), first);
                            }
                            // Same frame, other width (resize), then back, then an
                            // `invalidate()` (theme generation change) re-render.
                            let resized =
                                markdown.render_shared(if width == 80 { 120 } else { 60 });
                            let back = markdown.render_shared(width);
                            markdown.invalidate();
                            let invalidated = markdown.render_shared(width);
                            (first, resized, back, invalidated)
                        };
                    let streaming = render(streaming_theme, Some(options.clone()));
                    let full = render(full_theme, Some(options.clone()));
                    assert_eq!(streaming.0, full.0, "frame {index} at {width}");
                    assert_eq!(streaming.1, full.1, "frame {index} resized");
                    assert_eq!(streaming.2, full.2, "frame {index} resized back");
                    assert_eq!(streaming.3, full.3, "frame {index} after invalidate");
                }
            }
            // Counting invariant on the streaming side (transform active):
            // the whole-block highlighter runs only when the active block is
            // created or rewritten by the transform, never on an append frame
            // of the transformed text.
            let transform = options.transform.as_ref().expect("transform");
            let transformed_previous = previous.map(|p| transform(p.trim(), 78));
            let transformed_now = transform(text.trim(), 78);
            let append_frame = transformed_previous
                .as_ref()
                .is_some_and(|tp| transformed_now.starts_with(tp.as_str()));
            let first_code_frame = previous.is_some_and(|p| !p.contains("```rust"));
            let mut markdown = Markdown::new(
                "",
                1,
                0,
                StdArc::clone(&streaming_dark),
                None,
                Some(options.clone()),
            );
            markdown.set_streaming_highlight_enabled(true);
            markdown.set_source_trailing_newline_trimmed(text.ends_with('\n'));
            if let Some(previous) = previous {
                markdown.set_source_trailing_newline_trimmed(previous.ends_with('\n'));
                markdown.set_text(previous.trim());
                let _ = markdown.render_shared(80);
                markdown.set_source_trailing_newline_trimmed(text.ends_with('\n'));
            }
            crate::core::highlight::reset_highlight_call_count();
            markdown.set_text(text.trim());
            let _ = markdown.render_shared(80);
            let whole_block_runs = crate::core::highlight::highlight_call_count();
            if !append_frame || first_code_frame {
                cold_starts += whole_block_runs;
            } else {
                assert_eq!(
                    whole_block_runs, 0,
                    "frame {index} is an append frame and must not re-highlight the block"
                );
            }
            previous = Some(text);
        }
        assert!(
            cold_starts >= 2,
            "cold start + transform rewrite expected, got {cold_starts}"
        );
    }

    /// V110-06 R3.2.3 with the real theme: every frame of a streamed code
    /// block laid out through the line cache (the streaming flag on) is
    /// byte-identical to the same frame laid out whole — the same theme with
    /// the flag off (whole-block highlighting every frame, no cache) and the
    /// full-path-only theme — through wraps at three widths, resizes,
    /// `invalidate()`, a following paragraph and the stream end; the cache is
    /// active while the block streams (one shared segment per token line) and
    /// the finished message keeps a single segment.
    #[test]
    fn active_code_block_line_cache_is_byte_identical() {
        use rpi_tui::components::markdown::{Markdown, MarkdownTheme};
        use rpi_tui::tui::Component as _;
        use std::sync::Arc as StdArc;

        let dark = theme();
        let _generation = crate::core::themes::THEME_GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let theme: StdArc<MarkdownTheme> = markdown_theme(&dark);
        let full_only = markdown_theme_full_path_only(&dark);
        let code: String = (0..24)
            .map(|i| {
                format!(
                    "pub fn f{i}(x: usize) -> usize {{ /* 注释 {i} 🚀 crème */ x * {} + {} }}\n",
                    i + 1,
                    "a".repeat(i * 3)
                )
            })
            .collect();
        let document = format!("Intro paragraph.\n\n```rust\n{code}```\n\nOutro paragraph.\n");
        let mut frames: Vec<String> = Vec::new();
        let mut accumulated = String::new();
        for (i, ch) in document.chars().enumerate() {
            accumulated.push(ch);
            if (i + 1) % 37 == 0 || i + 1 == document.chars().count() {
                frames.push(accumulated.clone());
            }
        }
        // A frame that ends exactly on the closing fence: the block is the
        // last top-level block and already closed.
        let closing_fence = document
            .find("```\n\nOutro")
            .map(|index| document[..index + 3].to_string())
            .expect("the closing fence is in the document");
        let at = frames
            .iter()
            .position(|frame| frame.len() > closing_fence.len())
            .unwrap_or(frames.len());
        frames.insert(at, closing_fence);
        let closing_index = at;
        assert_eq!(frames.last().map(String::as_str), Some(document.as_str()));

        let mut cached_frames = 0usize;
        for width in [80usize, 40, 200] {
            // One component per variant, kept across the frames like the
            // assistant component's slots (the cache only acts across frames).
            let mut cached = Markdown::new("", 1, 0, StdArc::clone(&theme), None, None);
            let mut whole = Markdown::new("", 1, 0, StdArc::clone(&theme), None, None);
            let mut full = Markdown::new("", 1, 0, StdArc::clone(&full_only), None, None);
            cached.set_streaming_highlight_enabled(true);
            for (index, text) in frames.iter().enumerate() {
                let trimmed = text.trim();
                // The code block is active from its opening fence until its
                // closing fence is complete.
                let open = trimmed.matches("```").count() % 2 == 1;
                let last = index + 1 == frames.len();
                for markdown in [&mut cached, &mut whole, &mut full] {
                    markdown.set_source_trailing_newline_trimmed(text.ends_with('\n'));
                    markdown.set_text(trimmed);
                }
                if last {
                    // The stream ends on the final frame.
                    cached.set_streaming_highlight_enabled(false);
                }
                let cached_lines = cached.render_shared(width);
                let whole_lines = whole.render_shared(width);
                let full_lines = full.render_shared(width);
                assert_eq!(cached_lines, whole_lines, "frame {index} at {width}");
                assert_eq!(
                    cached_lines, full_lines,
                    "frame {index} at {width} (full-path theme)"
                );
                assert_eq!(
                    cached_lines.to_vec(),
                    whole.render(width),
                    "frame {index} at {width} (boundary)"
                );
                assert_eq!(
                    cached.has_wrapped_prefix(),
                    open,
                    "frame {index} at {width}: the line cache lives while the block is open"
                );
                if open {
                    // One segment per token line of the active block (fence,
                    // lines, closing fence) on top of the whole-layout
                    // segments of the other blocks.
                    assert!(
                        cached_lines.segments().len() >= whole_lines.segments().len() + 2,
                        "frame {index} at {width}: {} vs {}",
                        cached_lines.segments().len(),
                        whole_lines.segments().len()
                    );
                    cached_frames += 1;
                } else if index == closing_index {
                    // The frame that ends on the closing fence: no cache is
                    // kept, but the block still reuses its shared per-line
                    // segments for this frame (it is still the last block).
                    assert!(
                        cached_lines.segments().len() >= whole_lines.segments().len(),
                        "frame {index} at {width}"
                    );
                } else {
                    // Every later frame: the finished block is reused as is
                    // while it stays the last block (per-line segments), and
                    // becomes one segment once it no longer is (whole
                    // re-layout for its spacing) or the stream ends (merge)
                    // — exactly the cache-less variant's segments either way.
                    assert_eq!(
                        cached_lines.segments().len(),
                        whole_lines.segments().len(),
                        "frame {index} at {width}"
                    );
                }
            }
        }
        assert!(cached_frames > 60, "{cached_frames} cached frames");
    }
}
