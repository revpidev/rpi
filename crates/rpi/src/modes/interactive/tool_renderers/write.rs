//! Write tool renderer — port of the `renderCall`/`renderResult` hooks in
//! `packages/coding-agent/src/core/tools/write.ts` (formatWriteCall :136-167,
//! formatWriteResult :169-184, highlight cache :47-126, hooks :232-266)
//! @ pi 0.82.1 (2efa728) (T17).
//!
//! Intentional differences:
//! - Upstream keeps the per-call highlight cache on the call component
//!   instance (`WriteCallRenderComponent.cache`, write.ts:55-61) and reuses
//!   the component via `context.lastComponent`; here the cache lives in the
//!   component's [`RendererStateSlot`] as [`WriteRenderState`] and the visual
//!   component is rebuilt from it on every update (same pattern as the
//!   bash/edit renderers, T17) — the rendered bytes are identical.
//! - `highlightSingleLine` (write.ts:65-68) calls the whole-text
//!   [`highlight_code`] with a newline-free line and takes its first
//!   element: `split("\n")` of a newline-free string yields exactly one
//!   element, so this is equivalent to upstream `highlightCode(line,
//!   lang)[0] ?? ""`.
//! - `renderResult` always returns a component — an empty [`Container`] on
//!   success — because `None` would fall through to the generic fallback
//!   and print `Successfully wrote N bytes` (upstream write/edit show no
//!   result line on success).

use std::sync::{Arc, Mutex};

use rpi_tui::components::text::Text;
use rpi_tui::tui::{Component, Container};
use rpi_tui::utils::TextWrapState;
use serde_json::Value;

use super::render_utils::{normalize_display_text, render_tool_path, replace_tabs, str_value};
use crate::core::highlight::{CodeHighlighter, get_language_from_path, highlight_code};
use crate::core::themes::Theme;
use crate::modes::interactive::components::keybinding_hints::key_hint;
use crate::modes::interactive::components::tool_execution::{
    RenderShell, ResultRenderOptions, ToolDefinition, ToolRenderContext, ToolResultState,
    lock_recover,
};

/// `WRITE_PARTIAL_FULL_HIGHLIGHT_LINES` (write.ts:63): the streaming prefix
/// re-highlighted in full after every incremental update.
const WRITE_PARTIAL_FULL_HIGHLIGHT_LINES: usize = 50;

/// `maxLines` for the collapsed call preview (write.ts:157).
const WRITE_PREVIEW_LINES: usize = 10;

/// Leading lines a cache materializes on construction (rpi#78 A4).
///
/// The collapsed preview renders [`WRITE_PREVIEW_LINES`] lines, and
/// [`refresh_write_highlight_prefix`] re-highlights the first
/// [`WRITE_PARTIAL_FULL_HIGHLIGHT_LINES`] while streaming, so nothing beyond
/// this window can ever reach the screen without an explicit expand. Expanding
/// highlights the rest on demand — a whole-file syntect pass used to run on the
/// driver thread at `argsComplete` for every large write.
const WRITE_HIGHLIGHT_WINDOW_LINES: usize =
    WRITE_PARTIAL_FULL_HIGHLIGHT_LINES + WRITE_PREVIEW_LINES;

/// `WriteHighlightCache` (write.ts:47-53): per tool call, carried by the
/// [`RendererStateSlot`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteHighlightCache {
    /// `rawPath` — the `file_path ?? path` arg; `None` only when the arg is a
    /// non-string (invalid).
    raw_path: Option<String>,
    /// `lang` — the language resolved from `rawPath`; the cache only exists
    /// when a language is recognized (write.ts:81-83).
    lang: &'static str,
    /// `rawContent` — the raw (un-normalized) content the cache covers.
    raw_content: String,
    /// `normalizedLines` — tab-replaced, CR-stripped lines of `rawContent`.
    normalized_lines: Vec<String>,
    /// `highlightedLines` — a *leading prefix* of `normalizedLines`, styled.
    /// Shorter than `normalizedLines` by design when the content outgrows
    /// [`WRITE_HIGHLIGHT_WINDOW_LINES`]; [`highlight_write_window`] extends it
    /// on demand.
    highlighted_lines: Vec<String>,
    /// Whether `highlighted_lines` came from one context-aware block pass over
    /// the current content. Incremental single-line updates clear this; an
    /// argsComplete/expanded render restores it before exposing those lines.
    highlighted_in_context: bool,
}

/// `WriteRenderState` (write.ts:55-61 `WriteCallRenderComponent.cache`): the
/// highlight cache, carried by the [`RendererStateSlot`]. The call component
/// itself is rebuilt from this state on every update (T17).
#[derive(Default)]
pub struct WriteRenderState {
    cache: Mutex<Option<WriteHighlightCache>>,
    /// Reuses the whole-file highlighting of a completed call across update
    /// and expand/collapse renders (V19-04 FR-D, upstream `CodeHighlighter`).
    highlighter: CodeHighlighter,
    /// Resumable wrap of the call preview (V110-07 R4.1.1): the call
    /// component is rebuilt on every update (T17), so the "wrapped up to
    /// byte X" cursor lives here; a content that only grew re-wraps its
    /// open line instead of the 25–41 KiB single-line preview.
    wrap_state: Arc<Mutex<TextWrapState>>,
}

/// `highlightSingleLine` (write.ts:65-68): `highlightCode(line, lang)[0] ?? ""`.
/// [`highlight_code`] is a whole-text API; a newline-free single line splits
/// into exactly one element, so taking the first is equivalent — see the
/// module doc.
fn highlight_single_line(line: &str, lang: &str, theme: &Theme) -> String {
    highlight_code(line, Some(lang), theme)
        .into_iter()
        .next()
        .unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    static PREFIX_REFRESH_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `refreshWriteHighlightPrefix` (write.ts:70-79): re-highlight the first
/// [`WRITE_PARTIAL_FULL_HIGHLIGHT_LINES`] lines as one block so multi-line
/// constructs that streaming per-line highlighting misses are corrected.
fn refresh_write_highlight_prefix(cache: &mut WriteHighlightCache, theme: &Theme) {
    #[cfg(test)]
    PREFIX_REFRESH_COUNT.with(|count| count.set(count.get() + 1));
    let prefix_count = WRITE_PARTIAL_FULL_HIGHLIGHT_LINES
        .min(cache.normalized_lines.len())
        .min(cache.highlighted_lines.len());
    if prefix_count == 0 {
        return;
    }
    let prefix_source = cache.normalized_lines[..prefix_count].join("\n");
    let prefix_highlighted = highlight_code(&prefix_source, Some(cache.lang), theme);
    for i in 0..prefix_count {
        // `prefixHighlighted[i] ?? highlightSingleLine(...)` (write.ts:76-78).
        cache.highlighted_lines[i] = prefix_highlighted.get(i).cloned().unwrap_or_else(|| {
            highlight_single_line(&cache.normalized_lines[i], cache.lang, theme)
        });
    }
}

/// `rebuildWriteHighlightCacheFull` (write.ts:81-93): normalize the whole
/// content and materialize only the leading highlight window; the rest is
/// highlighted on expand. Rendered bytes are unchanged: syntect's output for
/// line *i* depends only on the text before it, so highlighting a prefix as one
/// block equals the prefix of a whole-file highlight (the property the
/// prefix-refresh deviation already relies on).
fn rebuild_write_highlight_cache(
    raw_path: Option<String>,
    file_content: &str,
    theme: &Theme,
) -> Option<WriteHighlightCache> {
    // `rawPath ? getLanguageFromPath(rawPath) : undefined; if (!lang) return
    // undefined` (write.ts:82-83) — an empty path resolves to no language.
    let lang = raw_path.as_deref().and_then(get_language_from_path)?;
    let display_content = normalize_display_text(file_content);
    let normalized = replace_tabs(&display_content);
    let mut cache = WriteHighlightCache {
        raw_path,
        lang,
        raw_content: file_content.to_string(),
        normalized_lines: normalized.split('\n').map(str::to_string).collect(),
        highlighted_lines: Vec::new(),
        highlighted_in_context: false,
    };
    highlight_write_window(&mut cache, WRITE_HIGHLIGHT_WINDOW_LINES, theme, false);
    Some(cache)
}

/// Highlight the leading `needed` lines of `cache` as one block.
///
/// Idempotent during streaming: an already-covered prefix is left alone unless
/// the caller requires context-correct output (argsComplete or expanded). That
/// corrects incremental single-line tails once without re-running syntect on
/// every delta.
fn highlight_write_window(
    cache: &mut WriteHighlightCache,
    needed: usize,
    theme: &Theme,
    require_context: bool,
) {
    let needed = needed.min(cache.normalized_lines.len());
    if cache.highlighted_lines.len() >= needed && (!require_context || cache.highlighted_in_context)
    {
        return;
    }
    let source = cache.normalized_lines[..needed].join("\n");
    let mut lines = highlight_code(&source, Some(cache.lang), theme);
    // `highlight_code` keeps the trailing empty element of a text that ends
    // with a newline; pin the length anyway so indexing never depends on it.
    lines.resize(needed, String::new());
    lines.truncate(needed);
    cache.highlighted_lines = lines;
    cache.highlighted_in_context = true;
}

/// Lines to materialize for a render: every normalized line when expanded,
/// else the leading window.
fn highlight_window(expanded: bool, total_lines: usize) -> usize {
    if expanded {
        total_lines
    } else {
        WRITE_HIGHLIGHT_WINDOW_LINES.min(total_lines)
    }
}

/// `updateWriteHighlightCacheIncremental` (write.ts:95-126): keep the cache
/// in sync with a growing (streamed) content. Only the delta segment is
/// appended and highlighted; the first [`WRITE_PARTIAL_FULL_HIGHLIGHT_LINES`]
/// lines are then re-highlighted in full. A changed path/language or a
/// non-prefix content change falls back to a full rebuild.
fn update_write_highlight_cache_incremental(
    cache: Option<WriteHighlightCache>,
    raw_path: Option<String>,
    file_content: &str,
    theme: &Theme,
) -> Option<WriteHighlightCache> {
    let lang = raw_path.as_deref().and_then(get_language_from_path)?;
    let Some(mut cache) = cache else {
        return rebuild_write_highlight_cache(raw_path, file_content, theme);
    };
    if cache.lang != lang || cache.raw_path != raw_path {
        return rebuild_write_highlight_cache(raw_path, file_content, theme);
    }
    if !file_content.starts_with(&cache.raw_content) {
        return rebuild_write_highlight_cache(raw_path, file_content, theme);
    }
    if file_content.len() == cache.raw_content.len() {
        return Some(cache);
    }

    let delta_raw = &file_content[cache.raw_content.len()..];
    let delta_normalized = replace_tabs(&normalize_display_text(delta_raw));
    cache.raw_content = file_content.to_string();
    cache.highlighted_in_context = false;
    // write.ts:111-114: a fresh cache always has at least one (empty) line
    // from the split; the guard is kept for parity.
    if cache.normalized_lines.is_empty() {
        cache.normalized_lines.push(String::new());
    }
    let segments: Vec<&str> = delta_normalized.split('\n').collect();
    // write.ts:116-119: the first delta segment continues the current last
    // line (the previous content was its prefix).
    let last_index = cache.normalized_lines.len() - 1;
    // Once the streamed content has grown past the prefix window, the
    // joined first-`WRITE_PARTIAL_FULL_HIGHLIGHT_LINES`-lines block is
    // byte-stable — re-running syntect over it on every delta is provably
    // redundant (upstream recomputes it anyway because highlight.js makes
    // that cheap; syntect does not — this is the 300+ line streaming-write
    // hot path). Refresh only while the delta actually touched the window.
    let delta_touches_prefix = last_index < WRITE_PARTIAL_FULL_HIGHLIGHT_LINES;
    cache.normalized_lines[last_index].push_str(segments[0]);
    // rpi#78 A4: lines past the highlight window are never rendered while
    // collapsed, so they are appended unhighlighted and materialized only by
    // `highlight_write_window` (expand).
    if last_index < cache.highlighted_lines.len() {
        cache.highlighted_lines[last_index] =
            highlight_single_line(&cache.normalized_lines[last_index], cache.lang, theme);
    }
    for segment in &segments[1..] {
        cache.normalized_lines.push((*segment).to_string());
        if cache.normalized_lines.len() <= WRITE_HIGHLIGHT_WINDOW_LINES {
            cache
                .highlighted_lines
                .push(highlight_single_line(segment, cache.lang, theme));
        }
    }
    if delta_touches_prefix {
        refresh_write_highlight_prefix(&mut cache, theme);
    }
    Some(cache)
}

/// Length after `trimTrailingEmptyLines` semantics, computed in place
/// (write.ts:128-134) without materializing a copy of the vec.
fn trailing_trimmed_len(lines: &[String]) -> usize {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].is_empty() {
        end -= 1;
    }
    end
}

/// `maxLines` for the preview: all lines when expanded, else the collapsed
/// clamped count (write.ts:156-159).
fn preview_max_lines(expanded: bool, total_lines: usize) -> usize {
    if expanded {
        total_lines
    } else {
        WRITE_PREVIEW_LINES.min(total_lines)
    }
}

/// `formatWriteCall` (write.ts:136-167).
///
/// Perf deviation: upstream clones the full `renderedLines` array every
/// call. This runs per streaming delta; the cached lines are borrowed in
/// place and only the rendered prefix (`max_lines` entries) is cloned.
/// Rendered bytes are identical.
#[cfg(test)]
fn format_write_call(
    args: &Value,
    expanded: bool,
    theme: &Theme,
    cache: Option<&WriteHighlightCache>,
    cwd: &str,
) -> String {
    format_write_call_with(args, expanded, theme, cache, cwd, None)
}

/// `formatWriteCall` with an optional per-row highlighter (V19-04 FR-D): the
/// completed-call path (no incremental cache) reuses its last whole-file
/// result across update/expand/collapse renders.
fn format_write_call_with(
    args: &Value,
    expanded: bool,
    theme: &Theme,
    cache: Option<&WriteHighlightCache>,
    cwd: &str,
    highlighter: Option<&CodeHighlighter>,
) -> String {
    let raw_path = file_path_or_path(args);
    let file_content = str_value(args.get("content"));
    let path_display = render_tool_path(raw_path.clone(), theme, cwd, None);
    let mut text = format!(
        "{} {path_display}",
        theme.fg("toolTitle", &Theme::bold("write"))
    );

    let Some(file_content) = file_content else {
        // write.ts:148-149: a non-string content is invalid.
        text.push_str(&format!(
            "\n\n{}",
            theme.fg("error", "[invalid content arg - expected string]")
        ));
        return text;
    };
    // write.ts:150: empty content is falsy — no preview.
    if !file_content.is_empty() {
        let lang = raw_path.as_deref().and_then(get_language_from_path);
        // `renderedLines` (write.ts:152-154): cached (or whole-text
        // highlighted) lines for a recognized language, else the normalized
        // raw lines. The cached lines are borrowed in place and only the
        // rendered prefix (`max_lines` entries) is cloned.
        let (total_lines, max_lines, body): (usize, usize, String) = if lang.is_some() {
            match cache {
                Some(cache) => {
                    let total = trailing_trimmed_len(&cache.normalized_lines);
                    let max = preview_max_lines(expanded, total);
                    // `render_call` materialized at least `max` lines before
                    // formatting; the window keeps the slice in range.
                    let body = cache
                        .highlighted_lines
                        .get(..max)
                        .map(|lines| lines.to_vec().join("\n"))
                        .unwrap_or_default();
                    (total, max, body)
                }
                None => {
                    let source = replace_tabs(&normalize_display_text(&file_content));
                    let lines = match highlighter {
                        Some(highlighter) => highlighter.highlight(&source, lang, theme),
                        None => highlight_code(&source, lang, theme).into(),
                    };
                    let total = trailing_trimmed_len(&lines);
                    let max = preview_max_lines(expanded, total);
                    let body = lines[..max].join("\n");
                    (total, max, body)
                }
            }
        } else {
            let display = normalize_display_text(&file_content);
            let lines: Vec<&str> = display.split('\n').collect();
            let mut total = lines.len();
            while total > 0 && lines[total - 1].is_empty() {
                total -= 1;
            }
            let max = preview_max_lines(expanded, total);
            let body = lines[..max]
                .iter()
                .map(|line| theme.fg("toolOutput", &replace_tabs(line)))
                .collect::<Vec<_>>()
                .join("\n");
            (total, max, body)
        };
        text.push_str(&format!("\n\n{body}"));
        let remaining = total_lines.saturating_sub(max_lines);
        if remaining > 0 {
            // write.ts:162: `... (N more lines, M total, <key> to expand)`.
            text.push_str(&format!(
                "{} {}{}",
                theme.fg(
                    "muted",
                    &format!("\n... ({remaining} more lines, {total_lines} total,")
                ),
                key_hint(theme, "app.tools.expand", "to expand"),
                theme.fg("muted", ")")
            ));
        }
    }
    text
}

/// `str(args?.file_path ?? args?.path)` (write.ts:143): nullish coalescing —
/// `file_path` wins unless it is null/undefined; `str` maps strings to
/// themselves, null/undefined to `""`, anything else to `None` (invalid arg).
fn file_path_or_path(args: &Value) -> Option<String> {
    match args.get("file_path") {
        None | Some(Value::Null) => str_value(args.get("path")),
        Some(value) => str_value(Some(value)),
    }
}

/// `formatWriteResult` (write.ts:169-184): `None` on success (no result
/// line), the error text on error.
fn format_write_result(result: &ToolResultState, theme: &Theme, is_error: bool) -> Option<String> {
    if !is_error {
        return None;
    }
    // `result.content.filter(c => c.type === "text").map(c => c.text ||
    // "").join("\n")` (write.ts:176-179) — the raw join, without the
    // sanitize/strip-ANSI pass of `getTextOutput`.
    let output = result
        .content
        .iter()
        .filter(|c| c.kind == "text")
        .map(|c| c.text.as_deref().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    if output.is_empty() {
        return None;
    }
    Some(format!("\n{}", theme.fg("error", &output)))
}

/// The write tool's render definition (write.ts:186-268).
pub struct WriteToolRenderer;

impl ToolDefinition for WriteToolRenderer {
    fn render_call(
        &self,
        args: &Value,
        theme: &Theme,
        context: &ToolRenderContext,
    ) -> Option<Box<dyn Component>> {
        let state = context.state.get_or_init::<WriteRenderState>();
        let raw_path = file_path_or_path(args);
        let file_content = str_value(args.get("content"));
        let mut cache = lock_recover(&state.cache);
        // write.ts:238-244: a null content clears the cache; otherwise the
        // cache is rebuilt in full once the args are complete, and updated
        // incrementally while the content streams.
        if let Some(file_content) = file_content.as_deref() {
            if context.args_complete {
                // The completed call refreshes at most once per content: later
                // `update_display` passes (result arrival, expand, resize) reuse
                // a cache that already covers this exact content instead of
                // re-running syntect (write perf on 300+ line writes). The
                // window is materialized below; expanding highlights the rest.
                let cache_is_current = cache.as_ref().is_some_and(|cache| {
                    cache.raw_path == raw_path && cache.raw_content == file_content
                });
                if !cache_is_current {
                    *cache = rebuild_write_highlight_cache(raw_path, file_content, theme);
                }
            } else {
                *cache = update_write_highlight_cache_incremental(
                    cache.take(),
                    raw_path,
                    file_content,
                    theme,
                );
            }
        } else {
            *cache = None;
        }
        // Materialize the render window (all lines when expanded) — the only
        // place a whole-file highlight can still be triggered, and only from an
        // explicit expand.
        if let Some(cache) = cache.as_mut() {
            let all = cache.normalized_lines.len();
            highlight_write_window(
                cache,
                highlight_window(context.expanded, all),
                theme,
                context.args_complete || context.expanded,
            );
        }
        Some(Box::new(Text::new_with_wrap_state(
            format_write_call_with(
                args,
                context.expanded,
                theme,
                cache.as_ref(),
                &context.cwd,
                Some(&state.highlighter),
            ),
            0,
            0,
            None,
            Some(Arc::clone(&state.wrap_state)),
        )))
    }

    fn render_result(
        &self,
        result: &ToolResultState,
        _options: ResultRenderOptions,
        theme: &Theme,
        context: &ToolRenderContext,
    ) -> Option<Box<dyn Component>> {
        // write.ts:256-266: success renders an empty container (a fresh one
        // per update, T17); the error text renders as a `Text`.
        match format_write_result(result, theme, context.is_error) {
            Some(output) => Some(Box::new(Text::new(output, 0, 0, None))),
            None => Some(Box::new(Container::new())),
        }
    }

    fn render_shell(&self) -> Option<RenderShell> {
        // No `renderShell` in the upstream definition → `undefined`.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::themes::load_theme;
    use crate::modes::interactive::components::tool_execution::{
        RendererStateSlot, ToolResultContentLoose,
    };
    use rpi_tui::tui::RenderHandle;
    use serde_json::json;

    fn theme() -> Theme {
        load_theme("dark", None).expect("builtin dark theme")
    }

    fn context(state: &RendererStateSlot) -> ToolRenderContext {
        ToolRenderContext {
            args: json!({}),
            tool_call_id: "call_1".to_owned(),
            render_handle: RenderHandle::new(|| {}),
            invalidate: RenderHandle::new(|| {}),
            state: state.clone(),
            cwd: "/cwd".to_owned(),
            execution_started: true,
            args_complete: true,
            is_partial: true,
            expanded: false,
            show_images: false,
            is_error: false,
            duration_ms: None,
            output_pad: 0,
            terminal_width: 0,
        }
    }

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\u{1b}' if chars.peek() == Some(&'[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == 'm' {
                            break;
                        }
                    }
                }
                // OSC 8 hyperlink (`ESC]8;;..ESC\`): strip it too, so exact
                // assertions are independent of the process-global terminal
                // capability cache that other tests mutate.
                '\u{1b}' if chars.peek() == Some(&']') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\u{1b}' {
                            chars.next(); // `\` of the `ESC\` terminator
                            break;
                        }
                    }
                }
                _ => out.push(c),
            }
        }
        out
    }

    /// Render the call component and strip ANSI + per-line width padding.
    fn call_text(
        renderer: &WriteToolRenderer,
        args: &Value,
        theme: &Theme,
        ctx: &ToolRenderContext,
    ) -> String {
        let component = renderer
            .render_call(args, theme, ctx)
            .expect("call component");
        component
            .render(80)
            .iter()
            .map(|line| strip_ansi(line).trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn render_shell_is_default() {
        // No `renderShell` in the upstream definition → `None` (undefined),
        // which the merge resolves to the default box.
        assert_eq!(WriteToolRenderer.render_shell(), None);
    }

    #[test]
    fn call_renders_title_and_path_variants() {
        let theme = theme();
        // Empty content: header only.
        let text = format_write_call(
            &json!({"path": "src/main.rs", "content": ""}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(strip_ansi(&text), "write src/main.rs");
        // Missing content is `str(undefined)` → "" → same.
        let text = format_write_call(&json!({"path": "src/main.rs"}), false, &theme, None, "/cwd");
        assert_eq!(strip_ansi(&text), "write src/main.rs");
        // file_path wins over path.
        let text = format_write_call(
            &json!({"path": "a.rs", "file_path": "b.rs", "content": "x"}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(strip_ansi(&text), "write b.rs\n\nx");
        // file_path null falls back to path.
        let text = format_write_call(
            &json!({"path": "a.rs", "file_path": null, "content": "x"}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(strip_ansi(&text), "write a.rs\n\nx");
        // Missing path → muted `...`; non-string path → invalid-arg text.
        let missing = format_write_call(&json!({"content": "x"}), false, &theme, None, "/cwd");
        assert!(strip_ansi(&missing).contains("write ..."));
        let invalid = format_write_call(
            &json!({"path": 42, "content": "x"}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert!(strip_ansi(&invalid).contains("[invalid arg]"));
    }

    #[test]
    fn call_shows_invalid_content_arg_only_for_non_strings() {
        let theme = theme();
        // A non-string content is invalid (write.ts:148-149).
        let invalid = format_write_call(
            &json!({"path": "a.rs", "content": 42}),
            false,
            &theme,
            None,
            "/cwd",
        );
        let stripped = strip_ansi(&invalid);
        assert!(stripped.starts_with("write a.rs\n\n"));
        assert!(stripped.ends_with("[invalid content arg - expected string]"));
        // `str(null)` is "" → falsy, no error line.
        let null_content = format_write_call(
            &json!({"path": "a.rs", "content": null}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(strip_ansi(&null_content), "write a.rs");
    }

    #[test]
    fn call_collapses_to_10_lines_with_verbatim_hint() {
        let theme = theme();
        let content = (1..=15)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format_write_call(
            &json!({"path": "notes.txt", "content": content}),
            false,
            &theme,
            None,
            "/cwd",
        );
        let stripped = strip_ansi(&text);
        assert!(stripped.contains("line1"));
        assert!(stripped.contains("line10"));
        assert!(!stripped.contains("line11"));
        assert!(stripped.contains("\n... (5 more lines, 15 total, ctrl+o to expand)"));
    }

    #[test]
    fn call_expanded_shows_all_lines_without_hint() {
        let theme = theme();
        let content = (1..=15)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format_write_call(
            &json!({"path": "notes.txt", "content": content}),
            true,
            &theme,
            None,
            "/cwd",
        );
        let stripped = strip_ansi(&text);
        assert!(stripped.contains("line15"));
        assert!(!stripped.contains("more lines"));
    }

    #[test]
    fn call_trims_trailing_empty_lines_and_replaces_tabs() {
        let theme = theme();
        // Trailing empty lines are trimmed; the total counts trimmed lines.
        let text = format_write_call(
            &json!({"path": "notes.txt", "content": "a\nb\n\n\n"}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(strip_ansi(&text), "write notes.txt\n\na\nb");
        // 12 real lines + trailing empties → trimmed total of 12.
        let mut content = (1..=12)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        content.push_str("\n\n\n");
        let text = format_write_call(
            &json!({"path": "notes.txt", "content": content}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert!(strip_ansi(&text).contains("\n... (2 more lines, 12 total, ctrl+o to expand)"));
        // Tabs become three spaces (no lang: per-line toolOutput coloring).
        let tabbed = format_write_call(
            &json!({"path": "notes.txt", "content": "a\tb"}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(strip_ansi(&tabbed), "write notes.txt\n\na   b");
        assert!(tabbed.contains(&theme.fg("toolOutput", "a   b")));
        // The in-place trim helper itself (same semantics as upstream
        // `trimTrailingEmptyLines`, without the vec copy).
        assert_eq!(
            trailing_trimmed_len(&["a".to_string(), String::new(), String::new()]),
            1
        );
        assert_eq!(trailing_trimmed_len(&[String::new(), String::new()]), 0);
    }

    #[test]
    fn call_highlights_known_languages_and_strips_back_to_source() {
        let theme = theme();
        let content = "fn main() {\n    let x = 1;\n}";
        // Recognized language (src.rs): syntax-colored lines whose stripped
        // form equals the source verbatim.
        let text = format_write_call(
            &json!({"path": "src.rs", "content": content}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(
            strip_ansi(&text),
            "write src.rs\n\nfn main() {\n    let x = 1;\n}"
        );
        assert!(
            text.contains(theme.get_fg_ansi("syntaxType").as_str()),
            "fn/let must be syntaxType"
        );
        assert!(
            text.contains(theme.get_fg_ansi("syntaxNumber").as_str()),
            "1 must be syntaxNumber"
        );
        // No recognized language (notes.txt): plain lines, toolOutput colored.
        let plain = format_write_call(
            &json!({"path": "notes.txt", "content": content}),
            false,
            &theme,
            None,
            "/cwd",
        );
        assert_eq!(
            strip_ansi(&plain),
            "write notes.txt\n\nfn main() {\n    let x = 1;\n}"
        );
        for line in content.split('\n') {
            assert!(
                plain.contains(&theme.fg("toolOutput", line)),
                "line must be toolOutput colored: {line}"
            );
        }
    }

    #[test]
    fn call_highlights_dart_nix_groovy_and_gradle() {
        for (path, code) in [
            ("Main.dart", "void main() { print('hi'); }"),
            ("flake.nix", "{ name = \"demo\"; }"),
            ("Build.groovy", "class Demo { String value = 'hi' }"),
            ("build.gradle", "plugins { id 'java' }"),
        ] {
            let rendered = format_write_call(
                &json!({"path": path, "content": code}),
                false,
                &theme(),
                None,
                "/cwd",
            );
            assert!(rendered.contains('\x1b'), "{path} should be highlighted");
            assert!(strip_ansi(&rendered).ends_with(code), "{path}");
        }
    }

    #[test]
    fn streaming_preview_grows_incrementally_and_clamps_at_10_lines() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let mut ctx = context(&state);
        ctx.args_complete = false;

        // Feed the content one line at a time without argsComplete: the
        // incremental cache (write.ts:95-126) must track the preview line by
        // line while the collapsed height stays clamped at 10 lines.
        let mut content = String::new();
        for i in 1..=15 {
            content.push_str(&format!("line{i}\n"));
            ctx.args = json!({"path": "src.rs", "content": content});
            let stripped = call_text(&renderer, &ctx.args, &theme, &ctx);
            assert!(stripped.contains("write src.rs"), "title stays: {stripped}");
            let body_lines = stripped.lines().filter(|l| l.starts_with("line")).count();
            assert_eq!(body_lines, i.min(10), "step {i}: {stripped}");
            let shown: Vec<&str> = stripped.lines().collect();
            if i <= 10 {
                assert!(
                    shown.contains(&format!("line{i}").as_str()),
                    "step {i} must show the new line"
                );
            } else {
                assert!(
                    !shown.contains(&format!("line{i}").as_str()),
                    "step {i}: the new line must stay clamped"
                );
                assert!(
                    stripped.contains("more lines"),
                    "step {i}: the clamp hint must show"
                );
            }
        }

        // Final collapsed state: 10 lines + the verbatim expand hint.
        let stripped = call_text(&renderer, &ctx.args, &theme, &ctx);
        assert!(stripped.contains("\n... (5 more lines, 15 total, ctrl+o to expand)"));

        // The incremental cache converged on the full highlight: with < 50
        // lines the prefix refresh re-highlights everything, so the cache
        // matches a fresh rebuild line for line. The cache guard must drop
        // before the argsComplete render below re-locks the same mutex.
        {
            let render_state = state.get_or_init::<WriteRenderState>();
            let cache = lock_recover(&render_state.cache);
            let cache = cache.as_ref().expect("streaming cache");
            let fresh = rebuild_write_highlight_cache(Some("src.rs".to_string()), &content, &theme)
                .expect("fresh cache");
            assert_eq!(cache.raw_content, fresh.raw_content);
            assert_eq!(cache.normalized_lines, fresh.normalized_lines);
            assert_eq!(cache.highlighted_lines, fresh.highlighted_lines);
        }

        // argsComplete switches to the full-rebuild path (write.ts:239-240)
        // without changing the rendered bytes.
        ctx.args_complete = true;
        let stripped_full = call_text(&renderer, &ctx.args, &theme, &ctx);
        assert_eq!(stripped_full, stripped);
    }

    #[test]
    fn incremental_cache_rebuild_conditions() {
        let theme = theme();
        // No recognized language → no cache (write.ts:82-83, 100-101).
        assert!(
            rebuild_write_highlight_cache(Some("notes.txt".to_string()), "x", &theme).is_none()
        );
        assert!(
            update_write_highlight_cache_incremental(
                None,
                Some("notes.txt".to_string()),
                "x",
                &theme
            )
            .is_none()
        );
        // An empty path resolves to no language either (`rawPath ? …`).
        assert!(
            update_write_highlight_cache_incremental(None, Some(String::new()), "x", &theme)
                .is_none()
        );

        // Prefix growth updates the cache in place.
        let cache =
            rebuild_write_highlight_cache(Some("src.rs".to_string()), "fn main() {\n", &theme)
                .expect("cache");
        let updated = update_write_highlight_cache_incremental(
            Some(cache),
            Some("src.rs".to_string()),
            "fn main() {\n    let x = 1;\n",
            &theme,
        )
        .expect("cache");
        assert_eq!(updated.raw_content, "fn main() {\n    let x = 1;\n");
        assert_eq!(
            updated.normalized_lines,
            vec!["fn main() {", "    let x = 1;", ""]
        );
        assert_eq!(
            updated.highlighted_lines.len(),
            updated.normalized_lines.len()
        );

        // Content unchanged → the cache is returned as-is.
        let unchanged = update_write_highlight_cache_incremental(
            Some(updated.clone()),
            Some("src.rs".to_string()),
            "fn main() {\n    let x = 1;\n",
            &theme,
        )
        .expect("cache");
        assert_eq!(unchanged, updated);

        // A different path (and language) rebuilds from scratch.
        let rebuilt = update_write_highlight_cache_incremental(
            Some(updated),
            Some("src.py".to_string()),
            "fn main() {\n    let x = 1;\n",
            &theme,
        )
        .expect("cache");
        assert_eq!(rebuilt.lang, "python");
        assert_eq!(rebuilt.raw_path.as_deref(), Some("src.py"));

        // Non-prefix growth rebuilds (an append would corrupt the line).
        let cache = rebuild_write_highlight_cache(Some("src.rs".to_string()), "a\nb", &theme)
            .expect("cache");
        let rebuilt = update_write_highlight_cache_incremental(
            Some(cache),
            Some("src.rs".to_string()),
            "a\nc",
            &theme,
        )
        .expect("cache");
        assert_eq!(rebuilt.normalized_lines, vec!["a", "c"]);

        // A rebuild materializes the leading highlight window only
        // (rpi#78 A4): lines past it cannot reach a collapsed preview.
        let tall: String = (1..=200).map(|i| format!("let v{i} = {i};\n")).collect();
        let tall_cache = rebuild_write_highlight_cache(Some("src.rs".to_string()), &tall, &theme)
            .expect("cache");
        assert_eq!(tall_cache.normalized_lines.len(), 201);
        assert_eq!(
            tall_cache.highlighted_lines.len(),
            WRITE_HIGHLIGHT_WINDOW_LINES,
            "a rebuild must not highlight the whole file"
        );
        // The incremental fallbacks (path/language change, non-prefix growth)
        // rebuild the same windowed cache.
        let fallback = update_write_highlight_cache_incremental(
            Some(
                rebuild_write_highlight_cache(Some("src.rs".to_string()), "a\nb", &theme)
                    .expect("cache"),
            ),
            Some("src.rs".to_string()),
            &tall,
            &theme,
        )
        .expect("cache");
        assert_eq!(
            fallback.highlighted_lines.len(),
            WRITE_HIGHLIGHT_WINDOW_LINES
        );
    }

    /// Perf regression (300+ line streaming writes): once the streamed
    /// content grows past the `WRITE_PARTIAL_FULL_HIGHLIGHT_LINES` window,
    /// the joined prefix block is byte-stable — re-highlighting it on every
    /// delta is redundant and must be skipped, while deltas inside the
    /// window still refresh it.
    #[test]
    fn prefix_refresh_is_skipped_beyond_the_prefix_window() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let mut ctx = context(&state);
        ctx.args_complete = false;

        PREFIX_REFRESH_COUNT.with(|count| count.set(0));
        let total_lines = 120usize;
        let mut content = String::new();
        for i in 1..=total_lines {
            content.push_str(&format!("let v{i} = {i};\n"));
            ctx.args = json!({"path": "src.rs", "content": content});
            let _ = renderer.render_call(&ctx.args, &theme, &ctx);
        }
        let refreshes = PREFIX_REFRESH_COUNT.with(|count| count.get());
        // Line-count bookkeeping: after delta i the cache holds i content
        // lines plus the trailing empty split element, so the modified-line
        // index at delta i is i (for i ≥ 2; delta 1 is a fresh full rebuild
        // and does not count). Deltas with index < 50 — i.e. deltas 2..=50 —
        // refresh (49 total); deltas 51..=120 must not.
        assert_eq!(refreshes, 49, "only in-window deltas may refresh");

        // The rendered bytes are unaffected: the clamped preview still shows
        // the first 10 lines with the correct count hint.
        let stripped = call_text(&renderer, &ctx.args, &theme, &ctx);
        assert!(stripped.contains("let v1 = 1;"));
        assert!(stripped.contains("let v10 = 10;"));
        assert!(!stripped.contains("let v11 = 11;"));
        assert!(stripped.contains("more lines, 120 total"));
    }

    /// Perf regression: after `args_complete`, repeated `render_call` passes
    /// with unchanged content must not re-run the full-file highlight
    /// (result arrival / expand / resize all re-render the call).
    /// Incremental single-line tails must be corrected when exposed, even when
    /// their vector already covers the requested window (rpi#78 review).
    #[test]
    fn streamed_write_expansion_restores_multiline_syntax_context() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let lines: Vec<String> = (1..=60)
            .map(|i| match i {
                50 => "/* block comment starts".to_owned(),
                51..=54 => format!("comment line {i}"),
                55 => "*/".to_owned(),
                _ => format!("let v{i} = {i};"),
            })
            .collect();
        let prefix = lines[..50].join("\n");
        let content = lines.join("\n");
        let whole = highlight_code(
            &replace_tabs(&normalize_display_text(&content)),
            Some("rust"),
            &theme,
        );
        let mut ctx = context(&state);
        ctx.args_complete = false;
        ctx.args = json!({"path": "src.rs", "content": prefix});
        let _ = call_text(&renderer, &ctx.args, &theme, &ctx);
        ctx.args = json!({"path": "src.rs", "content": content});
        let _ = call_text(&renderer, &ctx.args, &theme, &ctx);
        {
            let render_state = state.get_or_init::<WriteRenderState>();
            let cache = lock_recover(&render_state.cache);
            let cache = cache.as_ref().expect("streamed cache");
            assert!(!cache.highlighted_in_context);
            assert_eq!(cache.highlighted_lines.len(), 60);
            assert_ne!(
                cache.highlighted_lines, whole,
                "the test must exercise context-free tail lines"
            );
        }

        ctx.expanded = true;
        let _ = call_text(&renderer, &ctx.args, &theme, &ctx);
        let render_state = state.get_or_init::<WriteRenderState>();
        let cache = lock_recover(&render_state.cache);
        let cache = cache.as_ref().expect("expanded cache");
        assert!(cache.highlighted_in_context);
        assert_eq!(cache.highlighted_lines, whole);
    }

    /// rpi#78 A4: a collapsed `write` materializes only the leading highlight
    /// window (the visible lines plus the streaming prefix block), and expanding
    /// finishes the file off-thread-demand — the rendered bytes stay identical
    /// to the pre-fix whole-file highlight.
    #[test]
    fn expanded_write_matches_a_whole_file_highlight() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let content: String = (1..=120)
            .map(|i| format!("let v{i} = {i}; // 注{i}\n"))
            .collect();
        let whole = highlight_code(
            &replace_tabs(&normalize_display_text(&content)),
            Some("rust"),
            &theme,
        );

        let mut ctx = context(&state);
        ctx.args_complete = true;
        ctx.args = json!({"path": "src.rs", "content": content});
        let collapsed = call_text(&renderer, &ctx.args, &theme, &ctx);
        assert!(collapsed.contains("more lines, 120 total"), "{collapsed}");
        {
            let render_state = state.get_or_init::<WriteRenderState>();
            let cache = lock_recover(&render_state.cache);
            let cache = cache.as_ref().expect("cache");
            assert_eq!(cache.highlighted_lines.len(), WRITE_HIGHLIGHT_WINDOW_LINES);
            // The materialized window is the prefix of a whole-file highlight.
            assert_eq!(
                cache.highlighted_lines,
                whole[..WRITE_HIGHLIGHT_WINDOW_LINES].to_vec(),
                "the window must be byte-identical to a whole-file highlight"
            );
        }

        ctx.expanded = true;
        let expanded = call_text(&renderer, &ctx.args, &theme, &ctx);
        {
            let render_state = state.get_or_init::<WriteRenderState>();
            let cache = lock_recover(&render_state.cache);
            let cache = cache.as_ref().expect("cache");
            assert_eq!(
                cache.highlighted_lines, whole,
                "expanding must finish the whole-file highlight"
            );
        }
        assert!(
            expanded.contains("let v120 = 120;"),
            "expand shows the tail"
        );
        assert!(
            !expanded.contains("more lines"),
            "expand drops the clamp hint"
        );
    }

    #[test]
    fn args_complete_reuses_full_cache_across_updates() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let content: String = (1..=80).map(|i| format!("let v{i} = {i};\n")).collect();

        // First completed render builds the full cache.
        let ctx = {
            let mut ctx = context(&state);
            ctx.args_complete = true;
            ctx.args = json!({"path": "src.rs", "content": content});
            ctx
        };
        let first = renderer.render_call(&ctx.args, &theme, &ctx).expect("call");
        let first_render = first.render(80);

        // Re-render with identical args: the cache must be reused — proven
        // structurally by holding onto the cache's highlighted lines and
        // asserting the SAME lines back the second component (a rebuild
        // would produce a fresh vec; reuse keeps the old one alive here).
        {
            let render_state = state.get_or_init::<WriteRenderState>();
            let cache = lock_recover(&render_state.cache);
            let cache = cache.as_ref().expect("cache");
            assert_eq!(cache.raw_content, content);
            assert_eq!(
                cache.highlighted_lines.len(),
                WRITE_HIGHLIGHT_WINDOW_LINES,
                "argsComplete must materialize the window, not the file"
            );
            assert!(cache.normalized_lines.len() > WRITE_HIGHLIGHT_WINDOW_LINES);
        }
        let second = renderer.render_call(&ctx.args, &theme, &ctx).expect("call");
        assert_eq!(second.render(80), first_render, "identical re-render");

        // A content change must rebuild.
        let changed = format!("{content}let v81 = 81;\n");
        let mut updated_ctx = context(&state);
        updated_ctx.args_complete = true;
        updated_ctx.args = json!({"path": "src.rs", "content": changed});
        let _ = renderer
            .render_call(&updated_ctx.args, &theme, &updated_ctx)
            .expect("call");
        let render_state = state.get_or_init::<WriteRenderState>();
        let cache = lock_recover(&render_state.cache);
        assert_eq!(
            cache.as_ref().expect("cache").raw_content,
            changed,
            "changed content must rebuild the cache"
        );
    }

    /// Perf smoke: 400 streamed lines through the collapsed preview must
    /// complete quickly — the per-delta work is bounded by the prefix window
    /// and the 10 rendered lines, not the accumulated content.
    #[test]
    fn streaming_400_lines_stays_bounded() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let mut ctx = context(&state);
        ctx.args_complete = false;

        let start = std::time::Instant::now();
        let mut content = String::new();
        for i in 0..400 {
            content.push_str(&format!(
                "fn body_{i}() {{ let value = compute_something_long(42, x); }}\n"
            ));
            ctx.args = json!({"path": "src.rs", "content": content});
            let _ = renderer.render_call(&ctx.args, &theme, &ctx);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "400-line stream took {elapsed:?} (per-delta work must stay bounded)"
        );
    }

    #[test]
    fn result_success_renders_empty_container() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        // The generic fallback would print this success text; the write
        // renderer must swallow it (write.ts:258-262).
        let result = ToolResultState {
            content: vec![ToolResultContentLoose::text(
                "Successfully wrote 42 bytes to /tmp/a.txt",
            )],
            is_error: false,
            details: None,
            duration_ms: None,
        };
        let component = renderer
            .render_result(
                &result,
                ResultRenderOptions {
                    expanded: false,
                    is_partial: false,
                },
                &theme,
                &context(&state),
            )
            .expect("result component");
        assert!(component.render(80).is_empty());
        assert!(format_write_result(&result, &theme, false).is_none());
    }

    #[test]
    fn result_error_renders_error_text() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let error_text = "Could not write file: /tmp/a.txt. Error code: EACCES.";
        let result = ToolResultState {
            content: vec![ToolResultContentLoose::text(error_text)],
            is_error: true,
            details: None,
            duration_ms: None,
        };
        let mut ctx = context(&state);
        ctx.is_error = true;
        let component = renderer
            .render_result(
                &result,
                ResultRenderOptions {
                    expanded: false,
                    is_partial: false,
                },
                &theme,
                &ctx,
            )
            .expect("error component");
        let stripped = strip_ansi(&component.render(80).join("\n"));
        // The leading "\n" renders as a blank (space-padded) first line.
        let first_line = stripped.lines().next().unwrap_or_default();
        assert!(
            first_line.trim().is_empty(),
            "leading blank line before the error text: {first_line:?}"
        );
        assert!(stripped.contains(error_text));
        // Direct function contract (write.ts:169-184).
        assert_eq!(
            format_write_result(&result, &theme, true),
            Some(format!("\n{}", theme.fg("error", error_text)))
        );
        // No text content → no result line; success → no result line.
        let empty = ToolResultState {
            content: vec![],
            is_error: true,
            details: None,
            duration_ms: None,
        };
        assert!(format_write_result(&empty, &theme, true).is_none());
        assert!(format_write_result(&result, &theme, false).is_none());
    }

    #[test]
    fn completed_write_reuses_the_whole_file_highlight() {
        use crate::core::highlight::{highlight_call_count, reset_highlight_call_count};

        let theme = theme();
        let highlighter = CodeHighlighter::new();
        let _generation_guard = crate::core::themes::THEME_GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let args = json!({"path": "src/main.rs", "content": "fn main() {}\n"});
        reset_highlight_call_count();
        let first = format_write_call_with(&args, true, &theme, None, "/cwd", Some(&highlighter));
        let calls = highlight_call_count();
        assert!(calls >= 1);
        let second = format_write_call_with(&args, true, &theme, None, "/cwd", Some(&highlighter));
        assert_eq!(first, second);
        assert_eq!(
            highlight_call_count(),
            calls,
            "unchanged completed content must not re-run syntect"
        );
    }

    /// KI-25: the open line of a `write` preview is re-highlighted on every
    /// delta, so the codes of the last line change while the content streams
    /// — the preview text is rewritten, not appended. With CJK content the
    /// old text's length then falls inside a character of the new text; the
    /// resumable wrap must fall back to the whole-text wrap instead of
    /// panicking on the `rpi-tui-driver` thread.
    #[test]
    fn rehighlighted_multibyte_preview_rewrites_the_tail() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let mut ctx = context(&state);
        ctx.args_complete = false;
        let content =
            "fn main() {\n    let 消息 = \"件件件件件件件件\";\n    println!(\"{消息}\");\n}\n";
        let mut streamed = String::new();
        for ch in content.chars() {
            streamed.push(ch);
            ctx.args = json!({"path": "src/main.rs", "content": streamed});
            let incremental = renderer
                .render_call(&ctx.args, &theme, &ctx)
                .expect("call component")
                .render(80);
            let fresh = RendererStateSlot::default();
            let mut whole_ctx = context(&fresh);
            whole_ctx.args_complete = false;
            whole_ctx.args = ctx.args.clone();
            let whole = renderer
                .render_call(&whole_ctx.args, &theme, &whole_ctx)
                .expect("call component")
                .render(80);
            assert_eq!(incremental, whole, "after {streamed:?}");
        }
    }

    /// V110-07 R4.1.1: a single-line `content` that grows by appends is
    /// wrapped incrementally — every frame's bytes equal the whole-text wrap
    /// of the same content, and the lines laid out again per frame stay
    /// bounded by the appended bytes (never by the content length). The
    /// `long-arguments` replay shape: 160 deltas of 257 bytes, 41 KiB.
    #[test]
    fn growing_single_line_preview_resumes_the_wrap_byte_identically() {
        let theme = theme();
        let state = RendererStateSlot::default();
        let renderer = WriteToolRenderer;
        let mut ctx = context(&state);
        ctx.args_complete = false;
        let mut content = String::new();
        let mut resumed_frames = 0usize;
        let mut total_rewrapped = 0u64;
        rpi_tui::benchmark::take_preview_rewrapped_lines();
        for step in 0..160 {
            content.push_str(&"x".repeat(257));
            ctx.args = json!({"path": "/tmp/rpi-v19-replay.txt", "content": content});
            let incremental = renderer
                .render_call(&ctx.args, &theme, &ctx)
                .expect("call component")
                .render(80);
            // The whole-text path: a fresh state slot per frame.
            let fresh = RendererStateSlot::default();
            let mut whole_ctx = context(&fresh);
            whole_ctx.args_complete = false;
            whole_ctx.args = ctx.args.clone();
            let whole = renderer
                .render_call(&whole_ctx.args, &theme, &whole_ctx)
                .expect("call component")
                .render(80);
            assert_eq!(incremental, whole, "step {step}");
            let rewrapped = rpi_tui::benchmark::take_preview_rewrapped_lines();
            total_rewrapped += rewrapped;
            if step == 0 {
                assert_eq!(rewrapped, 0, "the first frame is a full wrap");
            } else {
                resumed_frames += 1;
                // 257 appended bytes complete about three 80-column lines
                // plus the open line; the whole 41 KiB is never re-wrapped.
                assert!(
                    rewrapped <= 257 / 80 + 2,
                    "step {step}: {rewrapped} preview lines re-wrapped"
                );
            }
        }
        assert_eq!(resumed_frames, 159);
        // Every appended frame reported at least its open line: a renderer
        // wired to the whole-text wrap (`Text::new`) never reports, so this
        // is the assertion that turns red when the wiring is reverted.
        assert!(
            total_rewrapped >= 159,
            "resumed frames must report their re-wrapped lines: {total_rewrapped}"
        );
        // The completed call (argsComplete) and the expanded view keep the
        // whole-text bytes.
        ctx.args_complete = true;
        let completed = renderer
            .render_call(&ctx.args, &theme, &ctx)
            .expect("call component")
            .render(80);
        let fresh = RendererStateSlot::default();
        let mut whole_ctx = context(&fresh);
        whole_ctx.args = ctx.args.clone();
        assert_eq!(
            completed,
            renderer
                .render_call(&whole_ctx.args, &theme, &whole_ctx)
                .expect("call component")
                .render(80)
        );
    }
}
