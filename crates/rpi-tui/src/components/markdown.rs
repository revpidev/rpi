//! Port of `packages/tui/src/components/markdown.ts` @ pi 0.82.1 (2efa728).
//!
//! Intentional differences (see the deviation record maintained by the main
//! session):
//! - The Markdown parser is `comrak` 0.54 (CommonMark + GFM extensions)
//!   instead of upstream's `marked` 18.0.5. The AST mapping is documented in
//!   the module; `token.raw` is reconstructed by slicing the source text with
//!   comrak `sourcepos` ranges (byte columns), and marked's `space` tokens
//!   (blank lines between blocks) are synthesized from the source gaps, since
//!   CommonMark ASTs drop them.
//! - Theme callbacks are `Box<dyn Fn(&str) -> String + Send + Sync>` fields
//!   (upstream plain functions); `Markdown::new` takes the theme as an
//!   `Arc<MarkdownTheme>` so callers can share one theme across instances.
//! - The render cache and the default-style-prefix cache use interior
//!   mutability (`RefCell`) because `Component::render` takes `&self`.
//! - Link fallback comparison uses the rendered plain text of the link
//!   children instead of marked's raw source text of the link body (upstream
//!   `token.text`); the two only differ for link bodies whose raw source and
//!   rendered text disagree in exotic cases (`[a\\*b](a*b)` shows a `(url)`
//!   suffix here but not upstream, and vice versa for `[**x**](**x**)`).
//! - Strikethrough is parsed by comrak's GFM extension. Verified identical to
//!   marked's `StrictStrikethroughTokenizer` for all tested cases
//!   (`~~ foo~~`, `~~foo ~~`, `~~foo~~~`, `~~~foo~~~`, `a~~b~~c`, ...),
//!   except: (1) marked strips backslash-escaped tildes in opener position
//!   (`~~\~~x~~` strikes upstream, stays plain text here), and (2) marked
//!   does not decode HTML entities inside strikethrough (`~~&amp;~~` renders
//!   `&amp;` upstream, `&` here).
//! - Empty-marked whitespace: JS `String.trim()` uses the ECMA-262 whitespace
//!   set; Rust `str::trim` uses Unicode White_Space. The sets differ only for
//!   exotic whitespace characters (U+FEFF etc.), where the render decisions
//!   may diverge.
//! - `preserveBackslashEscapes` re-emits backslashes by rescanning each text
//!   node's source slice (comrak resolves escapes into plain text nodes);
//!   equivalent to marked's `escape` tokens, including merged text runs.
//! - The table fallback (`token.raw`) re-appends the trailing newline when
//!   the source had one, so `wrapTextWithAnsi` produces the same trailing
//!   empty line as upstream.
//! - The width-aware `transform` option (markdown.ts:285 @ 4181f66) runs on
//!   every render and the transformed text is part of the render cache key;
//!   upstream caches by raw source text + width and skips the transform on
//!   cache hits. A stateful transform closure (e.g. the mermaid
//!   streaming/final switch) therefore cannot serve stale lines here.
//! - LaTeX integration (markdown.ts:26-144 @ 4181f66): marked tokenizer
//!   extensions (`tokenizeInlineLatex`, `tokenizeBlockLatex`,
//!   `looksLikePendingDollarMath`, `isEscaped`, `findClosingDelimiter`) are
//!   ported as free functions below (same snake_case names). comrak has no
//!   tokenizer extension mechanism, so the integration point differs:
//!   display-math blocks are detected on `Paragraph` nodes by scanning their
//!   raw source with `tokenize_block_latex` at every line start and splitting
//!   the paragraph into plain/display segments (render-time, equivalent to
//!   marked cutting its paragraph before the next `startBlock` match,
//!   markdown.ts:129 + marked's `startBlock` paragraph truncation); inline
//!   math is scanned on each `Text` node's raw source slice, equivalent to
//!   marked's inline extension being called at every lexer position.
//!   Deviations:
//!   - A pending inline token only consumes the rest of its text node plus
//!     the raw slices of the remaining siblings (upstream consumes the rest
//!     of the inline source); identical for the common case where the pending
//!     span ends the paragraph.
//!   - A pending display token is scoped to its paragraph (upstream consumes
//!     the rest of the document). Both self-heal when the delimiter closes.
//!   - Inline math cannot cross comrak inline-node boundaries (e.g. `*`
//!     emphasis inside `$...$`); upstream's latex tokenizer wins over
//!     emphasis in those cases. Plain segments of mixed text nodes are
//!     re-emitted from the raw source with CommonMark backslash-escape
//!     resolution (HTML entity decoding is not re-applied there).
//!   - Display math spanning a blank line is not merged (comrak splits the
//!     paragraph); upstream's lazy block regex can span blank lines.
//!   - `render_latex` is part of the render cache key (upstream has no such
//!     cache key); flipping the option without `invalidate()` re-renders
//!     instead of serving stale lines.
//!   - A lone `=`/`-` line inside a `$$`/`\[` block is a setext underline to
//!     CommonMark, so comrak turned the block into a `Heading` before the
//!     paragraph-scoped recognizer could see it (upstream is immune: marked
//!     block extensions run ahead of the paragraph/setext rules). Fixed by
//!     `rewrite_setext_lone_operators`: the copy handed to comrak rewrites
//!     those lines to same-length `.` bytes, while every slice below uses
//!     the original source, so the bare `=`/`-` still reaches `render_latex`
//!     (parity verified byte-for-byte against upstream for `$$`/`\[`/lone
//!     `-`/indented-`=` cases). Skipped when `render_latex` is off: the raw
//!     fallbacks there echo comrak node values, which would leak the `.`
//!     bytes (D-078 supplement).

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use comrak::Arena;
use comrak::nodes::{Node, NodeValue, Sourcepos};
use comrak::{Options, parse_document};

use crate::latex::render_latex;
use crate::terminal_image::{get_capabilities, hyperlink, is_image_line};
use crate::tui::Component;
use crate::utils::{
    apply_background_to_line, extract_ansi_code, visible_width, wrap_text_with_ansi,
};

/// Theme callback (upstream `(text: string) => string`).
pub type ThemeTextFn = Box<dyn Fn(&str) -> String + Send + Sync>;

/// Highlight callback (upstream `(code: string, lang?: string) => string[]`).
pub type HighlightFn = Box<dyn Fn(&str, Option<&str>) -> Vec<String> + Send + Sync>;

/// Resumable highlighter of the active (still streaming) code block
/// (V110-05 R3.1, ADR-0052 decision 1 — rpi-owned [VARIANT]; upstream
/// re-highlights the whole block every frame). The Markdown renderer offers
/// one instance to the active block's code block on every frame; the
/// implementation keeps syntect state after the last complete line and only
/// parses what was appended. `None` factory (`MarkdownTheme::streaming_highlighter`)
/// keeps the whole-block `highlight_code` path unchanged.
///
/// Invariant: `highlight(code, lang)` returns exactly the lines
/// `highlight_code(code_without_trailing_newline, lang)` would return for
/// the same theme, on every path — including after a fallback.
pub trait StreamingCodeHighlighter: Send {
    /// Highlight `code` in `lang`, returning one styled line per line of
    /// input (the `highlight_code` shape). `code` is the block's literal; a
    /// trailing `\n` marks the last line as complete (the renderer strips
    /// it before calling `highlight_code`, so the result equals
    /// `highlight_code(code_without_trailing_newline)` exactly).
    /// Implementations must parse only the appended lines when `code`
    /// extends the previously committed prefix and must produce
    /// byte-identical output either way.
    fn highlight(&mut self, code: &str, lang: Option<&str>) -> Arc<[String]>;
    /// Whether the last [`highlight`](Self::highlight) call discarded an
    /// existing committed state (key or prefix mismatch) and re-ran the
    /// whole block. A first call on a fresh instance is not a fallback.
    fn fell_back(&self) -> bool;

    /// V110-06 R3.3: the lines of [`highlight`](Self::highlight) split into
    /// the complete lines and the open line. Implementations that keep
    /// their complete lines across calls override this to hand out the
    /// shared vector they already hold — the renderer's line cache compares
    /// against it without copying — while the default derives the same split
    /// from `highlight` (the last element is the open line unless `code`
    /// ends with `\n`; the empty block's single empty line is open).
    fn highlight_lines(&mut self, code: &str, lang: Option<&str>) -> StreamingLines {
        let lines = self.highlight(code, lang);
        let open = if code.ends_with('\n') {
            None
        } else {
            lines.last().cloned()
        };
        let committed = match &open {
            Some(_) => lines[..lines.len() - 1].to_vec(),
            None => lines.to_vec(),
        };
        StreamingLines {
            committed: Arc::new(committed),
            open,
        }
    }
}

/// Highlighted lines of a code block as the streaming renderer consumes them
/// (V110-06): the complete lines, shared with the highlighter between calls,
/// and the open line's rendering. `committed` followed by `open` is exactly
/// what [`StreamingCodeHighlighter::highlight`] returns for the same call.
#[derive(Clone, Debug)]
pub struct StreamingLines {
    /// Complete lines, in order. Consecutive calls that only append return
    /// the same `Arc` (the highlighter grows the vector in place while it is
    /// the only holder and copies it otherwise, like `Arc::make_mut`), so a
    /// caller may keep it across frames without copying.
    pub committed: Arc<Vec<String>>,
    /// The rendering of the open (last, incomplete) line — `None` when the
    /// code ends with `\n` (every line complete), `Some(String::new())` for
    /// the empty block.
    pub open: Option<String>,
}

impl StreamingLines {
    /// The lines of `highlight(code, lang)`: the complete ones, then the
    /// open line.
    pub fn to_vec(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.committed.len() + 1);
        lines.extend(self.committed.iter().cloned());
        lines.extend(self.open.iter().cloned());
        lines
    }
}

/// Factory of per-active-block [`StreamingCodeHighlighter`] instances
/// (`MarkdownTheme::streaming_highlighter`). A new instance is created each
/// time a block becomes the active code block, so no state outlives the
/// block it belongs to (V110-05 R1.5.4).
pub type StreamingHighlighterFactory =
    Box<dyn Fn() -> Box<dyn StreamingCodeHighlighter> + Send + Sync>;

/// Default text styling for markdown content (upstream `DefaultTextStyle`,
/// markdown.ts:59-72). Applied to all text unless overridden by markdown
/// formatting. Background color is applied at the padding stage, not here.
#[derive(Default)]
pub struct DefaultTextStyle {
    /// Foreground color function.
    pub color: Option<ThemeTextFn>,
    /// Background color function (applied to full-width lines).
    pub bg_color: Option<ThemeTextFn>,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub underline: bool,
}

/// Theme functions for markdown elements (upstream `MarkdownTheme`,
/// markdown.ts:74-96). Each function takes text and returns styled text with
/// ANSI codes.
pub struct MarkdownTheme {
    pub heading: ThemeTextFn,
    pub link: ThemeTextFn,
    pub link_url: ThemeTextFn,
    pub code: ThemeTextFn,
    pub code_block: ThemeTextFn,
    pub code_block_border: ThemeTextFn,
    pub quote: ThemeTextFn,
    pub quote_border: ThemeTextFn,
    pub hr: ThemeTextFn,
    pub list_bullet: ThemeTextFn,
    pub bold: ThemeTextFn,
    pub italic: ThemeTextFn,
    pub strikethrough: ThemeTextFn,
    pub underline: ThemeTextFn,
    pub highlight_code: Option<HighlightFn>,
    /// V110-05 R3.1: incremental highlighter for the active code block.
    /// `None` (identity theme, snapshots, third-party themes) → whole-block
    /// `highlight_code` path as before (V19-04).
    pub streaming_highlighter: Option<StreamingHighlighterFactory>,
    /// Prefix applied to each rendered code block line (default: "  ").
    pub code_block_indent: Option<String>,
}

impl MarkdownTheme {
    /// Identity theme — every callback returns its input unchanged (used by
    /// tests and snapshots).
    pub fn identity() -> Self {
        let identity = |text: &str| text.to_string();
        Self {
            heading: Box::new(identity),
            link: Box::new(identity),
            link_url: Box::new(identity),
            code: Box::new(identity),
            code_block: Box::new(identity),
            code_block_border: Box::new(identity),
            quote: Box::new(identity),
            quote_border: Box::new(identity),
            hr: Box::new(identity),
            list_bullet: Box::new(identity),
            bold: Box::new(identity),
            italic: Box::new(identity),
            strikethrough: Box::new(identity),
            underline: Box::new(identity),
            highlight_code: None,
            streaming_highlighter: None,
            code_block_indent: None,
        }
    }
}

/// Width-aware Markdown source transform (markdown.ts:102-103 @ 4181f66):
/// receives the raw Markdown source and the available content width
/// (`width - paddingX * 2`), returns the transformed source. Applied before
/// parsing (markdown.ts:285). rpi-tui stays host-agnostic, so this is a
/// plain function type — the ext-host `MarkdownTransformerFn` (with its
/// `MarkdownTransformContext`) is adapted onto it by the rpi crate.
pub type MarkdownTransformFn = Arc<dyn Fn(&str, usize) -> String + Send + Sync>;

/// Optional revision source for a [`MarkdownTransformFn`] (V19-04 FR-E):
/// a cheap, monotonic value that changes whenever the transform output could
/// change for the same source/width (lazy streaming flag, Mermaid mode,
/// terminal capabilities). `None` means the transform context is untrusted
/// and [`Component::cache_revision`] returns `None`.
pub type MarkdownTransformRevisionFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Immutable line set assembled from shared segments (V110-06 R3.3.1,
/// ADR-0052 decision 2). The frame cache and the block cache keep their
/// lines as `Arc<[String]>` segments that are shared between frames instead
/// of being copied line by line; [`Component::render`] materializes a
/// `Vec<String>` once at the frozen public boundary ([`SharedLines::to_vec`]).
/// The segments of a set never change once it exists: a frame that re-renders
/// a block builds a new set from the unchanged blocks' segments (an `Arc`
/// clone each) and the re-rendered block's own lines.
#[derive(Clone, Default)]
pub struct SharedLines {
    segments: Arc<[Arc<[String]>]>,
    len: usize,
}

impl SharedLines {
    /// A set of `segments` in order. Empty segments are kept as given (they
    /// contribute no lines).
    pub fn from_segments(segments: Vec<Arc<[String]>>) -> Self {
        let len = segments.iter().map(|segment| segment.len()).sum();
        Self {
            segments: segments.into(),
            len,
        }
    }

    /// A single-segment set owning `lines`.
    pub fn single(lines: Vec<String>) -> Self {
        Self::from_segments(vec![Arc::from(lines)])
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The segments in line order.
    pub fn segments(&self) -> &[Arc<[String]>] {
        &self.segments
    }

    /// The lines in order.
    pub fn iter(&self) -> impl Iterator<Item = &String> + '_ {
        self.segments.iter().flat_map(|segment| segment.iter())
    }

    /// Materialize the lines into one owning vector (the frozen
    /// `Component::render` boundary): a single allocation sized to the
    /// total, then the lines copied segment by segment.
    pub fn to_vec(&self) -> Vec<String> {
        concat_segments(&self.segments)
    }
}

impl PartialEq for SharedLines {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl std::fmt::Debug for SharedLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// `concatSegments` (design §4.2): the owning copy of `segments`, reserved
/// once for the total line count. Byte-for-byte the lines of
/// `segments.iter().flat_map(|segment| segment.iter()).cloned()`; the only
/// place rendered lines are deep-copied on purpose (the public boundary
/// and callers that need a contiguous set).
pub fn concat_segments(segments: &[Arc<[String]>]) -> Vec<String> {
    let total: usize = segments.iter().map(|segment| segment.len()).sum();
    let mut lines = Vec::with_capacity(total);
    for segment in segments {
        lines.extend_from_slice(segment);
    }
    lines
}

/// `MarkdownOptions` (markdown.ts:98-103). Not `Copy`/`PartialEq`/`Debug`:
/// the `transform` field carries a closure. `render_latex` defaults to
/// `true` (markdown.ts:98-99), so `Default` is implemented manually.
#[derive(Clone)]
pub struct MarkdownOptions {
    /// Preserve source list markers instead of normalizing them.
    pub preserve_ordered_list_markers: bool,
    /// Preserve source backslash escapes instead of normalizing escaped
    /// punctuation.
    pub preserve_backslash_escapes: bool,
    /// Render LaTeX math spans (`$...$`, `\(...\)`, …). Consumed by the
    /// LaTeX renderer (T29); not yet wired into `render_token` — see the
    /// TODO marker there.
    pub render_latex: bool,
    /// Optional width-aware source transform, applied before parsing
    /// (markdown.ts:285). `None` = pass-through.
    pub transform: Option<MarkdownTransformFn>,
    /// Optional revision source for `transform` (V19-04 FR-E). Required for
    /// `cache_revision()` to return `Some` when a transform is configured.
    pub transform_revision: Option<MarkdownTransformRevisionFn>,
}

impl Default for MarkdownOptions {
    fn default() -> Self {
        MarkdownOptions {
            preserve_ordered_list_markers: false,
            preserve_backslash_escapes: false,
            // markdown.ts:98-99: latex rendering is on by default.
            render_latex: true,
            transform: None,
            transform_revision: None,
        }
    }
}

/// `InlineStyleContext` (markdown.ts:105-108). The `wrap_style_prefix`
/// field is an rpi addition carrying the prefix that table cell wrapping
/// restores after each non-final fragment (`styleContext?.stylePrefix`,
/// markdown.ts:966,989 @ 9841914): upstream's top-level `renderToken` call
/// passes NO style context, so nothing is restored there even when a
/// default text style is configured — the default context mirrors that
/// with `""` while keeping its inline `style_prefix`.
struct InlineStyleContext<'a> {
    apply_text: &'a dyn Fn(&str) -> String,
    style_prefix: &'a str,
    wrap_style_prefix: &'a str,
    /// V111-05 R2-C04: quote contexts restore the quote foreground after a
    /// list bullet on each item's first line; the top-level default context
    /// keeps its output bytes unchanged.
    restore_style_prefix_on_list: bool,
}

/// Synthetic "space" block — the comrak equivalent of marked's `space`
/// tokens (blank lines between blocks), reconstructed from source gaps.
enum Block<'a> {
    Space,
    Node(Node<'a>),
}

impl Block<'_> {
    /// The `nextTokenType` of this block (markdown.ts:182): only `"space"`
    /// and `"list"` are distinguished by the renderer.
    fn token_type(&self) -> TokenType {
        match self {
            Block::Space => TokenType::Space,
            Block::Node(node) => {
                if matches!(
                    node.data.borrow().value,
                    NodeValue::List(_) | NodeValue::Item(_) | NodeValue::TaskItem(_)
                ) {
                    TokenType::List
                } else {
                    TokenType::Other
                }
            }
        }
    }
}

/// `nextTokenType` comparisons (markdown.ts): only `space` and `list` matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenType {
    Space,
    List,
    Other,
}

/// Sentinel used to extract the ANSI prefix of a style function
/// (markdown.ts:288).
const STYLE_SENTINEL: char = '\0';

/// Render cache entry (upstream `cachedText` / `cachedWidth` / `cachedLines`,
/// markdown.ts:120-122). The transformed source and the `render_latex` option
/// are part of the cache key so a stateful transform closure or a flipped
/// option cannot serve stale lines (deviation from upstream, which keys on
/// the raw source text only — T29).
///
/// V19-04 (#10971): the entry also owns the current generation of rendered
/// top-level blocks. `set_text` moves them to [`Markdown::previous_blocks`]
/// so the next render can reuse the blocks that did not change.
struct MarkdownCache {
    text: Arc<str>,
    transformed: Arc<str>,
    width: usize,
    render_latex: bool,
    /// V110-06: the frame's lines as shared segments (stable blocks keep
    /// their segment across frames; no line is copied to assemble a frame).
    lines: SharedLines,
    blocks: BlockMap,
}

/// One top-level block of the last render (upstream `RenderedBlock`,
/// markdown.ts @ 0f21a3319). `raw` is the map key only; the block keeps the
/// rendered products and the highlighted code of its code blocks.
struct RenderedBlock {
    width: usize,
    next_token_type: Option<TokenType>,
    /// Final output lines. One segment for a whole-block render; for the
    /// active code block the reused chunks of its [`WrappedPrefix`] followed
    /// by the lines wrapped in that frame (V110-06).
    lines: SharedLines,
    highlighted_code: HashMap<HighlightKey, Arc<[String]>>,
}

impl Clone for RenderedBlock {
    fn clone(&self) -> Self {
        Self {
            width: self.width,
            next_token_type: self.next_token_type,
            lines: self.lines.clone(),
            highlighted_code: self.highlighted_code.clone(),
        }
    }
}

/// Highlight cache key (upstream `${lang}\0${code}`): the block cache lives
/// for one theme/grammar generation — `invalidate()` drops it — so the
/// generation does not need to be repeated in every key.
#[derive(Clone, PartialEq, Eq, Hash)]
struct HighlightKey {
    language: Option<String>,
    code: String,
}

type BlockMap = HashMap<String, Arc<RenderedBlock>>;

/// The token lines of a code block (see [`Markdown::code_block_lines`]).
enum CodeBlockLines {
    /// Materialized token lines and, while the block can still grow, how
    /// many of them are final (everything before the open line).
    Owned(Vec<String>, Option<usize>),
    /// The streaming highlighter's shared complete lines plus the owned
    /// lines around them (V110-06).
    Shared(CodeBlockShared),
}

struct CodeBlockShared {
    top: String,
    indent: String,
    /// Complete highlighted lines, without the indent.
    committed: Arc<Vec<String>>,
    /// The open line's rendering, without the indent.
    open: Option<String>,
    bottom: String,
    spacing: bool,
    final_lines: usize,
}

impl CodeBlockLines {
    /// Number of leading token lines that are final; `None` while the block
    /// is closed (nothing can grow) or when the block is not a code block.
    fn final_lines(&self) -> Option<usize> {
        match self {
            CodeBlockLines::Owned(_, final_lines) => *final_lines,
            CodeBlockLines::Shared(shared) => Some(shared.final_lines),
        }
    }

    /// Whether `cached` (the token line at `position` of the previous frame)
    /// is also the token line at `position` of this frame.
    fn token_line_matches(&self, position: usize, cached: &str) -> bool {
        match self {
            CodeBlockLines::Owned(lines, _) => {
                lines.get(position).is_some_and(|line| line == cached)
            }
            CodeBlockLines::Shared(shared) => shared.token_line_matches(position, cached),
        }
    }

    /// The token line at `position`, materialized.
    fn token_line(&self, position: usize) -> Option<String> {
        match self {
            CodeBlockLines::Owned(lines, _) => lines.get(position).cloned(),
            CodeBlockLines::Shared(shared) => shared.token_line(position),
        }
    }

    fn token_line_count(&self) -> usize {
        match self {
            CodeBlockLines::Owned(lines, _) => lines.len(),
            CodeBlockLines::Shared(shared) => {
                2 + shared.committed.len()
                    + shared.open.is_some() as usize
                    + shared.spacing as usize
            }
        }
    }

    /// The token lines, materialized.
    fn into_token_lines(self) -> Vec<String> {
        match self {
            CodeBlockLines::Owned(lines, _) => lines,
            CodeBlockLines::Shared(shared) => shared.into_token_lines(),
        }
    }
}

impl CodeBlockShared {
    fn into_token_lines(self) -> Vec<String> {
        let mut lines = Vec::with_capacity(2 + self.committed.len() + 2);
        lines.push(self.top);
        for line in self.committed.iter() {
            lines.push(format!("{}{line}", self.indent));
        }
        if let Some(open) = &self.open {
            lines.push(format!("{}{open}", self.indent));
        }
        lines.push(self.bottom);
        if self.spacing {
            lines.push(String::new());
        }
        lines
    }

    /// Whether `cached` (a token line of the previous frame) is the token
    /// line at `position` of this frame: `indent` followed by the highlighted
    /// line there, or one of the fixed lines.
    fn token_line_matches(&self, position: usize, cached: &str) -> bool {
        let highlighted = match position {
            0 => return cached == self.top,
            p if p <= self.committed.len() => &self.committed[p - 1],
            p if p == self.committed.len() + 1 => {
                return match &self.open {
                    Some(open) => cached.strip_prefix(self.indent.as_str()) == Some(open.as_str()),
                    None => cached == self.bottom,
                };
            }
            p => {
                let rest = p - self.committed.len() - 1 - self.open.is_some() as usize;
                return match rest {
                    0 => cached == self.bottom,
                    1 => self.spacing && cached.is_empty(),
                    _ => false,
                };
            }
        };
        cached.strip_prefix(self.indent.as_str()) == Some(highlighted.as_str())
    }

    /// The token line at `position`, materialized.
    fn token_line(&self, position: usize) -> Option<String> {
        let committed = self.committed.len();
        match position {
            0 => Some(self.top.clone()),
            p if p <= committed => Some(format!("{}{}", self.indent, self.committed[p - 1])),
            p if p == committed + 1 => self
                .open
                .as_ref()
                .map(|open| format!("{}{open}", self.indent))
                .or_else(|| Some(self.bottom.clone())),
            p if p == committed + 2 && self.open.is_some() => Some(self.bottom.clone()),
            p if self.spacing && p == committed + 1 + self.open.is_some() as usize + 1 => {
                Some(String::new())
            }
            _ => None,
        }
    }
}

/// Line cache of the active (last, still growing) top-level code block
/// (V110-06 R3.2, design §4.1). The block grows by appended lines every
/// frame; every token line before the open one is final, and its output —
/// margins, wrapping, padding or background included — is kept as a shared
/// segment and offered to the block again instead of being wrapped and
/// padded again, so the per-frame work is proportional to the appended
/// lines. One entry per token line (`render_token` output after the image
/// split), in order.
///
/// The cache is validated by content, never by owner: on the next frame the
/// block's new token lines must start with the cached ones; the first line
/// that differs and every line after it are laid out again (the usual case
/// is the open line, followed by the block's closing lines). The output of a
/// token line is a pure function of the line, the width and the style
/// fingerprint, so a reused line is byte-identical to a whole-block render
/// (R3.2.3), whatever produced the token lines (streaming or whole-block
/// highlighting, any theme).
///
/// Lifecycle: the cache lives in one slot per component and is offered only
/// to the last top-level block, exactly like the streaming highlighter of
/// V110-05 (the active block's `RenderedBlock` is rebuilt every frame under a
/// new raw key, so it cannot carry the cache itself). Its output segments
/// are the block's rendered lines (shared, not copied); when the stream
/// ends the slot is released, the token lines go with it and the block's
/// lines are merged into one segment on the next (finished) frame — a
/// finished message keeps the memory of a whole-block render (R1.5.4).
/// `invalidate()` drops the slot with the rest of the generation: a theme
/// change is that boundary, as for the frame cache and `highlighted_code`.
struct WrappedPrefix {
    /// Full width the output was produced for (margins, padding, background).
    width: usize,
    /// Fingerprint of everything else the output depends on that is not part
    /// of the token lines: the horizontal padding and the default text style
    /// (design `style_key`).
    style_key: u64,
    /// Number of leading token lines that are final (everything before the
    /// open line); the rest were the open line and the closing lines.
    final_lines: usize,
    /// One token line per entry.
    token_lines: Vec<String>,
    /// The output lines of `token_lines[i]` (several when the line wraps).
    lines: Vec<Arc<[String]>>,
}

/// The active block's streaming highlighter and its owner (V110-05).
struct StreamingHighlight {
    state: Box<dyn StreamingCodeHighlighter>,
    /// Byte offset of the owning code block's node in the normalized source;
    /// `None` until a code block claims a fresh instance.
    owner: Option<usize>,
}

/// Per-block hand-off slot filled by `render_block` (V110-05).
struct BlockHighlightState {
    streaming: Option<StreamingHighlight>,
    /// Whether the block being rendered is the last top-level block — the
    /// only place a streaming state may be created or rebuilt.
    is_last_block: bool,
    /// Set when a code block of this block used the streaming state.
    claimed: bool,
    /// V110-06: the line cache of the previous frame's active code block,
    /// offered to the last top-level block only (see [`WrappedPrefix`]).
    wrapped_prefix: Option<Box<WrappedPrefix>>,
}

#[cfg(test)]
thread_local! {
    /// Counts `render_block` calls (V19-04 R3.2.2: stable top-level blocks
    /// must not be re-converted/re-wrapped).
    static BLOCK_RENDER_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Counts the token lines `render_block` wrapped (`wrap_text_with_ansi`)
    /// and padded in total (V110-06).
    static WRAPPED_TOKEN_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Counts the complete token lines of a code block that were wrapped
    /// again although the line cache of the same width/style generation was
    /// offered — the R1.2 invariant is 0 on append frames (V110-06).
    static REWRAPPED_COMPLETE_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Bytes of rendered lines deep-copied to assemble frame and block line
    /// sets — the internal path's materialization (V110-06; the probe field
    /// `materialized_line_bytes`).
    static MATERIALIZED_LINE_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Bytes of rendered lines the frozen `Component::render` boundary
    /// materialized into its `Vec<String>` (reported separately; V110-06).
    static BOUNDARY_LINE_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Counts the `String` keys allocated for block cache lookups/inserts
    /// during `render_shared` (V110-06 R3.3.2: only a block seen for the
    /// first time allocates a key).
    static BLOCK_KEY_ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Markdown component (upstream `Markdown`, markdown.ts:110).
pub struct Markdown {
    text: Arc<str>,
    padding_x: usize, // Left/right padding
    padding_y: usize, // Top/bottom padding
    default_text_style: Option<DefaultTextStyle>,
    theme: Arc<MarkdownTheme>,
    options: MarkdownOptions,
    default_style_prefix: RefCell<Option<String>>,
    cache: RefCell<Option<MarkdownCache>>,
    /// Blocks of the previous render, kept for one generation so a text
    /// change can reuse the blocks it did not touch (V19-04 R3.2.5).
    previous_blocks: RefCell<BlockMap>,
    /// `render_latex` generation of `previous_blocks`; a mismatch drops them.
    previous_blocks_render_latex: Cell<Option<bool>>,
    /// Highlighted code of the block currently being rendered (upstream
    /// `blockHighlightedCode`). Set only while `render_block` runs.
    block_highlighted_code: RefCell<Option<HashMap<HighlightKey, Arc<[String]>>>>,
    /// V110-05 R3.1: the streaming highlighter of the active code block,
    /// together with the identity (byte offset of its node in the normalized
    /// source) of the code block that owns it. At most one exists per
    /// component; it is released when the block closes, when a non-prefix
    /// `set_text` replaces the text, on `invalidate()` and with the component
    /// (R1.5.4: stable blocks never keep parser state). `None` unless the
    /// theme provides a factory.
    streaming_highlight: RefCell<Option<StreamingHighlight>>,
    /// Per-block hand-off slot (like `block_highlighted_code`): while
    /// `render_block` runs it carries the streaming highlighter and whether
    /// the block is the document's last one; `render_token`'s code branch
    /// claims it for the owning code block.
    block_highlight_state: RefCell<Option<BlockHighlightState>>,
    /// V110-06 R3.2: the line cache of the active code block (see
    /// [`WrappedPrefix`]); offered to the last top-level block of each
    /// render through `block_highlight_state` and released when the stream
    /// moves on to another block, on `invalidate()` and with the component.
    wrapped_prefix: RefCell<Option<Box<WrappedPrefix>>>,
    /// V110-06: number of leading lines of the `render_token` result that are
    /// final for the block being rendered (everything before the open line
    /// of a code block); `None` for other block kinds and when no code block
    /// was rendered. Written by `render_token`, read by `render_block`.
    block_final_token_lines: Cell<Option<usize>>,
    /// V110-06: set by `highlight_streaming` when the owner's trimmed
    /// trailing newline completes the active block's last line in the
    /// message (`set_source_trailing_newline_trimmed`); `code_block_lines`
    /// then counts that line as final on every highlight path.
    block_code_trimmed_newline: Cell<bool>,
    /// V110-05: whether the owner streams this component's text and wants
    /// the active code block highlighted incrementally
    /// ([`Markdown::set_streaming_highlight_enabled`]). Off by default: a
    /// component whose text is complete must not keep parser state for a
    /// trailing unclosed fence (R1.5.4), so only the assistant slots opt in
    /// while `is_streaming` holds.
    streaming_highlight_enabled: Cell<bool>,
    /// V110-05: the source set with [`Markdown::set_text`] was trimmed of a
    /// trailing newline by its owner (upstream `text.trim()` on assistant
    /// text, assistant-message.ts:155-158 @ fb0fe823). The last line of the last block
    /// is then complete in the message even though this component's text
    /// does not end with `\n`; the streaming highlighter commits it in the
    /// frame it completes and the probe reports the message-level count.
    source_trailing_newline_trimmed: Cell<bool>,
    /// Monotonic content revision for [`Component::cache_revision`].
    revision: Cell<u64>,
    /// Process-unique instance id (V19-06).
    instance_id: u64,
    /// Last observed external (transform-context) revision.
    last_external_revision: Cell<u64>,
    /// Owner notification on every revision bump (V110-07, see
    /// [`Markdown::set_revision_hook`]).
    revision_hook: RefCell<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Parse options: GFM extensions matching marked's defaults (tables,
/// strikethrough, task lists, autolinks).
fn parser_options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.tasklist = true;
    options.extension.autolink = true;
    options
}

/// Byte offset of the (line, column) position in `source`. comrak columns are
/// 1-based UTF-8 byte offsets (comrak `LineColumn` docs).
///
/// V15-13 (rpi#53): this scan is O(source lines) per call and the render
/// path performs O(lines) sourcepos lookups per frame, making streaming
/// renders O(L²). It is replaced by the [`LineIndex`] table below; the scan
/// stays (test-only) as the equivalence oracle for the regression test
/// `line_index_byte_offset_matches_scan_reference`.
#[cfg(test)]
fn byte_offset_of_scan(source: &str, line: usize, column: usize) -> usize {
    let mut offset = 0usize;
    for (index, part) in source.split_inclusive('\n').enumerate() {
        if index + 1 == line {
            // Column 0 marks the position right after the line's newline.
            return offset.saturating_add(column.saturating_sub(1));
        }
        offset += part.len();
    }
    // Past the last line (trailing newline): clamp to the end.
    offset
}

/// Precomputed line-start byte offsets for one source text (V15-13 FR-L1,
/// rpi#53 root cause 1). Built in a single `split_inclusive('\n')` pass
/// next to the comrak parse products of a cache-miss render (the index
/// shares the render-cache lifecycle: cache hits return stored lines and
/// never need offsets), then used by every former
/// [`byte_offset_of_scan`] call site.
struct LineIndex {
    /// Byte offset of the start of line `i + 1`; empty for an empty source
    /// (no `split_inclusive` parts). `u32` per the task spec — rendered
    /// sources are megabytes at most (clamped below `u32::MAX`).
    line_starts: Vec<u32>,
    /// Source length, for the past-the-end clamp (line past the last).
    len: usize,
}

impl LineIndex {
    /// Single pass over the source (FR-L1 R1). `line_starts[i]` is the byte
    /// offset where line `i + 1` begins; a final part without a trailing
    /// newline still yields its own entry (it is a line).
    fn build(source: &str) -> Self {
        let mut line_starts = Vec::new();
        let mut offset = 0usize;
        for part in source.split_inclusive('\n') {
            line_starts.push(offset.min(u32::MAX as usize) as u32);
            offset += part.len();
        }
        LineIndex {
            line_starts,
            len: source.len(),
        }
    }

    /// Table-lookup replacement of the scan: the line number addresses the
    /// table directly (O(1), within the task's O(log L) bound). Byte-for-byte
    /// the same results as [`byte_offset_of_scan`] — line 0 and lines past
    /// the end clamp to the source length, matching the scan's fallthrough.
    fn byte_offset_of(&self, line: usize, column: usize) -> usize {
        match self.line_starts.get(line.wrapping_sub(1)) {
            // `line == 0` wraps to `usize::MAX`, missing the table — the
            // scan never matches `index + 1 == 0` and clamps to the end.
            Some(&start) => (start as usize).saturating_add(column.saturating_sub(1)),
            None => self.len,
        }
    }
}

/// The source text covered by `sp`, end inclusive.
fn node_slice<'a>(source: &'a str, index: &LineIndex, sp: Sourcepos) -> &'a str {
    let start = index.byte_offset_of(sp.start.line, sp.start.column);
    let end = index.byte_offset_of(sp.end.line, sp.end.column);
    source.get(start..=end).unwrap_or("")
}

/// `token.raw` reconstruction (markdown.ts): the source slice, plus the
/// trailing newline when the source line actually has one (marked's `raw`
/// includes it for tables; comrak's sourcepos excludes it).
fn node_raw<'a>(source: &'a str, index: &LineIndex, sp: Sourcepos) -> &'a str {
    let slice = node_slice(source, index, sp);
    let end = index.byte_offset_of(sp.end.line, sp.end.column);
    if source.as_bytes().get(end + 1) == Some(&b'\n') {
        let start = index.byte_offset_of(sp.start.line, sp.start.column);
        return source.get(start..=end + 1).unwrap_or(slice);
    }
    slice
}

/// Cache key of a top-level block (upstream `token.raw`, markdown.ts
/// @ 0f21a3319). The sourcepos slice is used instead of [`node_raw`]: the
/// latter appends the following newline for table parity, which would make a
/// block's key change when text is appended after it. Synthesized `space`
/// blocks all render one empty line, so they share a constant key. V110-06
/// R3.3.2: the key borrows the source — the block cache is looked up by
/// `&str`, and only a block seen for the first time owns a `String` key.
fn block_raw<'a>(block: &Block<'a>, source: &'a str, index: &LineIndex) -> Cow<'a, str> {
    match block {
        Block::Space => Cow::Borrowed("\n"),
        Block::Node(node) => {
            let sp = node.data.borrow().sourcepos;
            Cow::Borrowed(node_slice(source, index, sp))
        }
    }
}

/// V110-06: merge the per-line segments of a block that was laid out through
/// the line cache while it streamed into one segment — one copy of its lines,
/// made on a frame that no longer streams (the finished message keeps the
/// memory of a whole-block render, R1.5.4).
fn compact_rendered_block(shared: &Arc<RenderedBlock>) -> RenderedBlock {
    let mut rendered =
        Arc::try_unwrap(Arc::clone(shared)).unwrap_or_else(|shared| (*shared).clone());
    note_materialized_lines(rendered.lines.iter().map(|line| line.len()).sum());
    let segments = rendered.lines.segments().to_vec();
    rendered.lines = SharedLines::single(concat_segments(&segments));
    rendered
}

/// Report rendered lines deep-copied on the internal layout path (V110-06
/// `materialized_line_bytes`): counted per frame for the probe and per
/// thread by the tests.
fn note_materialized_lines(bytes: usize) {
    #[cfg(test)]
    MATERIALIZED_LINE_BYTES.with(|total| total.set(total.get() + bytes));
    #[cfg(not(test))]
    let _ = bytes;
    crate::benchmark::note_materialized_line_bytes(bytes as u64);
}

/// `Object.keys(tokens.links).length === 0` (markdown.ts @ 0f21a3319): a
/// reference link resolves through a definition anywhere in the document, so
/// blocks with the same source can render differently. Such documents render
/// without block reuse.
///
/// Comrak resolves definitions inside blockquotes and list items too, so the
/// scanner strips container prefixes before the check. Lines covered by a
/// parsed code block are skipped using the AST's source ranges (the parser is
/// the authority for fences, container termination and illegal info strings).
/// Conservative: any definition-shaped line outside code (even in an indented
/// code block) disables reuse; false positives only lose the optimization.
fn has_reference_definitions(source: &str, code_block_lines: &[(usize, usize)]) -> bool {
    for (index, line) in source.split_inclusive('\n').enumerate() {
        let line_number = index + 1;
        if code_block_lines
            .iter()
            .any(|(start, end)| line_number >= *start && line_number <= *end)
        {
            continue;
        }
        if is_reference_definition(line) || opens_unterminated_label(line) {
            return true;
        }
    }
    false
}

/// A line that starts a link label without closing it on the same line: the
/// label (and its `]:`) may continue on the next line, which CommonMark
/// accepts. Conservative: an unterminated `[` in ordinary prose also disables
/// block reuse, which only loses the optimization.
fn opens_unterminated_label(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut index = content_start(line);
    while matches!(bytes.get(index), Some(b' ' | b'\t')) {
        index += 1;
    }
    if bytes.get(index) != Some(&b'[') {
        return false;
    }
    let mut cursor = index + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor += 2,
            b']' => return false,
            _ => cursor += 1,
        }
    }
    true
}

/// 1-based inclusive source line ranges of every parsed code block (fenced or
/// indented, including nested blocks).
fn code_block_line_ranges(root: Node<'_>) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for node in root.descendants() {
        let data = node.data.borrow();
        if matches!(data.value, NodeValue::CodeBlock(_)) {
            let sp = data.sourcepos;
            if sp.start.line > 0 && sp.end.line >= sp.start.line {
                ranges.push((sp.start.line, sp.end.line));
            }
        }
    }
    ranges
}

/// Byte offset where a line's content starts after any indentation and any
/// blockquote/list container prefixes. The AST code-block ranges already
/// exclude real code, so widening the indentation only adds conservative
/// definition candidates (which lose block reuse, never correctness).
fn content_start(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    loop {
        while matches!(bytes.get(index), Some(b' ' | b'\t')) {
            index += 1;
        }
        match bytes.get(index) {
            Some(b'>') => {
                index += 1;
                if matches!(bytes.get(index), Some(b' ' | b'\t')) {
                    index += 1;
                }
            }
            Some(b'-' | b'*' | b'+') if matches!(bytes.get(index + 1), Some(b' ' | b'\t')) => {
                index += 2;
            }
            Some(b'0'..=b'9') => {
                let digits_start = index;
                while index - digits_start < 9 && bytes.get(index).is_some_and(u8::is_ascii_digit) {
                    index += 1;
                }
                if matches!(bytes.get(index), Some(b'.' | b')'))
                    && matches!(bytes.get(index + 1), Some(b' ' | b'\t'))
                {
                    index += 2;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    index
}

/// Whether a line is a reference definition (`[label]: ...`) after container
/// prefixes and any indentation. Indented code is treated as a definition on
/// purpose (conservative: it only disables block reuse). The closing `]` must
/// not be backslash-escaped.
fn is_reference_definition(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut index = content_start(line);
    while matches!(bytes.get(index), Some(b' ' | b'\t')) {
        index += 1;
    }
    if bytes.get(index) != Some(&b'[') {
        return false;
    }
    let mut cursor = index + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor += 2,
            b']' => {
                return cursor > index + 1 && bytes.get(cursor + 1) == Some(&b':');
            }
            _ => cursor += 1,
        }
    }
    false
}

/// ECMA-262 `\s` (WhiteSpace + LineTerminator + U+FEFF); used for marked
/// regex character-class parity.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// JS `\S` (negated `\s`).
fn is_js_non_whitespace(c: char) -> bool {
    !is_js_whitespace(c)
}

/// ECMA-262 `String.prototype.trimEnd` (upstream `.trim()`/`.trimEnd()` on
/// latex raw/text uses the `\s` set above, not Rust's Unicode White_Space).
fn trim_js_end(s: &str) -> &str {
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        if !is_js_whitespace(c) {
            break;
        }
        start = i;
    }
    &s[..start]
}

/// ECMA-262 `String.prototype.trimStart`.
fn trim_js_start(s: &str) -> &str {
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if !is_js_whitespace(c) {
            break;
        }
        end = i + c.len_utf8();
    }
    &s[end..]
}

/// ECMA-262 `String.prototype.trim`.
fn trim_js(s: &str) -> &str {
    trim_js_end(trim_js_start(s))
}

/// `isEscaped` (markdown.ts:32-38): an odd number of backslashes before the
/// position.
fn is_escaped(source: &str, index: usize) -> bool {
    let mut backslashes = 0;
    let mut position = index;
    while position > 0 && source.as_bytes()[position - 1] == b'\\' {
        backslashes += 1;
        position -= 1;
    }
    backslashes % 2 == 1
}

/// `findClosingDelimiter` (markdown.ts:40-46): first closing delimiter that
/// is not escaped.
fn find_closing_delimiter(source: &str, closing: &str, start: usize) -> Option<usize> {
    let mut index = source[start..].find(closing).map(|i| i + start);
    while let Some(found) = index {
        if !is_escaped(source, found) {
            return Some(found);
        }
        index = source[found + closing.len()..]
            .find(closing)
            .map(|i| i + found + closing.len());
    }
    None
}

/// `looksLikePendingDollarMath` (markdown.ts:48-50):
/// `/\\[A-Za-z]+|[_^=+*/<>()[\]|±≤≥≠≈∈→⇒∞∫∑√-]/`.
fn looks_like_pending_dollar_math(source: &str) -> bool {
    if source.contains('\\') {
        let bytes = source.as_bytes();
        for i in 0..bytes.len() - 1 {
            if bytes[i] == b'\\' && bytes[i + 1].is_ascii_alphabetic() {
                return true;
            }
        }
    }
    source.chars().any(|c| {
        matches!(
            c,
            '_' | '^'
                | '='
                | '+'
                | '*'
                | '/'
                | '<'
                | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '|'
                | '±'
                | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '∈'
                | '→'
                | '⇒'
                | '∞'
                | '∫'
                | '∑'
                | '√'
                | '-'
        )
    })
}

/// `/^[A-Z_][A-Z0-9_]*(?:[^A-Za-z0-9_\s])?$/` (markdown.ts:77) — the currency
/// half of the `$` guard.
fn is_currency_content(content: &str) -> bool {
    let mut chars = content.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_uppercase() || first == '_') {
        return false;
    }
    for c in chars.by_ref() {
        if c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' {
            continue;
        }
        // The single optional trailing character must be the last one and
        // must not be a word character or ECMA whitespace.
        return chars.next().is_none() && !is_js_whitespace(c);
    }
    true
}

/// An inline LaTeX token (upstream `LatexToken` with `type: "latex"`,
/// markdown.ts:26-30).
struct LatexInlineToken<'a> {
    raw: &'a str,
    text: &'a str,
    pending: bool,
}

/// `tokenizeInlineLatex` (markdown.ts:52-99).
fn tokenize_inline_latex(source: &str) -> Option<LatexInlineToken<'_>> {
    let (opening, closing) = if source.starts_with("$$") {
        ("$$", "$$")
    } else if source.starts_with("\\(") {
        ("\\(", "\\)")
    } else if source.starts_with("\\[") {
        ("\\[", "\\]")
    } else if source.starts_with('$') && !source[1..].chars().next().is_some_and(is_js_whitespace) {
        ("$", "$")
    } else {
        return None;
    };

    if let Some(closing_index) = find_closing_delimiter(source, closing, opening.len()) {
        if opening == "$" {
            let content = &source[opening.len()..closing_index];
            let after = &source[closing_index + closing.len()..];
            let content_ends_whitespace = content.chars().next_back().is_some_and(is_js_whitespace);
            let after_starts_digit = after.chars().next().is_some_and(|c| c.is_ascii_digit());
            let currency = is_currency_content(content)
                && after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
            if content_ends_whitespace || after_starts_digit || currency || content.contains('`') {
                return None;
            }
        }
        let text = &source[opening.len()..closing_index];
        if text.is_empty() || text.contains('\n') {
            return None;
        }
        return Some(LatexInlineToken {
            raw: &source[..closing_index + closing.len()],
            text,
            pending: false,
        });
    }

    let pending_source = &source[opening.len()..];
    // #12389 (markdown.ts:95-106 @ fb0fe823): a closed dollar formula cannot
    // span lines, and `$` before a digit is usually currency — neither can
    // be a formula still streaming, so leave the rest of the paragraph to
    // Markdown instead of rendering it as raw text.
    if opening.starts_with('\\')
        || (!pending_source.starts_with(|c: char| c.is_ascii_digit())
            && !pending_source.contains('\n')
            && looks_like_pending_dollar_math(pending_source))
    {
        return Some(LatexInlineToken {
            raw: source,
            text: pending_source,
            pending: true,
        });
    }
    None
}

/// Skip the ` {0,3}` prefix of the block latex patterns.
fn skip_up_to_3_spaces(source: &str) -> &str {
    let mut rest = source;
    for _ in 0..3 {
        rest = rest.strip_prefix(' ').unwrap_or(rest);
    }
    rest
}

/// Skip the `[ \t]*` runs of the block latex patterns.
fn skip_horizontal(source: &str) -> &str {
    source.trim_start_matches([' ', '\t'])
}

/// The shared shape of `dollarMatch` and `bracketMatch` (markdown.ts:102-110):
/// `^ {0,3}(opening)[ \t]*(?:\n)?([\s\S]*?)(closing)[ \t]*(?:\n|$)`. Returns
/// the content (un-trimmed) and the total match length; the closing must be
/// followed by horizontal whitespace and then a newline or end of input
/// (lazy — the first such closing wins).
fn match_block_delimited<'s>(
    source: &'s str,
    opening: &str,
    closing: &str,
) -> Option<(&'s str, usize)> {
    let after_opening = skip_up_to_3_spaces(source).strip_prefix(opening)?;
    let after_horizontal = skip_horizontal(after_opening);
    let content_start = after_horizontal
        .strip_prefix('\n')
        .unwrap_or(after_horizontal);

    let mut search = content_start;
    let content_start_offset = content_start.as_ptr() as usize - source.as_ptr() as usize;
    while let Some(relative) = search.find(closing) {
        let tail = &search[relative + closing.len()..];
        let tail_after_horizontal = skip_horizontal(tail);
        let trailing_ws_len = tail.len() - tail_after_horizontal.len();
        if tail_after_horizontal.is_empty() || tail_after_horizontal.starts_with('\n') {
            let trailing_newline = usize::from(tail_after_horizontal.starts_with('\n'));
            let raw_len = content_start_offset
                + relative
                + closing.len()
                + trailing_ws_len
                + trailing_newline;
            return Some((&content_start[..relative], raw_len));
        }
        search = &search[relative + closing.len()..];
    }
    None
}

/// The shared `^ {0,3}(opening)[ \t]*(?:\n)?` prefix of the pending block
/// patterns (markdown.ts:112-119).
fn strip_block_opening<'s>(source: &'s str, opening: &str) -> Option<&'s str> {
    let after_opening = skip_up_to_3_spaces(source).strip_prefix(opening)?;
    let after_horizontal = skip_horizontal(after_opening);
    Some(
        after_horizontal
            .strip_prefix('\n')
            .unwrap_or(after_horizontal),
    )
}

/// A display LaTeX token (upstream `LatexToken` with `type: "latexBlock"`).
struct LatexBlockToken<'a> {
    raw: &'a str,
    text: &'a str,
    pending: bool,
}

/// `tokenizeBlockLatex` (markdown.ts:101-121).
fn tokenize_block_latex(source: &str) -> Option<LatexBlockToken<'_>> {
    // dollarMatch: `^ {0,3}\$\$[ \t]*(?:\n)?([\s\S]*?)\$\$[ \t]*(?:\n|$)`.
    // A falsy (empty) content group makes upstream fall through.
    if let Some((content, raw_len)) = match_block_delimited(source, "$$", "$$")
        && !content.is_empty()
    {
        return Some(LatexBlockToken {
            raw: &source[..raw_len],
            text: trim_js(content),
            pending: false,
        });
    }
    // bracketMatch: `^ {0,3}\\\[[ \t]*(?:\n)?([\s\S]*?)\\\][ \t]*(?:\n|$)`.
    if let Some((content, raw_len)) = match_block_delimited(source, "\\[", "\\]")
        && !content.is_empty()
    {
        return Some(LatexBlockToken {
            raw: &source[..raw_len],
            text: trim_js(content),
            pending: false,
        });
    }
    // pendingBracket: `^ {0,3}\\\[[ \t]*(?:\n)?([\s\S]*)$` — always pending.
    if let Some(rest) = strip_block_opening(source, "\\[") {
        return Some(LatexBlockToken {
            raw: source,
            text: rest,
            pending: true,
        });
    }
    // pendingDollar: `^ {0,3}\$\$[ \t]*(?:\n)?([\s\S]*)$` — pending only for
    // non-empty math-looking content.
    if let Some(rest) = strip_block_opening(source, "$$")
        && !rest.is_empty()
        && looks_like_pending_dollar_math(rest)
    {
        return Some(LatexBlockToken {
            raw: source,
            text: rest,
            pending: true,
        });
    }
    None
}

/// CommonMark backslash-escape resolution for the plain segments of mixed
/// text nodes (comrak resolves escapes in its literal; raw slices keep them).
fn resolve_backslash_escapes(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek().copied() {
                Some(next) if next.is_ascii_punctuation() => {
                    out.push(next);
                    chars.next();
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// One segment of a paragraph split for display LaTeX (see
/// `split_latex_blocks`).
enum LatexParagraphSegment<'a> {
    Plain {
        start: usize,
        end: usize,
    },
    Latex {
        start: usize,
        end: usize,
        token: LatexBlockToken<'a>,
    },
}

/// Split a paragraph's raw source into plain and display-LaTeX segments,
/// trying `tokenize_block_latex` at every line start — the equivalent of
/// marked's block tokenizer running at block boundaries and its `startBlock`
/// truncating the paragraph before the next block-LaTeX opening.
fn split_latex_blocks(raw: &str) -> Vec<LatexParagraphSegment<'_>> {
    let mut segments = Vec::new();
    let mut position = 0;
    let mut plain_start = 0;
    while position < raw.len() {
        match tokenize_block_latex(&raw[position..]) {
            Some(token) => {
                if position > plain_start {
                    segments.push(LatexParagraphSegment::Plain {
                        start: plain_start,
                        end: position,
                    });
                }
                let raw_len = token.raw.len();
                segments.push(LatexParagraphSegment::Latex {
                    start: position,
                    end: position + raw_len,
                    token,
                });
                position += raw_len;
                plain_start = position;
            }
            None => match raw[position..].find('\n') {
                Some(newline) => position += newline + 1,
                None => break,
            },
        }
    }
    if plain_start < raw.len() {
        segments.push(LatexParagraphSegment::Plain {
            start: plain_start,
            end: raw.len(),
        });
    }
    segments
}

/// Display-math shadow-source rewrite (D-078 supplement, upstream has no
/// such failure). Inside an open display block (`$$`/`\[`), a lone line of
/// `=`/`-` characters is consumed by CommonMark setext-heading parsing
/// before the render-layer recognizer below ever runs — it only sees
/// `Paragraph` nodes, and the setext rule has already turned the block into
/// a `Heading`. Upstream is immune: marked's block tokenizer extensions run
/// ahead of the paragraph/setext rules, so the `$$` block is captured whole.
///
/// Fix: rewrite those lines to `.` bytes in the copy handed to comrak. The
/// rewrite is byte-for-byte same-length, so every comrak `sourcepos` (byte
/// columns) stays valid on the original source, which is what all renderer
/// slicing (`node_slice`/`node_raw`) and the LaTeX input itself use — the
/// bare `=`/`-` lines therefore reach `render_latex` untouched (the latex
/// layer handles them fine). Guards: fenced code blocks are tracked and
/// never entered (their literal comes from the parse source); list/quote
/// bodies never match the ` {0,3}` block-delimiter lines, matching the
/// render layer which also only recognizes display blocks in paragraphs.
/// Not applied when `render_latex` is off: the raw-text fallbacks echo
/// comrak node values there, which would leak the `.` bytes.
fn rewrite_setext_lone_operators(source: &str) -> String {
    // Fast path: no display delimiters at all, nothing can be inside a block.
    if !(source.contains("$$") || source.contains("\\[")) {
        return source.to_string();
    }
    let mut out = String::with_capacity(source.len());
    // Open fence: (marker char, marker run length). Fenced blocks protect
    // their content from both the block tracking and the rewrite.
    let mut fence: Option<(char, usize)> = None;
    // Display-block state, tracked by the same ` {0,3}` line shapes that
    // `tokenize_block_latex` matches: opening lines start with the
    // delimiter, closing lines end with it, and one-liners like `$$x$$` /
    // `\[x\]` are self-contained (they open and close within the line, the
    // lazy block regex ends the block there too).
    let mut in_dollar_block = false;
    let mut in_bracket_block = false;

    for line in source.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        // Lines indented 4+ spaces are outside every `^ {0,3}` block scope,
        // and a 4+-space lone `=`/`-` is not a setext underline either.
        let indent = body.len() - body.trim_start_matches(' ').len();
        let rest = &body[indent..];
        let ends = body.trim_end_matches([' ', '\t']);

        // Lone `=`/`-` operator line inside a display block → same-length
        // `.` bytes (comrak columns are byte offsets, so every sourcepos
        // stays valid on the original source).
        let lone_rewrite = |body: &str| {
            let content = body.trim_matches([' ', '\t']);
            (!content.is_empty()
                && (content.chars().all(|c| c == '=') || content.chars().all(|c| c == '-')))
            .then(|| {
                body.chars()
                    .map(|c| if c == '=' || c == '-' { '.' } else { c })
                    .collect::<String>()
            })
        };

        // A list marker inside a display block (`+ b`, `- b`, `* b`,
        // `1. b`) is a math line to upstream's block extension but a list
        // item to CommonMark, which splits the paragraph and drops the whole
        // math block. Rewrite the marker bytes to `.` (same length).
        let list_marker_rewrite = |body: &str| {
            let content = body.trim_start_matches([' ', '\t']);
            let indent_len = body.len() - content.len();
            let marker_len = if content.starts_with("+ ")
                || content.starts_with("- ")
                || content.starts_with("* ")
            {
                1
            } else {
                let digits = content.bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0
                    && matches!(content.as_bytes().get(digits), Some(b'.') | Some(b')'))
                    && content.as_bytes().get(digits + 1) == Some(&b' ')
                {
                    digits + 1
                } else {
                    0
                }
            };
            (marker_len > 0).then(|| {
                let mut rewritten = body.to_string();
                rewritten
                    .replace_range(indent_len..indent_len + marker_len, &".".repeat(marker_len));
                rewritten
            })
        };

        let rewritten: Option<String>;
        if let Some((marker, open_len)) = fence {
            // Closing fence: same marker char, at least the opening run
            // length, blank remainder.
            let run: Vec<char> = rest
                .chars()
                .take_while(|&c| c != ' ' && c != '\t')
                .collect();
            let closing = indent <= 3
                && run.first() == Some(&marker)
                && run.iter().all(|&c| c == marker)
                && run.len() >= open_len
                && rest.chars().skip(run.len()).all(|c| c == ' ' || c == '\t');
            if closing {
                fence = None;
            }
            rewritten = None;
        } else if indent > 3 {
            rewritten = None;
        } else {
            // Fence opening: ` {0,3}` + ``` or ~~~ (3+).
            let fence_open = match rest.chars().next() {
                Some(marker @ ('`' | '~')) => {
                    let run = rest.chars().take_while(|&c| c == marker).count();
                    (run >= 3).then_some((marker, run))
                }
                _ => None,
            };
            if let Some(open) = fence_open {
                fence = Some(open);
                rewritten = None;
            } else {
                let starts_dollar = rest.starts_with("$$");
                let ends_dollar = ends.ends_with("$$");
                let dollar_self_contained = starts_dollar && ends_dollar && ends.len() > 4;
                let starts_bracket = rest.starts_with("\\[");
                let bracket_self_contained = starts_bracket && ends.ends_with("\\]");
                if in_dollar_block {
                    if ends_dollar {
                        in_dollar_block = false;
                        rewritten = None;
                    } else {
                        rewritten = lone_rewrite(body).or_else(|| list_marker_rewrite(body));
                    }
                } else if in_bracket_block {
                    if ends.ends_with("\\]") {
                        in_bracket_block = false;
                        rewritten = None;
                    } else {
                        rewritten = lone_rewrite(body).or_else(|| list_marker_rewrite(body));
                    }
                } else if starts_dollar && !dollar_self_contained {
                    in_dollar_block = true;
                    rewritten = None;
                } else if starts_bracket && !bracket_self_contained {
                    in_bracket_block = true;
                    rewritten = None;
                } else {
                    rewritten = None;
                }
            }
        }

        match rewritten {
            Some(body_out) => {
                out.push_str(&body_out);
                out.push_str(newline);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Whether the source gap between two blocks contains a blank line. Blank
/// lines are quoted with `>` markers stripped (`> a\n>\n> b` has a blank
/// line between the two paragraphs). The boundary segments (before the first
/// newline / after the last) belong to the neighboring block lines.
fn contains_blank_line(gap: &str) -> bool {
    let mut segments = gap.split('\n');
    let _leading_boundary = segments.next();
    // Skip the trailing boundary segment as well; only the middle segments
    // are actual lines of the gap.
    let mut segments = segments.peekable();
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            break;
        }
        if is_blank_quoted_line(segment) {
            return true;
        }
    }
    false
}

/// A line that is blank after stripping blockquote markers (`^ {0,3}>` per
/// nesting level) and ECMA-262 whitespace.
fn is_blank_quoted_line(line: &str) -> bool {
    let mut rest = line;
    loop {
        let bytes = rest.as_bytes();
        let mut i = 0;
        while i < 3 && bytes.get(i) == Some(&b' ') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'>') {
            rest = &rest[i + 1..];
            continue;
        }
        break;
    }
    rest.chars().all(is_js_whitespace)
}

/// Build the block list for a container's children, synthesizing `space`
/// blocks where the source has blank lines (marked emits `space` tokens for
/// blank lines between block tokens; comrak drops them). Leading/trailing
/// blank lines become leading/trailing space blocks.
fn strip_html_comments(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find("<!--") {
        output.push_str(&rest[..start]);
        rest = match rest[start + 4..].find("-->") {
            Some(end) => &rest[start + 4 + end + 3..],
            None => "",
        };
    }
    output.push_str(rest);
    output
}

fn synthesize_blocks<'a>(
    children: Vec<Node<'a>>,
    source: &str,
    index: &LineIndex,
    container_start: usize,
    container_end: usize,
) -> Vec<Block<'a>> {
    let mut blocks: Vec<Block<'a>> = Vec::with_capacity(children.len() * 2 + 1);

    if let Some(first) = children.first() {
        let start = node_start_offset(source, index, first);
        if contains_blank_line(&source[container_start..start]) {
            blocks.push(Block::Space);
        }
    }

    for (position, child) in children.iter().enumerate() {
        if position > 0 {
            let prev_end = node_end_offset(source, index, children[position - 1]);
            let next_start = node_start_offset(source, index, child);
            if contains_blank_line(&source[prev_end + 1..next_start]) {
                blocks.push(Block::Space);
            }
        }
        blocks.push(Block::Node(child));
    }

    if let Some(last) = children.last() {
        let last_end = node_end_offset(source, index, last);
        if last_end < container_end && contains_blank_line(&source[last_end + 1..container_end]) {
            blocks.push(Block::Space);
        }
    }

    let mut position = blocks.len();
    while position > 0 {
        position -= 1;
        let comment_only = match &blocks[position] {
            Block::Node(node) => match &node.data.borrow().value {
                NodeValue::HtmlBlock(html) => strip_html_comments(&html.literal).trim().is_empty(),
                _ => false,
            },
            Block::Space => false,
        };
        if !comment_only {
            continue;
        }
        blocks.remove(position);
        if matches!(blocks.get(position), Some(Block::Space))
            && (position == 0 || matches!(blocks.get(position - 1), Some(Block::Space)))
        {
            blocks.remove(position);
        } else if position == blocks.len()
            && position > 0
            && matches!(blocks.get(position - 1), Some(Block::Space))
        {
            blocks.remove(position - 1);
        }
        position = position.min(blocks.len());
    }
    blocks
}

// `source` is kept for signature parity with the other helpers (FR-L1 R3);
// the index alone answers position lookups now.
fn node_start_offset(_source: &str, index: &LineIndex, node: Node<'_>) -> usize {
    let sp = node.data.borrow().sourcepos;
    index.byte_offset_of(sp.start.line, sp.start.column)
}

fn node_end_offset(_source: &str, index: &LineIndex, node: Node<'_>) -> usize {
    let sp = node.data.borrow().sourcepos;
    index.byte_offset_of(sp.end.line, sp.end.column)
}

/// `trimPartialClosingFences` (markdown.ts:25-48): recursively find the last
/// code token (through list items / blockquotes) and trim a streamed partial
/// closing fence from its text so code blocks do not shrink/flicker when the
/// final fence character arrives.
fn trim_partial_closing_fences<'a>(node: Node<'a>, source: &str, index: &LineIndex) {
    fn walk<'a>(node: Node<'a>, source: &str, index: &LineIndex) {
        let is_container = matches!(
            node.data.borrow().value,
            NodeValue::List(_)
                | NodeValue::Item(_)
                | NodeValue::TaskItem(_)
                | NodeValue::BlockQuote
        );
        if is_container {
            if let Some(last_child) = node.children().last() {
                walk(last_child, source, index);
            }
            return;
        }
        if !matches!(node.data.borrow().value, NodeValue::CodeBlock(_)) {
            return;
        }

        let sp = node.data.borrow().sourcepos;
        let raw = node_slice(source, index, sp);

        // /^(`{3,}|~{3,})/ (markdown.ts:41)
        let Some(marker_char) = fence_marker(raw) else {
            return;
        };
        let marker_len = raw.bytes().take_while(|&b| b == marker_char as u8).count();

        let last_line = raw.rsplit('\n').next().unwrap_or(raw);
        let last_line_len = last_line.chars().count();
        if last_line.is_empty()
            || last_line_len >= marker_len
            || !last_line.chars().all(|c| c == marker_char)
        {
            return;
        }

        // token.text = token.text.slice(0, -lastLine.length).replace(/\n$/, "")
        let mut data = node.data.borrow_mut();
        if let NodeValue::CodeBlock(code_block) = &mut data.value {
            let keep = code_block.literal.len().saturating_sub(last_line.len());
            let mut text = code_block.literal[..keep].to_string();
            if text.ends_with('\n') {
                text.pop();
            }
            code_block.literal = text;
        }
    }
    if let Some(last_child) = node.children().last() {
        walk(last_child, source, index);
    }
}

/// `^(`{3,}|~{3,})` fence marker check for `trimPartialClosingFences`.
fn fence_marker(raw: &str) -> Option<char> {
    let mut chars = raw.chars();
    let first = chars.next()?;
    if (first == '`' || first == '~') && raw.chars().take(3).all(|c| c == first) {
        Some(first)
    } else {
        None
    }
}

/// V110-05 test oracle: whether a fenced code block's top-level source slice
/// ends with its closing fence (CommonMark: same marker, at least the
/// opener's length, up to three spaces of indentation, spaces only around
/// it). The renderer reads comrak's `NodeCodeBlock::closed` instead, which
/// applies the indentation rule relative to the container; this text
/// derivation is kept as the oracle the node flag is checked against
/// (`active_code_block_lines_match_the_judgment_derivation`).
#[cfg(test)]
fn code_block_is_closed(raw: &str) -> bool {
    let Some(marker) = fence_marker(raw) else {
        return false;
    };
    let marker_len = raw.bytes().take_while(|&b| b == marker as u8).count();
    let Some(last_line) = raw.rsplit('\n').next() else {
        return false;
    };
    // CommonMark: the closing fence may be indented by up to three spaces
    // and followed by spaces/tabs only. A line indented further is content.
    let indent = last_line.len() - last_line.trim_start_matches([' ', '\t']).len();
    if indent > 3 {
        return false;
    }
    let last_line = last_line.trim();
    last_line.len() >= marker_len && last_line.chars().all(|c| c == marker)
}

/// V110-05 probe: complete (newline-terminated) content lines of a code
/// block, matching the judgment script's bundle-side derivation
/// (`judge.py::_split_fences`): every line between the fences counts except
/// the still-open last line of the source. `trimmed_newline` marks a last
/// line whose newline the component owner trimmed off the source.
fn active_code_block_lines(
    source: &str,
    index: &LineIndex,
    sp: Sourcepos,
    fenced: bool,
    closed: bool,
    trimmed_newline: bool,
) -> u64 {
    let raw = node_slice(source, index, sp);
    let end = index.byte_offset_of(sp.end.line, sp.end.column);
    let terminated = source.as_bytes().get(end + 1) == Some(&b'\n') || (trimmed_newline && !closed);
    let lines = raw.split('\n').count() as u64;
    if fenced {
        // opener + content (+ closing fence); the unterminated last line of
        // an open block is the open line.
        lines.saturating_sub(1 + u64::from(closed) + u64::from(!closed && !terminated))
    } else {
        lines.saturating_sub(u64::from(!terminated))
    }
}

/// marked's `lang` normalization: `lang.trim().replace(/\\([\p{P}\p{S}])/gu,
/// "$1")` (marked 18 `fences` tokenizer). comrak's `info` is the raw info
/// string; unescape punctuation so the border line matches upstream.
fn normalize_info(info: &str) -> String {
    static ESCAPED_PUNCT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\\([\p{P}\p{S}])").expect("valid punctuation escape regex")
    });
    ESCAPED_PUNCT.replace_all(info.trim(), "$1").into_owned()
}

/// `codeRemoveIndent` (marked): remove `{1,4} spaces` or `{0,3} spaces +
/// tab` from the start of each line — used for indented code blocks.
fn remove_code_indent(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (content, newline) = match line.strip_suffix('\n') {
            Some(content) => (content, Some('\n')),
            None => (line, None),
        };
        let bytes = content.as_bytes();
        let mut spaces = 0;
        while spaces < bytes.len() && bytes[spaces] == b' ' {
            spaces += 1;
        }
        if (1..=4).contains(&spaces) {
            out.push_str(&content[spaces..]);
        } else if spaces <= 3 && bytes.get(spaces) == Some(&b'\t') {
            out.push_str(&content[spaces + 1..]);
        } else {
            out.push_str(content);
        }
        if let Some(nl) = newline {
            out.push(nl);
        }
    }
    out
}

/// `preserveBackslashEscapes`: re-emit `\` before ASCII punctuation in a text
/// node's source slice (comrak resolves escapes into the literal).
fn re_escape_backslashes(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek().copied() {
                Some(next) if next.is_ascii_punctuation() => {
                    out.push('\\');
                    out.push(next);
                    chars.next();
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Strip ANSI/OSC/APC escape sequences (used for the link fallback
/// comparison, which must use unstyled text).
fn strip_ansi(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if let Some(ansi) = extract_ansi_code(text, i) {
            i += ansi.length;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// marked's `StrictStrikethroughTokenizer` regex
/// (`/^(~~)(?=[^\s~])((?:\\.|[^\\])*?(?:\\.|[^\s~\\]))\1(?=[^~]|$)/`,
/// markdown.ts:6): a strike requires `~~` openers/closers with non-whitespace
/// non-tilde bounds and content that ends on a non-whitespace/non-tilde/non-
/// backslash character (or an escaped pair). comrak's GFM strikethrough also
/// matches single tildes (`~x~`), so strikes that fail this check are
/// re-rendered as plain text.
fn is_marked_strikethrough(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("~~") else {
        return false;
    };
    let chars: Vec<char> = rest.chars().collect();
    let n = chars.len();
    if n == 0 || chars[0] == '~' || is_js_whitespace(chars[0]) {
        return false;
    }
    for end in 1..=n {
        if end + 2 > n {
            break;
        }
        if chars[end] != '~' || chars[end + 1] != '~' {
            continue;
        }
        // (?=[^~]|$)
        if end + 2 < n && chars[end + 2] == '~' {
            continue;
        }
        if strike_content_parses(&chars[..end]) {
            return true;
        }
    }
    false
}

/// `((?:\\.|[^\\])*?(?:\\.|[^\s~\\]))`: the content is a run of
/// escape pairs / non-backslash characters ending on an escape pair or a
/// non-whitespace non-tilde non-backslash character.
fn strike_content_parses(content: &[char]) -> bool {
    let n = content.len();
    if n == 0 {
        return false;
    }
    for split in 0..n {
        // Final unit: escape pair (backslash + any) or single [^\s~\\].
        let final_ok = if split == n - 1 {
            let c = content[split];
            c != '\\' && !is_js_whitespace(c) && c != '~'
        } else if content[split] == '\\' && split == n - 2 {
            true
        } else {
            continue;
        };
        if final_ok && strike_units_parse(&content[..split]) {
            return true;
        }
    }
    false
}

/// `(?:\\.|[^\\])*`: escape pairs and single non-backslash characters.
fn strike_units_parse(units: &[char]) -> bool {
    let mut i = 0;
    while i < units.len() {
        if units[i] == '\\' {
            if i + 1 >= units.len() {
                return false;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    true
}

/// CommonMark backslash escape: an odd number of `\` before a delimiter
/// keeps it literal. The fallback runs on raw source slices in the LaTeX
/// path, so escaped delimiters must not pair.
fn is_escaped_delimiter(chars: &[char], index: usize) -> bool {
    let mut backslashes = 0;
    let mut cursor = index;
    while cursor > 0 && chars[cursor - 1] == '\\' {
        backslashes += 1;
        cursor -= 1;
    }
    backslashes % 2 == 1
}

/// CJK punctuation that upstream's CJK-friendly emphasis tokenizer treats as
/// ordinary text for flanking purposes (#10730). CJK letters are already
/// non-punctuation to CommonMark; only punctuation adjacent to a delimiter
/// changes the decision. Keeping the set to punctuation avoids styling
/// intraword delimiters such as `foo_bar_中文`.
fn is_cjk_punctuation(c: char) -> bool {
    matches!(
        c as u32,
        0x3001..=0x303f
            | 0x30a0
            | 0x30fb
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6b
            | 0xff01..=0xff20
            | 0xff3b..=0xff40
            | 0xff5b..=0xff65
    )
}

impl Markdown {
    pub fn new(
        text: impl Into<String>,
        padding_x: usize,
        padding_y: usize,
        theme: Arc<MarkdownTheme>,
        default_text_style: Option<DefaultTextStyle>,
        options: Option<MarkdownOptions>,
    ) -> Self {
        Self {
            text: text.into().into(),
            padding_x,
            padding_y,
            default_text_style,
            theme,
            options: options.unwrap_or_default(),
            default_style_prefix: RefCell::new(None),
            cache: RefCell::new(None),
            previous_blocks: RefCell::new(BlockMap::new()),
            previous_blocks_render_latex: Cell::new(None),
            block_highlighted_code: RefCell::new(None),
            streaming_highlight: RefCell::new(None),
            block_highlight_state: RefCell::new(None),
            wrapped_prefix: RefCell::new(None),
            block_final_token_lines: Cell::new(None),
            block_code_trimmed_newline: Cell::new(false),
            streaming_highlight_enabled: Cell::new(false),
            source_trailing_newline_trimmed: Cell::new(false),
            revision: Cell::new(0),
            instance_id: crate::tui::next_cache_instance_id(),
            last_external_revision: Cell::new(0),
            revision_hook: RefCell::new(None),
        }
    }

    /// `setText` (markdown.ts:319-322 @ 0f21a3319): keep the rendered blocks
    /// for the next render; only the frame cache is cleared. An unchanged
    /// text keeps the frame cache too, so a stable slot's revision does not
    /// churn on every delta (the lazy transform still runs on each render and
    /// can invalidate the frame by itself).
    pub fn set_text(&mut self, text: impl Into<String>) {
        let text: String = text.into();
        if text == *self.text {
            return;
        }
        // V110-05: a non-append rewrite (Mermaid/transform switch, slot
        // reuse for another message) discards the active block's streaming
        // state together with the block generation it belonged to; the next
        // active code block cold-starts a fresh one instead of paying a
        // counted fallback.
        if !text.starts_with(self.text.as_ref()) {
            *self.streaming_highlight.get_mut() = None;
        }
        if let Some(cache) = self.cache.get_mut().take() {
            if cache.render_latex == self.options.render_latex {
                *self.previous_blocks.get_mut() = cache.blocks;
                self.previous_blocks_render_latex
                    .set(Some(cache.render_latex));
            } else {
                self.previous_blocks.get_mut().clear();
                self.previous_blocks_render_latex.set(None);
            }
        }
        self.text = text.into();
        self.bump_revision();
    }

    fn bump_revision(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
        crate::tui::mark_dirty(self.instance_id);
        if let Some(hook) = self.revision_hook.borrow().as_ref() {
            hook();
        }
    }

    /// V110-07 R4.3.1: a callback invoked on every revision bump of this
    /// component (including the lazy external-revision bump of
    /// [`Component::cache_revision`]). An owner that aggregates this
    /// component's revision into its own (the assistant message) installs a
    /// hook that marks the owner, so a transcript index that only examines
    /// marked children sees the aggregate change. Additive; `None` by
    /// default.
    pub fn set_revision_hook(&mut self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.revision_hook.borrow_mut() = hook;
    }

    /// V110-05: whether this component currently holds a streaming highlighter
    /// for an active code block (diagnostics and lifecycle tests; R1.5.4 —
    /// stable blocks never hold one).
    pub fn has_streaming_highlight_state(&self) -> bool {
        self.streaming_highlight.borrow().is_some()
    }

    /// V110-05: opt in to (or out of) the active-block incremental paths of
    /// a component whose text is still streaming — the active code block's
    /// incremental highlighting (when the theme provides a factory) and, as
    /// of V110-06, its line cache. The owner that streams text enables it
    /// while streaming and disables it once the text is complete: disabling
    /// releases both states at once, so a finished message whose last block
    /// is an unclosed fence keeps no parser state and no cached token lines
    /// (R1.5.4); the next render merges the chunked output of the blocks
    /// that streamed into one segment each (one copy on a finished frame,
    /// never on a streaming one). Rendering is not affected either way —
    /// both paths produce the same bytes.
    pub fn set_streaming_highlight_enabled(&mut self, enabled: bool) {
        let was_enabled = self.streaming_highlight_enabled.replace(enabled);
        if !enabled {
            *self.streaming_highlight.get_mut() = None;
            *self.wrapped_prefix.get_mut() = None;
            if was_enabled
                && let Some(cache) = self.cache.get_mut().take()
                && cache.render_latex == self.options.render_latex
            {
                // The frame's blocks move to the previous generation so the
                // next (finished) frame rebuilds the set and merges the
                // chunked lines of the blocks that streamed.
                self.previous_blocks.get_mut().extend(cache.blocks);
                self.previous_blocks_render_latex
                    .set(Some(cache.render_latex));
            }
        }
    }

    /// V110-06: whether this component currently keeps a line cache for the
    /// active code block (lifecycle tests; R1.5.4 — released with the stream).
    pub fn has_wrapped_prefix(&self) -> bool {
        self.wrapped_prefix.borrow().is_some()
    }

    /// V110-05: record that the owner trimmed a trailing newline off the
    /// source before [`set_text`](Self::set_text) (upstream `text.trim()` on
    /// assistant text). Only the last block's last line is affected: it is
    /// complete in the message, so the streaming highlighter commits it in
    /// the frame it completes instead of one frame later. Rendering is not
    /// affected — the highlighter's result never carries the trailing empty
    /// element either way.
    pub fn set_source_trailing_newline_trimmed(&mut self, trimmed: bool) {
        self.source_trailing_newline_trimmed.set(trimmed);
    }

    /// Shared render output (V19-04 R1.4.6.2): internal/layout consumers
    /// reuse the immutable line set without materializing a `Vec<String>`.
    /// V110-06 R3.3.1: the set is assembled from the blocks' own shared
    /// segments — a block rendered in this frame contributes the lines it
    /// just produced, a reused block contributes the segment it already
    /// holds — so assembling a frame copies no rendered line; the frozen
    /// [`Component::render`] wrapper materializes one `Vec<String>` at the
    /// public boundary.
    pub fn render_shared(&self, width: usize) -> SharedLines {
        // Available width for content (subtract horizontal padding).
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);

        // Apply the width-aware transform (markdown.ts:285). The transform
        // runs on every render (not only on cache misses like upstream):
        // the transformed text is part of the cache key, so a stateful
        // transform (e.g. the mermaid streaming/final switch) cannot serve
        // stale lines.
        let transformed_text: Arc<str> = match &self.options.transform {
            Some(transform) => {
                let transformed = transform(&self.text, content_width);
                if transformed == *self.text {
                    Arc::clone(&self.text)
                } else {
                    Arc::from(transformed)
                }
            }
            None => Arc::clone(&self.text),
        };

        // Check cache.
        let cached = self
            .cache
            .borrow()
            .as_ref()
            .filter(|cache| {
                (Arc::ptr_eq(&cache.text, &self.text) || cache.text == self.text)
                    && (Arc::ptr_eq(&cache.transformed, &transformed_text)
                        || cache.transformed == transformed_text)
                    && cache.width == width
                    && cache.render_latex == self.options.render_latex
            })
            .map(|cache| cache.lines.clone());
        if let Some(lines) = cached {
            return lines;
        }

        // Don't render anything if there's no actual text (upstream checks
        // the transformed text, markdown.ts:288).
        if transformed_text.trim().is_empty() {
            let result = SharedLines::single(vec![String::new()]);
            *self.cache.borrow_mut() = Some(MarkdownCache {
                text: Arc::clone(&self.text),
                transformed: transformed_text,
                width,
                render_latex: self.options.render_latex,
                lines: result.clone(),
                blocks: BlockMap::new(),
            });
            self.previous_blocks.borrow_mut().clear();
            return result;
        }

        // Replace tabs with 3 spaces for consistent rendering.
        let normalized_text: Cow<'_, str> = if transformed_text.contains('\t') {
            Cow::Owned(transformed_text.replace('\t', "   "))
        } else {
            Cow::Borrowed(&transformed_text)
        };
        let normalized_text = normalized_text.as_ref();

        // Display-math shadow source (see `rewrite_setext_lone_operators`):
        // comrak parses the rewritten copy so a setext underline inside a
        // `$$`/`\[` block cannot cut the paragraph in half before the
        // render-layer LaTeX recognizer sees it. The rewrite is
        // same-length, so every sourcepos below still slices the original
        // `normalized_text`. Skipped when LaTeX rendering is off — the raw
        // fallbacks there echo comrak node values, which would show the
        // `.` bytes.
        let parse_text;
        let parse_source: &str = if self.options.render_latex {
            parse_text = rewrite_setext_lone_operators(normalized_text);
            &parse_text
        } else {
            normalized_text
        };

        // Parse markdown (comrak replaces marked's lexer). The line index
        // is built once here (single pass, FR-L1) and shared by every
        // sourcepos → offset translation below.
        let line_index = LineIndex::build(normalized_text);
        let arena = Arena::new();
        let root = parse_document(&arena, parse_source, &parser_options());
        trim_partial_closing_fences(root, normalized_text, &line_index);

        let top_blocks = synthesize_blocks(
            root.children().collect(),
            normalized_text,
            &line_index,
            0,
            normalized_text.len(),
        );

        // Reuse rendered top-level blocks (#10971). Reference-link
        // definitions resolve anywhere in the document, so documents that
        // define them render without block reuse (upstream `tokens.links`).
        let code_block_lines = code_block_line_ranges(root);
        let reuse_blocks = !has_reference_definitions(normalized_text, &code_block_lines);
        let mut previous_blocks = std::mem::take(&mut *self.previous_blocks.borrow_mut());
        if self.previous_blocks_render_latex.get() != Some(self.options.render_latex) {
            previous_blocks.clear();
        }
        self.previous_blocks_render_latex.set(None);
        if let Some(cache) = self.cache.borrow_mut().take()
            && cache.render_latex == self.options.render_latex
        {
            previous_blocks.extend(cache.blocks);
        }

        let default_style_prefix = self.get_default_style_prefix();
        let default_context = InlineStyleContext {
            apply_text: &|text: &str| self.apply_default_style(text),
            style_prefix: &default_style_prefix,
            wrap_style_prefix: "",
            restore_style_prefix_on_list: false,
        };

        // V110-06 R3.3.1: the frame's line segments, in order.
        let mut block_map: BlockMap = BlockMap::new();
        let mut segments: Vec<Arc<[String]>> = Vec::with_capacity(top_blocks.len());
        // V110-05: the active block's streaming highlighter travels with the
        // render (it cannot be borrowed across `render_block`, which takes
        // `&self`). Each re-rendered block may claim it through the
        // `block_highlight_state` slot; when the last block was re-rendered
        // and no code block claimed the state (the stream moved on to a
        // paragraph, a Mermaid transform moved the block), it is released.
        let mut streaming = self.streaming_highlight.borrow_mut().take();
        // V110-06: likewise the line cache, offered to the last block only.
        let mut wrapped_prefix = self.wrapped_prefix.borrow_mut().take();
        // V110-06: a finished stream merges the chunked output of the blocks
        // that streamed (one copy, on a non-streaming frame).
        let compact_chunks = !self.streaming_highlight_enabled.get();
        let last_position = top_blocks.len().checked_sub(1);
        let mut last_block_rendered = false;
        let mut claimed_by_last_block = false;
        for (position, block) in top_blocks.iter().enumerate() {
            let is_last_block = Some(position) == last_position;
            let next_type = top_blocks.get(position + 1).map(Block::token_type);
            // V110-06 R3.3.2: the key is borrowed from the source; only a
            // block seen for the first time allocates a `String` for the map.
            let raw: Cow<'_, str> = block_raw(block, normalized_text, &line_index);
            let mut owned_key: Option<String> = None;
            let mut reused = if reuse_blocks {
                if let Some(hit) = block_map.get(raw.as_ref()) {
                    Some(Arc::clone(hit))
                } else if let Some((key, rendered)) = previous_blocks.remove_entry(raw.as_ref()) {
                    owned_key = Some(key);
                    Some(rendered)
                } else {
                    None
                }
            } else {
                None
            };
            let from_map = reuse_blocks && owned_key.is_none() && reused.is_some();
            let needs_render = match &reused {
                None => true,
                Some(rendered) => rendered.width != width || rendered.next_token_type != next_type,
            };
            let rendered_now = needs_render;
            if needs_render {
                let mut rendered = match reused.take() {
                    Some(shared) => {
                        Arc::try_unwrap(shared).unwrap_or_else(|shared| (*shared).clone())
                    }
                    None => RenderedBlock {
                        width,
                        next_token_type: next_type,
                        lines: SharedLines::default(),
                        highlighted_code: HashMap::new(),
                    },
                };
                *self.block_highlight_state.borrow_mut() = Some(BlockHighlightState {
                    streaming: streaming.take(),
                    is_last_block,
                    claimed: false,
                    wrapped_prefix: if is_last_block {
                        wrapped_prefix.take()
                    } else {
                        None
                    },
                });
                self.render_block(
                    block,
                    normalized_text,
                    &line_index,
                    width,
                    content_width,
                    next_type,
                    &default_context,
                    &mut rendered,
                );
                if let Some(slot) = self.block_highlight_state.borrow_mut().take() {
                    streaming = slot.streaming;
                    wrapped_prefix = slot.wrapped_prefix;
                    if is_last_block {
                        last_block_rendered = true;
                        claimed_by_last_block = slot.claimed;
                    }
                }
                reused = Some(Arc::new(rendered));
            } else if compact_chunks
                && let Some(shared) = reused.as_mut()
                && shared.lines.segments().len() > 1
            {
                *shared = Arc::new(compact_rendered_block(shared));
            }
            let rendered = reused.expect("block is either reused or rendered");
            if reuse_blocks && !(from_map && !rendered_now) {
                // A block re-rendered from a same-frame duplicate replaces
                // the entry (last writer wins, as the plain insert did); a
                // block taken from the previous generation keeps its key.
                let key = owned_key.take().unwrap_or_else(|| {
                    #[cfg(test)]
                    BLOCK_KEY_ALLOCATIONS.with(|count| count.set(count.get() + 1));
                    raw.into_owned()
                });
                block_map.insert(key, Arc::clone(&rendered));
            }
            segments.extend_from_slice(rendered.lines.segments());
        }
        if last_block_rendered && !claimed_by_last_block {
            streaming = None;
        }
        *self.streaming_highlight.borrow_mut() = streaming;
        // The cache belongs to the active block: a last block that is not an
        // open code block (or a finished stream) leaves nothing to offer
        // next time, whatever an earlier block handed back.
        let last_is_open_code_block =
            last_position.is_some_and(|position| match &top_blocks[position] {
                Block::Node(node) => match &node.data.borrow().value {
                    NodeValue::CodeBlock(code_block) => !code_block.closed,
                    _ => false,
                },
                Block::Space => false,
            }) && self.streaming_highlight_enabled.get();
        *self.wrapped_prefix.borrow_mut() = if last_is_open_code_block {
            wrapped_prefix
        } else {
            None
        };

        // Top/bottom padding (empty lines).
        let bg_fn = self
            .default_text_style
            .as_ref()
            .and_then(|s| s.bg_color.as_ref());
        let empty_line = " ".repeat(width);
        let mut empty_lines: Vec<String> = Vec::new();
        for _ in 0..self.padding_y {
            let line = if let Some(bg_fn) = bg_fn {
                apply_background_to_line(&empty_line, width, |text| bg_fn(text))
            } else {
                #[cfg(test)]
                MATERIALIZED_LINE_BYTES.with(|bytes| bytes.set(bytes.get() + empty_line.len()));
                empty_line.clone()
            };
            empty_lines.push(line);
        }

        // Combine top padding, content, and bottom padding.
        let mut all_segments: Vec<Arc<[String]>> = Vec::with_capacity(segments.len() + 2);
        if !empty_lines.is_empty() {
            let padding: Arc<[String]> = Arc::from(std::mem::take(&mut empty_lines));
            all_segments.push(Arc::clone(&padding));
            all_segments.extend(segments);
            all_segments.push(padding);
        } else {
            all_segments.extend(segments);
        }
        if all_segments.is_empty() {
            all_segments.push(Arc::from(vec![String::new()]));
        }
        let result = SharedLines::from_segments(all_segments);

        // Update cache.
        *self.cache.borrow_mut() = Some(MarkdownCache {
            text: Arc::clone(&self.text),
            transformed: transformed_text,
            width,
            render_latex: self.options.render_latex,
            lines: result.clone(),
            blocks: block_map,
        });
        result
    }

    /// Fingerprint of the inputs the final output of a token line depends
    /// on besides the line itself and the width (V110-06 `style_key`): the
    /// horizontal margins, the default text style prefix and whether a
    /// background is applied. A theme or transform change reaches the
    /// component as `invalidate()`, which drops the line cache.
    fn wrap_style_key(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.padding_x.hash(&mut hasher);
        self.default_style_prefix
            .borrow()
            .as_ref()
            .hash(&mut hasher);
        self.default_text_style
            .as_ref()
            .is_some_and(|style| style.bg_color.is_some())
            .hash(&mut hasher);
        hasher.finish()
    }

    /// The final output lines of one token line: wrapped to the content
    /// width, with margins, padded or backgrounded to the full width
    /// (upstream `renderBlock`, markdown.ts @ 0f21a3319).
    fn layout_token_line(
        &self,
        line: &str,
        width: usize,
        content_width: usize,
        out: &mut Vec<String>,
    ) {
        if is_image_line(line) {
            // #12017: image lines skip wrapping (see `render_block`).
            out.push(line.to_string());
            return;
        }
        #[cfg(test)]
        WRAPPED_TOKEN_LINES.with(|count| count.set(count.get() + 1));
        let left_margin = " ".repeat(self.padding_x);
        let right_margin = " ".repeat(self.padding_x);
        for wrapped_line in wrap_text_with_ansi(line, content_width) {
            let line_with_margins = format!("{left_margin}{wrapped_line}{right_margin}");
            if let Some(bg_fn) = self
                .default_text_style
                .as_ref()
                .and_then(|style| style.bg_color.as_ref())
            {
                out.push(apply_background_to_line(
                    &line_with_margins,
                    width,
                    |text| bg_fn(text),
                ));
            } else {
                let visible_len = visible_width(&line_with_margins);
                out.push(format!(
                    "{line_with_margins}{}",
                    " ".repeat(width.saturating_sub(visible_len))
                ));
            }
        }
    }

    /// Render one top-level block to final output lines (upstream
    /// `renderBlock`, markdown.ts @ 0f21a3319). The block's highlighted code
    /// survives a resize or a spacing change. V110-06 R3.2: the active
    /// top-level code block reuses the final output of every complete token
    /// line from its [`WrappedPrefix`] and lays out only the lines that
    /// changed; every other block (and the code block when no cache applies)
    /// is laid out whole, as before.
    #[allow(clippy::too_many_arguments)]
    fn render_block(
        &self,
        block: &Block<'_>,
        source: &str,
        index: &LineIndex,
        width: usize,
        content_width: usize,
        next_token_type: Option<TokenType>,
        style_context: &InlineStyleContext<'_>,
        rendered: &mut RenderedBlock,
    ) {
        #[cfg(test)]
        BLOCK_RENDER_COUNT.with(|count| count.set(count.get() + 1));
        let highlighted = std::mem::take(&mut rendered.highlighted_code);
        *self.block_highlighted_code.borrow_mut() = Some(highlighted);
        self.block_final_token_lines.set(None);
        self.block_code_trimmed_newline.set(false);

        // V110-06: a top-level code block of a streaming component keeps its
        // lines structured for the line cache (the complete highlighted
        // lines stay shared with the highlighter); everything else goes
        // through `render_token`. A component whose text is complete lays
        // the block out whole and keeps no cache (R1.5.4).
        let is_code_block = matches!(block, Block::Node(node)
            if matches!(node.data.borrow().value, NodeValue::CodeBlock(_)));
        let mut code: Option<CodeBlockLines> = None;
        let mut token_lines: Vec<String> =
            if is_code_block && self.streaming_highlight_enabled.get() {
                let Block::Node(node) = block else {
                    unreachable!("checked above");
                };
                code = Some(self.code_block_lines(node, source, index, next_token_type));
                Vec::new()
            } else {
                // #12017 (markdown.ts @ fb0fe823): image lines skip wrapping,
                // so split them here — hard breaks after an image must stay
                // separate rows, otherwise the text after a multi-row inline
                // image drew over the image.
                self.render_token(
                    block,
                    source,
                    index,
                    content_width,
                    next_token_type,
                    style_context,
                )
                .into_iter()
                .flat_map(|line| {
                    if is_image_line(&line) {
                        line.split('\n').map(str::to_owned).collect::<Vec<_>>()
                    } else {
                        vec![line]
                    }
                })
                .collect()
            };
        let final_lines = code
            .as_ref()
            .and_then(CodeBlockLines::final_lines)
            .or(self.block_final_token_lines.get());

        // V110-06: the last top-level code block of a streaming component
        // keeps a line cache; it is offered through the block state slot.
        let cached = if let Some(code) = &mut code {
            let mut slot = self.block_highlight_state.borrow_mut();
            match slot.as_mut() {
                Some(state) if state.is_last_block => {
                    let style_key = self.wrap_style_key();
                    let offered = state.wrapped_prefix.take();
                    let total = code.token_line_count();
                    let (covered, rewrapped) = match &offered {
                        Some(prefix) if prefix.width == width && prefix.style_key == style_key => {
                            let covered = (0..total)
                                .take_while(|&position| {
                                    prefix.token_lines.get(position).is_some_and(|cached| {
                                        code.token_line_matches(position, cached)
                                    })
                                })
                                .count();
                            // Complete lines laid out again although their
                            // generation (width/style) was unchanged — 0 on
                            // an append frame.
                            (covered, prefix.final_lines.saturating_sub(covered))
                        }
                        _ => (0, 0),
                    };
                    let mut prefix = match offered {
                        Some(mut prefix) => {
                            prefix.token_lines.truncate(covered);
                            prefix.lines.truncate(covered);
                            prefix
                        }
                        None => Box::new(WrappedPrefix {
                            width,
                            style_key,
                            final_lines: 0,
                            token_lines: Vec::new(),
                            lines: Vec::new(),
                        }),
                    };
                    for position in covered..total {
                        let Some(line) = code.token_line(position) else {
                            break;
                        };
                        let mut out = Vec::new();
                        self.layout_token_line(line.as_str(), width, content_width, &mut out);
                        prefix.token_lines.push(line);
                        prefix.lines.push(Arc::from(out));
                    }
                    prefix.width = width;
                    prefix.style_key = style_key;
                    prefix.final_lines = final_lines.unwrap_or(0);
                    let segments = prefix.lines.clone();
                    // The closing frame still consumes the prefix (only the
                    // lines that changed are laid out), but a closed block
                    // cannot grow: nothing is kept for the next frame.
                    state.wrapped_prefix = final_lines.is_some().then_some(prefix);
                    Some((segments, rewrapped))
                }
                _ => None,
            }
        } else {
            None
        };
        if cached.is_none()
            && let Some(code) = code.take()
        {
            // Whole layout: materialize the code block's token lines.
            token_lines = code.into_token_lines();
        }
        let Some((segments, rewrapped)) = cached else {
            let mut lines = Vec::new();
            for line in token_lines {
                if is_image_line(&line) {
                    lines.push(line);
                    continue;
                }
                self.layout_token_line(&line, width, content_width, &mut lines);
            }
            rendered.lines = SharedLines::single(lines);
            self.finish_block(rendered, width, next_token_type);
            return;
        };
        #[cfg(test)]
        REWRAPPED_COMPLETE_LINES.with(|count| count.set(count.get() + rewrapped));
        crate::benchmark::note_rewrapped_lines(rewrapped as u64);
        rendered.lines = SharedLines::from_segments(segments);
        self.finish_block(rendered, width, next_token_type);
    }

    fn finish_block(
        &self,
        rendered: &mut RenderedBlock,
        width: usize,
        next_token_type: Option<TokenType>,
    ) {
        rendered.highlighted_code = self
            .block_highlighted_code
            .borrow_mut()
            .take()
            .unwrap_or_default();
        rendered.width = width;
        rendered.next_token_type = next_token_type;
    }

    /// V110-05 R3.1: route a code block through the active block's streaming
    /// highlighter. `code` is the fenced literal (its trailing newline tells
    /// the highlighter that the last line is complete) or the de-indented
    /// text; the returned lines are exactly `highlight_code(code_text, lang)`.
    /// Returns `None` when the block keeps the whole-block path:
    /// the theme has no factory, this render offers no state, the state
    /// belongs to another code block, or the block is closed while no state
    /// exists (a closed block is served from `highlighted_code`). Otherwise
    /// the state highlights the block, the probe receives the block's complete
    /// line count, and a closed block releases the state while keeping its
    /// final lines in `highlighted_code` for the V19-04 reuse (R1.5.4).
    fn highlight_streaming(
        &self,
        token: &Node<'_>,
        source: &str,
        index: &LineIndex,
        code: &str,
        lang: Option<&str>,
    ) -> Option<StreamingLines> {
        if !self.streaming_highlight_enabled.get() {
            return None;
        }
        self.theme.streaming_highlighter.as_ref()?;
        let (sourcepos, fenced, closed) = {
            let data = token.data.borrow();
            let NodeValue::CodeBlock(block) = &data.value else {
                return None;
            };
            (
                data.sourcepos,
                block.fenced,
                // comrak's own flag applies the CommonMark closing-fence rule
                // relative to the container (indent ≤ 3, same marker, ≥ the
                // opener's length); the text derivation in `code_block_is_closed`
                // is only the unit-test oracle.
                block.closed,
            )
        };
        let owner = node_start_offset(source, index, token);
        let mut slot = self.block_highlight_state.borrow_mut();
        let slot = slot.as_mut()?;
        // A trailing newline the owner trimmed off makes the last line of
        // the last block complete in the message; `code_block_lines`
        // decided that with this block's code before the highlight call
        // (same predicate), so the whole-block paths count the line as final
        // too. The `is_last_block` slot is still borrowed here for the
        // claim rules below.
        let trimmed_newline = slot.is_last_block && self.block_code_trimmed_newline.get();
        let code_with_newline;
        let code = if trimmed_newline {
            code_with_newline = format!("{code}\n");
            code_with_newline.as_str()
        } else {
            code
        };
        if slot.streaming.is_none() {
            if !slot.is_last_block || closed {
                return None;
            }
            let factory = self.theme.streaming_highlighter.as_ref()?;
            slot.streaming = Some(StreamingHighlight {
                state: factory(),
                owner: None,
            });
        }
        let streaming = slot.streaming.as_mut()?;
        if streaming.owner.is_some_and(|known| known != owner) {
            return None;
        }
        streaming.owner = Some(owner);
        let lines = streaming.state.highlight_lines(code, lang);
        slot.claimed = true;
        crate::benchmark::note_active_block_lines(active_code_block_lines(
            source,
            index,
            sourcepos,
            fenced,
            closed,
            trimmed_newline,
        ));
        if closed {
            // The stream cannot append to this block any more: drop the
            // parser state with the highlighter and keep only the result (one
            // copy of the final lines, on this frame only).
            drop(slot.streaming.take());
            let key = HighlightKey {
                language: lang.map(str::to_string),
                code: code.strip_suffix('\n').unwrap_or(code).to_string(),
            };
            let lines: Arc<[String]> = Arc::from(lines.to_vec());
            if let Some(cache) = self.block_highlighted_code.borrow_mut().as_mut() {
                cache.insert(key, lines);
            }
            return None;
        }
        Some(lines)
    }

    /// `applyDefaultStyle` (markdown.ts:250-277): base styling for all text.
    /// Background color is NOT applied here — it is applied at the padding
    /// stage to extend to the full line width.
    fn apply_default_style(&self, text: &str) -> String {
        let Some(default_style) = &self.default_text_style else {
            return text.to_string();
        };

        let mut styled = text.to_string();
        if let Some(color) = &default_style.color {
            styled = color(&styled);
        }
        if default_style.bold {
            styled = (self.theme.bold)(&styled);
        }
        if default_style.italic {
            styled = (self.theme.italic)(&styled);
        }
        if default_style.strikethrough {
            styled = (self.theme.strikethrough)(&styled);
        }
        if default_style.underline {
            styled = (self.theme.underline)(&styled);
        }
        styled
    }

    /// Style plain block text with the enclosing context (e.g. a
    /// blockquote's), else the default text style (`applyBlockTextStyle`,
    /// markdown.ts:641-643 @ 23b38e60).
    fn apply_block_text_style(&self, text: &str, style_context: &InlineStyleContext<'_>) -> String {
        (style_context.apply_text)(text)
    }

    /// `getDefaultStylePrefix` (markdown.ts:279-311), cached.
    fn get_default_style_prefix(&self) -> String {
        if let Some(prefix) = self.default_style_prefix.borrow().as_ref() {
            return prefix.clone();
        }
        let prefix = if self.default_text_style.is_none() {
            String::new()
        } else {
            self.compute_default_style_prefix()
        };
        *self.default_style_prefix.borrow_mut() = Some(prefix.clone());
        prefix
    }

    fn compute_default_style_prefix(&self) -> String {
        let mut styled = STYLE_SENTINEL.to_string();
        if let Some(default_style) = &self.default_text_style {
            if let Some(color) = &default_style.color {
                styled = color(&styled);
            }
            if default_style.bold {
                styled = (self.theme.bold)(&styled);
            }
            if default_style.italic {
                styled = (self.theme.italic)(&styled);
            }
            if default_style.strikethrough {
                styled = (self.theme.strikethrough)(&styled);
            }
            if default_style.underline {
                styled = (self.theme.underline)(&styled);
            }
        }
        match styled.find(STYLE_SENTINEL) {
            Some(index) => styled[..index].to_string(),
            None => String::new(),
        }
    }

    /// `getStylePrefix` (markdown.ts:313-318): apply a style function to a
    /// sentinel and take everything before it.
    fn get_style_prefix(&self, style_fn: &dyn Fn(&str) -> String) -> String {
        let styled = style_fn(&STYLE_SENTINEL.to_string());
        match styled.find(STYLE_SENTINEL) {
            Some(index) => styled[..index].to_string(),
            None => String::new(),
        }
    }

    /// `renderInlineTokens` (markdown.ts:492-589).
    fn render_inline_tokens(
        &self,
        node: Node<'_>,
        source: &str,
        index: &LineIndex,
        style_context: &InlineStyleContext<'_>,
    ) -> String {
        self.render_inline_tokens_in_range(node, source, index, style_context, None)
    }

    /// `renderInlineTokens` restricted to an absolute source byte range —
    /// used for the plain segments of a paragraph split around display LaTeX.
    /// A soft break at `end - 1` (the newline the next segment starts after)
    /// is excluded so the segment does not end with a stray line break.
    fn render_inline_tokens_in_range(
        &self,
        node: Node<'_>,
        source: &str,
        index: &LineIndex,
        style_context: &InlineStyleContext<'_>,
        range: Option<(usize, usize)>,
    ) -> String {
        let mut result = String::new();
        let apply_text_with_newlines = |text: &str| -> String {
            let segments: Vec<&str> = text.split('\n').collect();
            segments
                .iter()
                .map(|segment| (style_context.apply_text)(segment))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let children: Vec<Node<'_>> = match range {
            Some((start, end)) => node
                .children()
                .filter(|child| {
                    let child_start = node_start_offset(source, index, child);
                    if child_start < start || child_start >= end {
                        return false;
                    }
                    if child_start == end - 1
                        && matches!(child.data.borrow().value, NodeValue::SoftBreak)
                    {
                        return false;
                    }
                    true
                })
                .collect(),
            None => node.children().collect(),
        };

        let mut position = 0;
        let mut drop_leading_space = false;
        while position < children.len() {
            let token = children[position];
            let value = &token.data.borrow().value;
            match value {
                NodeValue::Text(_) => {
                    // Escape tokens (upstream `escape`) are resolved into
                    // text nodes; re-emit the backslash when preserving.
                    let raw = node_slice(source, index, token.data.borrow().sourcepos);
                    let raw = if drop_leading_space {
                        raw.trim_start_matches([' ', '\t'])
                    } else {
                        raw
                    };
                    drop_leading_space = false;
                    if self.options.render_latex {
                        if let Some(pending_tail) = self.render_inline_text_with_latex(
                            raw,
                            &apply_text_with_newlines,
                            &mut result,
                        ) {
                            // Pending token (markdown.ts:84-89): the raw
                            // source from the opening to the end of the
                            // inline source, i.e. the rest of this text node
                            // plus the raw slices of the remaining siblings.
                            let mut pending_raw = pending_tail.to_string();
                            for sibling in &children[position + 1..] {
                                pending_raw.push_str(node_slice(
                                    source,
                                    index,
                                    sibling.data.borrow().sourcepos,
                                ));
                            }
                            result.push_str(&apply_text_with_newlines(&pending_raw));
                            break;
                        }
                    } else {
                        // Transformed on the raw slice (escape guard), then
                        // normalized like the old `text` path.
                        let emphasized = self.render_cjk_emphasis_text(raw);
                        let rendered = if self.options.preserve_backslash_escapes {
                            re_escape_backslashes(&emphasized)
                        } else {
                            resolve_backslash_escapes(&emphasized)
                        };
                        result.push_str(&apply_text_with_newlines(&rendered));
                    }
                }
                NodeValue::Strong => {
                    let bold_content =
                        self.render_inline_tokens(token, source, index, style_context);
                    result.push_str(&(self.theme.bold)(&bold_content));
                    result.push_str(style_context.style_prefix);
                }
                NodeValue::Emph => {
                    let italic_content =
                        self.render_inline_tokens(token, source, index, style_context);
                    result.push_str(&(self.theme.italic)(&italic_content));
                    result.push_str(style_context.style_prefix);
                }
                NodeValue::Code(code) => {
                    result.push_str(&(self.theme.code)(&code.literal));
                    result.push_str(style_context.style_prefix);
                }
                NodeValue::Link(link) => {
                    let link_text = self.render_inline_tokens(token, source, index, style_context);
                    let raw = node_slice(source, index, token.data.borrow().sourcepos);
                    let (href, punctuation) = if raw.starts_with("http://")
                        || raw.starts_with("https://")
                    {
                        match link.url.char_indices().find(|(_, character)| {
                            crate::utils::is_cjk_punctuation_char(*character)
                        }) {
                            Some((position, _)) => (&link.url[..position], &link.url[position..]),
                            None => (link.url.as_str(), ""),
                        }
                    } else {
                        (link.url.as_str(), "")
                    };
                    let link_text = if !punctuation.is_empty() && link_text.ends_with(punctuation) {
                        &link_text[..link_text.len() - punctuation.len()]
                    } else {
                        link_text.as_str()
                    };
                    let styled_link = (self.theme.link)(&(self.theme.underline)(link_text));
                    if get_capabilities().hyperlinks {
                        result.push_str(&hyperlink(&styled_link, href));
                        result.push_str(style_context.style_prefix);
                    } else {
                        let href_for_comparison = href.strip_prefix("mailto:").unwrap_or(href);
                        let plain_text = strip_ansi(link_text);
                        if plain_text == href || plain_text == href_for_comparison {
                            result.push_str(&styled_link);
                        } else {
                            result.push_str(&styled_link);
                            result.push_str(&(self.theme.link_url)(&format!(" ({href})")));
                        }
                        result.push_str(style_context.style_prefix);
                    }
                    result.push_str(punctuation);
                }
                NodeValue::Strikethrough => {
                    let raw = node_slice(source, index, token.data.borrow().sourcepos);
                    if is_marked_strikethrough(raw) {
                        let del_content =
                            self.render_inline_tokens(token, source, index, style_context);
                        result.push_str(&(self.theme.strikethrough)(&del_content));
                        result.push_str(style_context.style_prefix);
                    } else {
                        // marked leaves unmatched tilde runs as plain text
                        // while still processing inner formatting; re-emit
                        // the raw tildes around the rendered children.
                        let children: Vec<Node<'_>> = token.children().collect();
                        let (prefix, suffix) = match (children.first(), children.last()) {
                            (Some(first), Some(last)) => {
                                let raw_start = node_start_offset(source, index, token);
                                let first_start = node_start_offset(source, index, first);
                                let last_end = node_end_offset(source, index, last);
                                let p = first_start.saturating_sub(raw_start);
                                let s = last_end.saturating_sub(raw_start) + 1;
                                if p <= raw.len() && s <= raw.len() && p <= s {
                                    (raw[..p].to_string(), raw[s..].to_string())
                                } else {
                                    (String::new(), String::new())
                                }
                            }
                            _ => (String::new(), String::new()),
                        };
                        if children.is_empty() {
                            result.push_str(&apply_text_with_newlines(raw));
                        } else {
                            if !prefix.is_empty() {
                                result.push_str(&apply_text_with_newlines(&prefix));
                            }
                            result.push_str(&self.render_inline_tokens(
                                token,
                                source,
                                index,
                                style_context,
                            ));
                            if !suffix.is_empty() {
                                result.push_str(&apply_text_with_newlines(&suffix));
                            }
                        }
                    }
                }
                NodeValue::LineBreak | NodeValue::SoftBreak => result.push('\n'),
                NodeValue::HtmlInline(html) => {
                    if html.starts_with("<!--") {
                        drop_leading_space = position == 0
                            || node_slice(
                                source,
                                index,
                                children[position - 1].data.borrow().sourcepos,
                            )
                            .ends_with([' ', '\t']);
                    } else {
                        result.push_str(&apply_text_with_newlines(html));
                    }
                }
                // Images and any other inline nodes render as nothing,
                // matching the upstream default case (no `text` property).
                _ => {}
            }
            position += 1;
        }

        while !style_context.style_prefix.is_empty() && result.ends_with(style_context.style_prefix)
        {
            result.truncate(result.len() - style_context.style_prefix.len());
        }
        result
    }

    /// Scan a text node's raw source for inline LaTeX — the equivalent of
    /// marked's inline `latex` tokenizer extension being called at every
    /// lexer position (markdown.ts:52-99, 645-652). Emits plain segments
    /// (with backslash-escape resolution, like comrak's resolved literal)
    /// and rendered math (`renderLatex(text) ?? raw`). Returns the pending
    /// tail when the node ends with an unclosed math opening (upstream
    /// pending token raw, markdown.ts:84-89).
    /// Fallback emphasis for delimiters adjacent to CJK punctuation
    /// (#10730/#10154). CommonMark's flanking rules classify `。`, `：`, `」`
    /// as punctuation, so `**这。**后面` stays literal; upstream's
    /// CJK-friendly tokenizer treats the CJK side as ordinary text. comrak
    /// has no tokenizer extension, so unmatched delimiter pairs left in text
    /// nodes are styled here. Non-CJK punctuation keeps CommonMark rules
    /// (`**end.**Then` stays literal).
    fn render_cjk_emphasis_text(&self, text: &str) -> String {
        if !text.contains('*') && !text.contains('_') {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0usize;
        let mut index = 0usize;
        while index < chars.len() {
            let delimiter = chars[index];
            if delimiter != '*' && delimiter != '_' {
                index += 1;
                continue;
            }
            let mut opener_end = index;
            while opener_end < chars.len() && chars[opener_end] == delimiter {
                opener_end += 1;
            }
            let run_len = opener_end - index;
            if run_len > 2 || is_escaped_delimiter(&chars, index) {
                index = opener_end;
                continue;
            }
            let opener_cjk = index
                .checked_sub(1)
                .and_then(|i| chars.get(i))
                .is_some_and(|c| is_cjk_punctuation(*c))
                || chars
                    .get(opener_end)
                    .is_some_and(|c| is_cjk_punctuation(*c));
            let mut search = opener_end;
            let mut closer = None;
            while search < chars.len() {
                if chars[search] != delimiter {
                    search += 1;
                    continue;
                }
                let mut closer_end = search;
                while closer_end < chars.len() && chars[closer_end] == delimiter {
                    closer_end += 1;
                }
                let closer_len = closer_end - search;
                if is_escaped_delimiter(&chars, search) {
                    search = closer_end;
                    continue;
                }
                let content = &chars[opener_end..search];
                let content_ok = !content.is_empty()
                    && !content[0].is_whitespace()
                    && !content[content.len() - 1].is_whitespace();
                let closer_cjk = search
                    .checked_sub(1)
                    .and_then(|i| chars.get(i))
                    .is_some_and(|c| is_cjk_punctuation(*c))
                    || chars
                        .get(closer_end)
                        .is_some_and(|c| is_cjk_punctuation(*c));
                if closer_len == run_len && content_ok && (opener_cjk || closer_cjk) {
                    closer = Some((search, closer_end));
                    break;
                }
                search = closer_end;
            }
            let Some((closer_start, closer_end)) = closer else {
                index = opener_end;
                continue;
            };
            out.extend(chars[copied..index].iter());
            let content: String = chars[opener_end..closer_start].iter().collect();
            out.push_str(&if run_len == 2 {
                (self.theme.bold)(&content)
            } else {
                (self.theme.italic)(&content)
            });
            copied = closer_end;
            index = closer_end;
        }
        out.extend(chars[copied..].iter());
        out
    }

    fn render_inline_text_with_latex<'r>(
        &self,
        raw: &'r str,
        apply: &dyn Fn(&str) -> String,
        result: &mut String,
    ) -> Option<&'r str> {
        let emit_plain = |segment: &str, result: &mut String| {
            if segment.is_empty() {
                return;
            }
            // Emphasis is detected on the raw source so backslash-escaped
            // delimiters stay literal; escape resolution then runs on the
            // styled text (the theme output contains no backslashes).
            let emphasized = self.render_cjk_emphasis_text(segment);
            let text = if self.options.preserve_backslash_escapes {
                re_escape_backslashes(&emphasized)
            } else {
                resolve_backslash_escapes(&emphasized)
            };
            result.push_str(&apply(&text));
        };

        let mut position = 0;
        let mut plain_start = 0;
        while position < raw.len() {
            match tokenize_inline_latex(&raw[position..]) {
                Some(token) => {
                    emit_plain(&raw[plain_start..position], result);
                    if token.pending {
                        return Some(&raw[position..]);
                    }
                    let rendered =
                        render_latex(token.text, false).unwrap_or_else(|| token.raw.to_string());
                    result.push_str(&apply(&rendered));
                    position += token.raw.len();
                    plain_start = position;
                }
                None => {
                    // marked's lexer order: the latex extension fails at the
                    // backslash, then the escape tokenizer consumes `\X`
                    // (backslash + ASCII punctuation) as one unit — the
                    // escaped character is never a tokenizer position.
                    let rest = &raw[position..];
                    let advance = if rest.starts_with('\\') {
                        match rest.chars().nth(1) {
                            Some(next) if next.is_ascii_punctuation() => 2,
                            _ => 1,
                        }
                    } else {
                        rest.chars().next().map_or(1, char::len_utf8)
                    };
                    position += advance;
                }
            }
        }
        emit_plain(&raw[plain_start..], result);
        None
    }

    /// `getOrderedListMarker` (markdown.ts:591-594).
    fn get_ordered_list_marker(raw: &str) -> Option<String> {
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < 3 && bytes.get(i) == Some(&b' ') {
            i += 1;
        }
        let mut digits = 0;
        while digits < 9 && bytes.get(i + digits).is_some_and(u8::is_ascii_digit) {
            digits += 1;
        }
        if digits == 0 {
            return None;
        }
        let delim = bytes.get(i + digits);
        if !matches!(delim, Some(b'.') | Some(b')')) {
            return None;
        }
        let after = bytes.get(i + digits + 1);
        if !matches!(after, Some(b' ') | Some(b'\t')) {
            return None;
        }
        Some(format!("{} ", &raw[i..i + digits + 1]))
    }

    /// `getUnorderedListMarker` (markdown.ts:596-599).
    fn get_unordered_list_marker(raw: &str) -> Option<String> {
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < 3 && bytes.get(i) == Some(&b' ') {
            i += 1;
        }
        let bullet = bytes.get(i)?;
        if !matches!(bullet, b'-' | b'+' | b'*') {
            return None;
        }
        let next = bytes.get(i + 1);
        let ends_line = match next {
            Some(b' ') | Some(b'\t') => true,
            None => true,
            Some(b'\r') => bytes.get(i + 2) == Some(&b'\n'),
            Some(b'\n') => true,
            _ => false,
        };
        if ends_line {
            Some(format!("{} ", *bullet as char))
        } else {
            None
        }
    }

    /// Strip the list marker (` {0,3}([-+*]|\d{1,9}[.)])[ \t]+`) from an
    /// item's raw text (marked's `list` tokenizer task check).
    fn strip_list_marker(raw: &str) -> &str {
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < 3 && bytes.get(i) == Some(&b' ') {
            i += 1;
        }
        let after_marker = match bytes.get(i) {
            Some(b'-') | Some(b'+') | Some(b'*') => i + 1,
            Some(b'0'..=b'9') => {
                let mut digits = i;
                while digits < i + 9 && bytes.get(digits).is_some_and(u8::is_ascii_digit) {
                    digits += 1;
                }
                if matches!(bytes.get(digits), Some(b'.') | Some(b')')) {
                    digits + 1
                } else {
                    return raw;
                }
            }
            _ => return raw,
        };
        let mut j = after_marker;
        while matches!(bytes.get(j), Some(b' ') | Some(b'\t')) {
            j += 1;
        }
        &raw[j..]
    }

    /// marked's `listIsTask` (`/^\[[ xX]\] +\S/`) applied to the item text.
    fn is_task_item(raw: &str) -> bool {
        let rest = Self::strip_list_marker(raw);
        let bytes = rest.as_bytes();
        if bytes.len() < 4
            || bytes[0] != b'['
            || !matches!(bytes[1], b' ' | b'x' | b'X')
            || bytes[2] != b']'
            || bytes[3] != b' '
        {
            return false;
        }
        rest[4..].chars().next().is_some_and(is_js_non_whitespace)
    }

    /// Render a paragraph whose raw source contains display-LaTeX blocks
    /// (`$$...$$` / `\[...\]` at line starts, markdown.ts:101-144 + 505-517).
    /// Splits the paragraph into plain and display segments — the equivalent
    /// of marked's block tokenizer + `startBlock` paragraph truncation — and
    /// renders them with the upstream block spacing rules: each non-last
    /// segment gets a blank line after it; the last one follows the spacing
    /// rule of its own block type (paragraph skips `list`/`space`,
    /// latexBlock only skips `space`, markdown.ts:495-498 + 514-516).
    /// Returns `None` when the paragraph contains no display LaTeX.
    fn render_paragraph_with_latex(
        &self,
        token: Node<'_>,
        source: &str,
        index: &LineIndex,
        width: usize,
        next_token_type: Option<TokenType>,
        style_context: &InlineStyleContext<'_>,
    ) -> Option<Vec<String>> {
        let raw = node_raw(source, index, token.data.borrow().sourcepos);
        let segments = split_latex_blocks(raw);
        if !segments
            .iter()
            .any(|segment| matches!(segment, LatexParagraphSegment::Latex { .. }))
        {
            return None;
        }

        let paragraph_start = node_start_offset(source, index, token);
        let segment_count = segments.len();
        let mut lines: Vec<String> = Vec::new();
        for (position, segment) in segments.iter().enumerate() {
            let is_latex = match segment {
                LatexParagraphSegment::Plain { start, end } => {
                    let text = self.render_inline_tokens_in_range(
                        token,
                        source,
                        index,
                        style_context,
                        Some((paragraph_start + start, paragraph_start + end)),
                    );
                    lines.push(text);
                    false
                }
                LatexParagraphSegment::Latex {
                    start,
                    end,
                    token: latex,
                } => {
                    // markdown.ts:507-510: pending or unsupported math falls
                    // back to the raw source (delimiters included).
                    let rendered = if latex.pending {
                        trim_js(&raw[*start..*end]).to_string()
                    } else {
                        render_latex(latex.text, true)
                            .unwrap_or_else(|| trim_js(&raw[*start..*end]).to_string())
                    };
                    let rendered = if rendered.split('\n').any(|line| visible_width(line) > width) {
                        trim_js(&raw[*start..*end]).to_string()
                    } else {
                        rendered
                    };
                    for line in rendered.split('\n') {
                        lines.push(self.apply_block_text_style(line, style_context));
                    }
                    true
                }
            };

            if position + 1 < segment_count {
                lines.push(String::new());
            } else {
                let spaced = match next_token_type {
                    None => false,
                    Some(TokenType::Space) => false,
                    Some(TokenType::List) => is_latex,
                    Some(TokenType::Other) => true,
                };
                if spaced {
                    lines.push(String::new());
                }
            }
        }
        Some(lines)
    }

    /// `renderToken` (markdown.ts:327-490).
    /// The token lines of a code block (the `code` branch of `render_token`,
    /// markdown.ts @ 0f21a3319): the opening fence, the indented highlighted
    /// lines, the closing fence and the spacing line. V110-06: when the
    /// streaming highlighter serves the block, the complete highlighted lines
    /// stay shared with it ([`CodeBlockLines::Shared`]) so the active block's
    /// line cache can compare against them without a per-line copy; every
    /// other path materializes the token lines ([`CodeBlockLines::Owned`]).
    fn code_block_lines(
        &self,
        token: &Node<'_>,
        source: &str,
        index: &LineIndex,
        next_token_type: Option<TokenType>,
    ) -> CodeBlockLines {
        let NodeValue::CodeBlock(code_block) = &token.data.borrow().value else {
            unreachable!("code_block_lines on a non-code block");
        };
        let indent = self
            .theme
            .code_block_indent
            .clone()
            .unwrap_or_else(|| "  ".to_string());
        let lang = if code_block.fenced {
            normalize_info(&code_block.info)
        } else {
            String::new()
        };
        let top = (self.theme.code_block_border)(&format!("```{lang}"));
        let code_text = if code_block.fenced {
            code_block
                .literal
                .strip_suffix('\n')
                .unwrap_or(&code_block.literal)
                .to_string()
        } else {
            remove_code_indent(node_slice(source, index, token.data.borrow().sourcepos))
        };
        let spacing = matches!(next_token_type, Some(t) if t != TokenType::Space);
        let closed = code_block.closed;
        // The code the streaming highlighter would see (the fenced literal
        // or the de-indented text); the whole-block paths use `code_text`.
        let streaming_code = if code_block.fenced {
            code_block.literal.as_str()
        } else {
            code_text.as_str()
        };
        // A trailing newline the owner trimmed off (`text.trim()`, reported
        // through `set_source_trailing_newline_trimmed`) completes the last
        // line of the last block in the message on every highlight path, so
        // the flag is decided here with the same predicate
        // `highlight_streaming` applies (it reads the flag back): a literal
        // that already ends with `\n` needs no addition, and an empty
        // literal has no content line at all.
        let trimmed_newline = self
            .block_highlight_state
            .borrow()
            .as_ref()
            .is_some_and(|slot| slot.is_last_block)
            && self.source_trailing_newline_trimmed.get()
            && !streaming_code.is_empty()
            && !streaming_code.ends_with('\n');
        self.block_code_trimmed_newline.set(trimmed_newline);
        // The highlighter returns the open line as its last element unless
        // the literal ends with `\n` (then every line is complete); the
        // empty literal keeps its one empty line. A closed block reports no
        // final lines: like the streaming highlighter (V110-05), the line
        // cache only lives while the block can grow.
        let open_line = usize::from(
            !code_block.literal.ends_with('\n') && !self.block_code_trimmed_newline.get(),
        );
        let final_lines = |line_count: usize| line_count.saturating_sub(open_line);
        let bottom = (self.theme.code_block_border)("```");
        if let Some(highlight_code) = &self.theme.highlight_code {
            let lang_opt = if lang.is_empty() {
                None
            } else {
                Some(lang.as_str())
            };
            // V110-05 R3.1: the active (last, still open) code block goes
            // through the streaming highlighter first; every other code
            // block keeps the V19-04 whole-block path. The highlighter sees
            // the fenced literal with its trailing newline, so the last line
            // is committed in the frame it completes (one parse per line
            // instead of open + closed); its result already matches
            // `highlight_code(code_text)`.
            if let Some(streaming) =
                self.highlight_streaming(token, source, index, streaming_code, lang_opt)
            {
                let committed_len = streaming.committed.len();
                return CodeBlockLines::Shared(CodeBlockShared {
                    top,
                    indent,
                    committed: streaming.committed,
                    open: streaming.open,
                    bottom,
                    spacing,
                    final_lines: 1 + committed_len,
                });
            }
            // Reuse the block's highlighted code across resizes and spacing
            // changes (upstream `blockHighlightedCode`, markdown.ts @
            // 0f21a3319). The block cache lives for one theme/grammar
            // generation; `invalidate()` clears it.
            let key = HighlightKey {
                language: lang_opt.map(str::to_string),
                code: code_text.clone(),
            };
            let mut highlighted = self.block_highlighted_code.borrow_mut();
            let highlighted_lines = if let Some(cache) = highlighted.as_mut() {
                if let Some(cached) = cache.get(&key) {
                    Arc::clone(cached)
                } else {
                    let lines: Arc<[String]> = highlight_code(&code_text, lang_opt).into();
                    cache.insert(key, Arc::clone(&lines));
                    lines
                }
            } else {
                highlight_code(&code_text, lang_opt).into()
            };
            let mut lines = Vec::with_capacity(highlighted_lines.len() + 3);
            lines.push(top);
            for highlighted_line in highlighted_lines.iter() {
                lines.push(format!("{indent}{highlighted_line}"));
            }
            lines.push(bottom);
            if spacing {
                lines.push(String::new());
            }
            // Final lines: the fence and the complete highlighted lines —
            // not the open line, the closing fence or the spacing line.
            let final_count =
                (!closed).then(|| final_lines(lines.len().saturating_sub(1 + spacing as usize)));
            return CodeBlockLines::Owned(lines, final_count);
        }
        let mut lines = Vec::new();
        lines.push(top);
        for code_line in code_text.split('\n') {
            lines.push(format!("{indent}{}", (self.theme.code_block)(code_line)));
        }
        lines.push(bottom);
        if spacing {
            lines.push(String::new());
        }
        let final_count =
            (!closed).then(|| final_lines(lines.len().saturating_sub(1 + spacing as usize)));
        CodeBlockLines::Owned(lines, final_count)
    }

    fn render_token(
        &self,
        block: &Block<'_>,
        source: &str,
        index: &LineIndex,
        width: usize,
        next_token_type: Option<TokenType>,
        style_context: &InlineStyleContext<'_>,
    ) -> Vec<String> {
        let Block::Node(token) = block else {
            // "space": blank lines in markdown
            return vec![String::new()];
        };

        let mut lines: Vec<String> = Vec::new();

        // Upstream checks `nextTokenType && nextTokenType !== ...`: no
        // spacing when there is no next token at all.
        let spacing_after = |token_type: Option<TokenType>| -> bool {
            matches!(token_type, Some(t) if t != TokenType::Space)
        };

        let value = &token.data.borrow().value;
        match value {
            NodeValue::Heading(heading) => {
                let heading_level = heading.level;
                let heading_prefix = format!("{} ", "#".repeat(heading_level as usize));

                // Heading-specific style context so inline tokens restore
                // heading styling after their own ANSI resets.
                let theme = &self.theme;
                let heading_style_fn: Box<dyn Fn(&str) -> String> = if heading_level == 1 {
                    Box::new(move |text: &str| {
                        (theme.heading)(&(theme.bold)(&(theme.underline)(text)))
                    })
                } else {
                    Box::new(move |text: &str| (theme.heading)(&(theme.bold)(text)))
                };
                let heading_style_prefix = self.get_style_prefix(&heading_style_fn);
                let heading_style_context = InlineStyleContext {
                    apply_text: &heading_style_fn,
                    style_prefix: &heading_style_prefix,
                    wrap_style_prefix: "",
                    restore_style_prefix_on_list: false,
                };

                let heading_text =
                    self.render_inline_tokens(token, source, index, &heading_style_context);
                let styled_heading = if heading_level >= 3 {
                    heading_style_fn(&heading_prefix) + &heading_text
                } else {
                    heading_text
                };
                lines.push(styled_heading);
                if spacing_after(next_token_type) {
                    lines.push(String::new());
                }
            }
            NodeValue::Paragraph => {
                if self.options.render_latex
                    && let Some(latex_lines) = self.render_paragraph_with_latex(
                        token,
                        source,
                        index,
                        width,
                        next_token_type,
                        style_context,
                    )
                {
                    return latex_lines;
                }
                let paragraph_text = self.render_inline_tokens(token, source, index, style_context);
                lines.push(paragraph_text);
                // Don't add spacing if next token is space or list, or if
                // there is no next token at all.
                if matches!(next_token_type, Some(t) if t != TokenType::Space && t != TokenType::List)
                {
                    lines.push(String::new());
                }
            }
            NodeValue::CodeBlock(_) => {
                let code = self.code_block_lines(token, source, index, next_token_type);
                let final_lines = code.final_lines();
                lines.extend(code.into_token_lines());
                // V110-06 R3.2: everything before the open line is final.
                // A closed block reports no final lines and keeps no cache:
                // like the streaming highlighter (V110-05), the line cache
                // only lives while the block can still grow.
                self.block_final_token_lines.set(final_lines);
            }
            NodeValue::List(_) => {
                lines.extend(self.render_list(token, source, index, 0, width, style_context));
            }
            NodeValue::Table(_) => {
                lines.extend(self.render_table(
                    token,
                    source,
                    index,
                    width,
                    next_token_type,
                    style_context,
                ));
            }
            NodeValue::BlockQuote => {
                let theme = &self.theme;
                let quote_style: Box<dyn Fn(&str) -> String> =
                    Box::new(move |text: &str| (theme.quote)(&(theme.italic)(text)));
                let quote_style_prefix = self.get_style_prefix(&quote_style);
                let apply_quote_style = |line: &str| -> String {
                    if quote_style_prefix.is_empty() {
                        return quote_style(line);
                    }
                    let reapplied =
                        line.replace("\x1b[0m", &format!("\x1b[0m{quote_style_prefix}"));
                    quote_style(&reapplied)
                };

                // Subtract the border "│ " (2 chars).
                let quote_content_width = width.saturating_sub(2).max(1);

                // Blockquotes contain block-level tokens; render children
                // with renderToken(). Default message style does not apply
                // inside blockquotes.
                let quote_style_context = InlineStyleContext {
                    apply_text: &|text: &str| text.to_string(),
                    style_prefix: &quote_style_prefix,
                    wrap_style_prefix: &quote_style_prefix,
                    restore_style_prefix_on_list: true,
                };
                let source_start = node_start_offset(source, index, token);
                let source_end = node_end_offset(source, index, token);
                let quote_blocks = synthesize_blocks(
                    token.children().collect(),
                    source,
                    index,
                    source_start,
                    source_end,
                );
                if width < 3 {
                    for (position, quote_block) in quote_blocks.iter().enumerate() {
                        let next_quote_type = quote_blocks
                            .get(position + 1)
                            .map(Block::token_type)
                            .or(next_token_type)
                            .unwrap_or(TokenType::Other);
                        lines.extend(self.render_token(
                            quote_block,
                            source,
                            index,
                            width,
                            Some(next_quote_type),
                            style_context,
                        ));
                    }
                    if spacing_after(next_token_type) {
                        lines.push(String::new());
                    }
                    while lines.last().is_some_and(|line| line.is_empty()) {
                        lines.pop();
                    }
                    return lines;
                }
                let mut rendered_quote_lines: Vec<String> = Vec::new();
                for (position, quote_block) in quote_blocks.iter().enumerate() {
                    let next_quote_type = quote_blocks
                        .get(position + 1)
                        .map(Block::token_type)
                        .or(next_token_type)
                        .unwrap_or(TokenType::Other);
                    rendered_quote_lines.extend(self.render_token(
                        quote_block,
                        source,
                        index,
                        quote_content_width,
                        Some(next_quote_type),
                        &quote_style_context,
                    ));
                }

                // Avoid an extra empty quote line before the outer spacing.
                while rendered_quote_lines
                    .last()
                    .is_some_and(|line| line.is_empty())
                {
                    rendered_quote_lines.pop();
                }

                for quote_line in rendered_quote_lines {
                    let styled_line = apply_quote_style(&quote_line);
                    for wrapped_line in wrap_text_with_ansi(&styled_line, quote_content_width) {
                        lines.push((self.theme.quote_border)("│ ") + &wrapped_line);
                    }
                }
                if spacing_after(next_token_type) {
                    lines.push(String::new());
                }
            }
            NodeValue::ThematicBreak => {
                lines.push((self.theme.hr)(&"─".repeat(width.min(80))));
                if spacing_after(next_token_type) {
                    lines.push(String::new());
                }
            }
            NodeValue::HtmlBlock(html) => {
                let without_comments = strip_html_comments(&html.literal);
                if !without_comments.trim().is_empty() {
                    lines.push(self.apply_block_text_style(without_comments.trim(), style_context));
                }
            }
            _ => {
                // Any other block types render as nothing (upstream default
                // case only renders tokens with a string `text`).
            }
        }

        lines
    }

    /// `renderList` (markdown.ts:604-654).
    fn render_list<'a>(
        &self,
        token: Node<'a>,
        source: &str,
        index: &LineIndex,
        depth: usize,
        width: usize,
        style_context: &InlineStyleContext<'_>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let indent = "    ".repeat(depth);
        let list = match &token.data.borrow().value {
            NodeValue::List(list) => *list,
            _ => return lines,
        };
        let start_number = list.start;
        let ordered = list.list_type == comrak::nodes::ListType::Ordered;
        let items: Vec<Node<'_>> = token.children().collect();

        for (position, item) in items.iter().enumerate() {
            let is_last_item = position == items.len() - 1;
            let item_raw = node_slice(source, index, item.data.borrow().sourcepos);

            let bullet = if ordered {
                if self.options.preserve_ordered_list_markers {
                    Self::get_ordered_list_marker(item_raw)
                        .unwrap_or_else(|| format!("{}. ", start_number + position))
                } else {
                    format!("{}. ", start_number + position)
                }
            } else if self.options.preserve_ordered_list_markers {
                Self::get_unordered_list_marker(item_raw).unwrap_or_else(|| "- ".to_string())
            } else {
                "- ".to_string()
            };

            // Task markers: comrak's `tasklist` extension emits a TaskItem
            // node; marked only treats the item as a task when its text
            // matches `/^\[[ xX]\] +\S/` (a checkbox with content after it).
            let item_value = &item.data.borrow().value;
            let is_task_node = matches!(item_value, NodeValue::TaskItem(_));
            let is_real_task = is_task_node && Self::is_task_item(item_raw);
            let task_marker = if is_real_task {
                let checked = matches!(
                    item_value,
                    NodeValue::TaskItem(task) if task.symbol.is_some()
                );
                if checked { "[x] " } else { "[ ] " }.to_string()
            } else {
                String::new()
            };

            let marker = bullet + &task_marker;
            let list_style_prefix = if style_context.restore_style_prefix_on_list {
                style_context.style_prefix
            } else {
                ""
            };
            let first_prefix = format!(
                "{indent}{}{list_style_prefix}",
                (self.theme.list_bullet)(&marker)
            );
            let continuation_prefix = format!("{indent}{}", " ".repeat(visible_width(&marker)));
            let item_width = width.saturating_sub(visible_width(&first_prefix)).max(1);
            let mut rendered_any_line = false;

            // A non-task TaskItem keeps its checkbox as plain text content
            // (marked: `- [ ]` alone renders the checkbox as item text).
            let checkbox_text = if is_task_node && !is_real_task {
                let rest = Self::strip_list_marker(item_raw);
                if rest.starts_with('[') {
                    &rest[..rest.len().min(3)]
                } else {
                    ""
                }
            } else {
                ""
            };
            if !checkbox_text.is_empty() {
                lines.push(format!("{first_prefix}{checkbox_text}"));
                rendered_any_line = true;
            }

            let item_start = node_start_offset(source, index, item);
            let item_end = node_end_offset(source, index, item);
            let item_blocks = synthesize_blocks(
                item.children().collect(),
                source,
                index,
                item_start,
                item_end,
            );
            for item_block in &item_blocks {
                match item_block {
                    Block::Space => {
                        let line_prefix = if rendered_any_line {
                            &continuation_prefix
                        } else {
                            &first_prefix
                        };
                        lines.push(line_prefix.to_string());
                        rendered_any_line = true;
                    }
                    Block::Node(nested) => {
                        if matches!(nested.data.borrow().value, NodeValue::List(_)) {
                            lines.extend(self.render_list(
                                nested,
                                source,
                                index,
                                depth + 1,
                                width,
                                style_context,
                            ));
                            rendered_any_line = true;
                            continue;
                        }

                        let item_lines = self.render_token(
                            item_block,
                            source,
                            index,
                            item_width,
                            None,
                            style_context,
                        );
                        for item_line in item_lines {
                            for wrapped_line in wrap_text_with_ansi(&item_line, item_width) {
                                let line_prefix = if rendered_any_line {
                                    &continuation_prefix
                                } else {
                                    &first_prefix
                                };
                                lines.push(format!("{line_prefix}{wrapped_line}"));
                                rendered_any_line = true;
                            }
                        }
                    }
                }
            }

            if !rendered_any_line {
                lines.push(first_prefix);
            }

            if !list.tight && !is_last_item {
                lines.push(String::new());
            }
        }

        lines
    }

    /// `getLongestWordWidth` (markdown.ts:659-669).
    fn get_longest_word_width(text: &str, max_width: Option<usize>) -> usize {
        let mut longest = 0;
        for word in text.split_whitespace() {
            if !word.is_empty() {
                longest = longest.max(visible_width(word));
            }
        }
        match max_width {
            Some(max_width) => longest.min(max_width),
            None => longest,
        }
    }

    /// `renderTable` (markdown.ts:685-857).
    fn render_table<'a>(
        &self,
        token: Node<'a>,
        source: &str,
        index: &LineIndex,
        available_width: usize,
        next_token_type: Option<TokenType>,
        style_context: &InlineStyleContext<'_>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let rows: Vec<Node<'_>> = token.children().collect();
        let header_row = rows.first().copied();
        let Some(header_row) = header_row else {
            return lines;
        };
        let header_cells: Vec<Node<'_>> = header_row.children().collect();
        let num_cols = header_cells.len();
        if num_cols == 0 {
            return lines;
        }
        let data_rows: Vec<Node<'_>> = rows
            .iter()
            .skip(1)
            .copied()
            .filter(|row| !matches!(row.data.borrow().value, NodeValue::TableRow(true)))
            .collect();

        // Border overhead: "│ " + (n-1) * " │ " + " │" = 3n + 1.
        let border_overhead = 3 * num_cols + 1;
        let available_for_cells = available_width as i64 - border_overhead as i64;
        if available_for_cells < num_cols as i64 {
            // Too narrow to render a stable table: fall back to raw markdown.
            let raw = node_raw(source, index, token.data.borrow().sourcepos);
            let mut fallback_lines = wrap_text_with_ansi(raw, available_width);
            if matches!(next_token_type, Some(t) if t != TokenType::Space) {
                fallback_lines.push(String::new());
            }
            return fallback_lines;
        }

        let max_unbroken_word_width = 30;

        // Natural column widths (what each column needs without constraints).
        let mut natural_widths: Vec<i64> = vec![0; num_cols];
        let mut min_word_widths: Vec<i64> = vec![1; num_cols];
        for (i, cell) in header_cells.iter().enumerate() {
            let header_text = self.render_inline_tokens(cell, source, index, style_context);
            natural_widths[i] = visible_width(&header_text) as i64;
            min_word_widths[i] =
                Self::get_longest_word_width(&header_text, Some(max_unbroken_word_width)).max(1)
                    as i64;
        }
        for row in &data_rows {
            for (i, cell) in row.children().enumerate() {
                if i >= num_cols {
                    break;
                }
                let cell_text = self.render_inline_tokens(cell, source, index, style_context);
                natural_widths[i] = natural_widths[i].max(visible_width(&cell_text) as i64);
                min_word_widths[i] = min_word_widths[i].max(Self::get_longest_word_width(
                    &cell_text,
                    Some(max_unbroken_word_width),
                ) as i64);
            }
        }

        let mut min_column_widths = min_word_widths.clone();
        let mut min_cells_width: i64 = min_column_widths.iter().sum();

        if min_cells_width > available_for_cells {
            min_column_widths = vec![1; num_cols];
            let remaining = available_for_cells - num_cols as i64;

            if remaining > 0 {
                let total_weight: i64 = min_word_widths.iter().map(|w| (*w - 1).max(0)).sum();
                let growth: Vec<i64> = min_word_widths
                    .iter()
                    .map(|width| {
                        let weight = (*width - 1).max(0);
                        if total_weight > 0 {
                            (weight * remaining) / total_weight
                        } else {
                            0
                        }
                    })
                    .collect();

                for (column, growth) in min_column_widths.iter_mut().zip(&growth) {
                    *column += growth;
                }

                let allocated: i64 = growth.iter().sum();
                let mut leftover = remaining - allocated;
                for column in min_column_widths.iter_mut() {
                    if leftover <= 0 {
                        break;
                    }
                    *column += 1;
                    leftover -= 1;
                }
            }

            min_cells_width = min_column_widths.iter().sum();
        }

        // Column widths that fit within the available width.
        let total_natural_width: i64 = natural_widths.iter().sum::<i64>() + border_overhead as i64;
        let mut column_widths: Vec<i64>;

        if total_natural_width <= available_width as i64 {
            // Everything fits naturally.
            column_widths = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| (*width).max(min_column_widths[index]))
                .collect();
        } else {
            // Shrink columns to fit.
            let total_grow_potential: i64 = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| (*width - min_column_widths[index]).max(0))
                .sum();
            let extra_width = (available_for_cells - min_cells_width).max(0);
            column_widths = min_column_widths
                .iter()
                .enumerate()
                .map(|(index, min_width)| {
                    let natural_width = natural_widths[index];
                    let min_width_delta = (natural_width - min_width).max(0);
                    let mut grow = 0;
                    if total_grow_potential > 0 {
                        grow = (min_width_delta * extra_width) / total_grow_potential;
                    }
                    min_width + grow
                })
                .collect();

            // Adjust for rounding errors — distribute remaining space.
            let allocated: i64 = column_widths.iter().sum();
            let mut remaining = available_for_cells - allocated;
            while remaining > 0 {
                let mut grew = false;
                for i in 0..num_cols {
                    if remaining <= 0 {
                        break;
                    }
                    if column_widths[i] < natural_widths[i] {
                        column_widths[i] += 1;
                        remaining -= 1;
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
        }

        // Top border.
        let top_border_cells: Vec<String> = column_widths
            .iter()
            .map(|w| "─".repeat(*w as usize))
            .collect();
        lines.push(format!("┌─{}─┐", top_border_cells.join("─┬─")));

        // Header with wrapping.
        let header_cell_lines: Vec<Vec<String>> = header_cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let text = self.render_inline_tokens(cell, source, index, style_context);
                Self::wrap_cell_text(
                    &text,
                    column_widths[i] as usize,
                    style_context.wrap_style_prefix,
                )
            })
            .collect();
        let header_line_count = header_cell_lines.iter().map(Vec::len).max().unwrap_or(0);

        for line_index in 0..header_line_count {
            let row_parts: Vec<String> = header_cell_lines
                .iter()
                .enumerate()
                .map(|(col_index, cell_lines)| {
                    let text = cell_lines.get(line_index).cloned().unwrap_or_default();
                    let padded = format!(
                        "{text}{}",
                        " ".repeat(
                            (column_widths[col_index] as usize)
                                .saturating_sub(visible_width(&text))
                        )
                    );
                    (self.theme.bold)(&padded)
                })
                .collect();
            lines.push(format!("│ {} │", row_parts.join(" │ ")));
        }

        // Separator.
        let separator_cells: Vec<String> = column_widths
            .iter()
            .map(|w| "─".repeat(*w as usize))
            .collect();
        lines.push(format!("├─{}─┤", separator_cells.join("─┼─")));

        // Rows with wrapping.
        for (row_index, row) in data_rows.iter().enumerate() {
            let row_cell_lines: Vec<Vec<String>> = row
                .children()
                .enumerate()
                .filter(|(i, _)| *i < num_cols)
                .map(|(i, cell)| {
                    let text = self.render_inline_tokens(cell, source, index, style_context);
                    Self::wrap_cell_text(
                        &text,
                        column_widths[i] as usize,
                        style_context.wrap_style_prefix,
                    )
                })
                .collect();
            let row_line_count = row_cell_lines.iter().map(Vec::len).max().unwrap_or(0);

            for line_index in 0..row_line_count {
                let row_parts: Vec<String> = row_cell_lines
                    .iter()
                    .enumerate()
                    .map(|(col_index, cell_lines)| {
                        let text = cell_lines.get(line_index).cloned().unwrap_or_default();
                        format!(
                            "{text}{}",
                            " ".repeat(
                                (column_widths[col_index] as usize)
                                    .saturating_sub(visible_width(&text))
                            )
                        )
                    })
                    .collect();
                lines.push(format!("│ {} │", row_parts.join(" │ ")));
            }

            if row_index < data_rows.len() - 1 {
                lines.push(format!("├─{}─┤", separator_cells.join("─┼─")));
            }
        }

        // Bottom border.
        let bottom_border_cells: Vec<String> = column_widths
            .iter()
            .map(|w| "─".repeat(*w as usize))
            .collect();
        lines.push(format!("└─{}─┘", bottom_border_cells.join("─┴─")));

        if matches!(next_token_type, Some(t) if t != TokenType::Space) {
            lines.push(String::new());
        }
        lines
    }

    /// `wrapCellText` (markdown.ts:826-836 @ 9841914, 8f2ae3fad): after
    /// each NON-final wrapped fragment, emit the exact style reset
    /// `\x1b[22;23;24;25;27;28;29;39m` so link/code styles opened inside
    /// the cell cannot leak into the borders and neighbor cells, then
    /// restore the surrounding style prefix (byte-exact sequence — order
    /// and semicolons are part of the contract).
    fn wrap_cell_text(text: &str, max_width: usize, style_prefix: &str) -> Vec<String> {
        let lines = wrap_text_with_ansi(text, max_width.max(1));
        let last_index = lines.len().saturating_sub(1);
        lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                if index < last_index {
                    format!("{line}\x1b[22;23;24;25;27;28;29;39m{style_prefix}")
                } else {
                    format!("{line}{style_prefix}")
                }
            })
            .collect()
    }
}

impl Component for Markdown {
    fn render(&self, width: usize) -> Vec<String> {
        // V110-06 R3.3.1: the frozen public boundary materializes the
        // shared line set once (counted separately from the internal path).
        let lines = self.render_shared(width);
        #[cfg(test)]
        BOUNDARY_LINE_BYTES.with(|total| {
            total.set(total.get() + lines.iter().map(|line| line.len()).sum::<usize>())
        });
        lines.to_vec()
    }

    fn invalidate(&mut self) {
        *self.cache.get_mut() = None;
        self.previous_blocks.get_mut().clear();
        self.previous_blocks_render_latex.set(None);
        *self.block_highlighted_code.get_mut() = None;
        // V110-05: the streaming state belongs to the dropped generation.
        *self.streaming_highlight.get_mut() = None;
        // V110-06: so does the active block's line cache.
        *self.wrapped_prefix.get_mut() = None;
        *self.default_style_prefix.get_mut() = None;
        self.bump_revision();
    }

    fn cache_revision(&self) -> Option<u64> {
        // V19-04 FR-E: the transform context is trusted only when the caller
        // supplied a revision source (the built-in Mermaid transformer does;
        // opaque extension transformers do not).
        let external = match (&self.options.transform, &self.options.transform_revision) {
            (None, _) => 0,
            (Some(_), Some(revision)) => revision(),
            (Some(_), None) => return None,
        };
        if self.last_external_revision.get() != external {
            self.last_external_revision.set(external);
            self.bump_revision();
        }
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
    //! Ports of `test/markdown.test.ts` @ pi 0.82.1 (2efa728). The upstream
    //! suite's three TUI-integration cases (xterm headless cell-style checks)
    //! are ported as output-level assertions where possible; the rest are
    //! asserted against the component's own render output.

    use super::*;
    use crate::terminal_image::{TerminalCapabilities, reset_capabilities_cache, set_capabilities};

    fn reset_block_render_count() {
        BLOCK_RENDER_COUNT.with(|count| count.set(0));
    }

    fn block_render_count() -> usize {
        BLOCK_RENDER_COUNT.with(|count| count.get())
    }

    /// V15-13 FR-L1 R3 (rpi#53): the [`LineIndex`] table must produce
    /// byte-identical offsets to the pre-fix scan ([`byte_offset_of_scan`])
    /// on a randomized document corpus — the equivalence oracle that makes
    /// the table swap output-preserving. Documents cover CJK (multi-byte
    /// columns), blank lines, trailing/absent final newlines, and the empty
    /// string; probes cover every line (including 0 and past-the-end) and
    /// columns 0/1/mid/way-past-the-end. The build-length assertion pins the
    /// single-pass shape (one entry per `split_inclusive` part).
    #[test]
    fn line_index_byte_offset_matches_scan_reference() {
        // Deterministic xorshift — no `rand` dependency (coding-standards
        // appendix A).
        fn next(seed: &mut u64) -> u64 {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed
        }

        let mut corpus: Vec<String> = [
            "",
            "\n",
            "a",
            "a\n",
            "a\nb",
            "a\nb\n",
            "\n\n\n",
            "hello world\nsecond line\n\nfourth",
            "中文短行\nenglish mixed 中文\n\n末尾无换行",
            "line with trailing spaces   \n\ttab line\n> quote\n",
            "```\ncode\n```\n",
            "日\u{00a0}本\u{3000}語\nmixed width 字\n",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Random documents: 1-40 lines of random lengths/mixes.
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..64 {
            let line_count = (next(&mut seed) % 40) as usize + 1;
            let mut doc = String::new();
            for _ in 0..line_count {
                let kind = next(&mut seed) % 4;
                let len = (next(&mut seed) % 30) as usize;
                match kind {
                    0 => doc.push_str(&"x".repeat(len)),
                    1 => doc.push_str(&"中".repeat(len)),
                    2 => doc.push_str(&"字a混".repeat(len)),
                    _ => {
                        // Occasionally blank or whitespace-only lines.
                        if next(&mut seed).is_multiple_of(2) {
                            doc.push_str(&" \t ".repeat(len % 3));
                        }
                    }
                }
                doc.push('\n');
            }
            if next(&mut seed).is_multiple_of(2) {
                doc.pop(); // drop the trailing newline half the time
            }
            corpus.push(doc);
        }

        for doc in &corpus {
            let index = LineIndex::build(doc);
            // Single-pass length assertion: one entry per split part.
            assert_eq!(
                index.line_starts.len(),
                doc.split_inclusive('\n').count(),
                "line-count mismatch for {doc:?}"
            );
            let max_line = doc.split_inclusive('\n').count() + 2;
            for line in 0..=max_line {
                for &column in &[0usize, 1, 2, 7, 100, 1 << 20] {
                    assert_eq!(
                        index.byte_offset_of(line, column),
                        byte_offset_of_scan(doc, line, column),
                        "mismatch at line={line} column={column} for {doc:?}"
                    );
                }
            }
        }
    }

    /// #11159: an unclosed `$$` must not swallow the table that follows it.
    #[test]
    fn unclosed_display_math_does_not_swallow_tables() {
        let table = ["| A | B |", "|---|---|", "| 1 | 2 |"];
        let rendered = [
            "┌───┬───┐",
            "│ A │ B │",
            "├───┼───┤",
            "│ 1 │ 2 │",
            "└───┴───┘",
        ];
        let render = |lines: &[&str]| -> Vec<String> {
            md(&lines.join("\n"))
                .render(80)
                .into_iter()
                .map(|line| strip_ansi(&line).trim_end().to_string())
                .collect()
        };

        let mut source = vec!["Intro", "", "$$", ""];
        source.extend(table);
        source.extend(["", "After"]);
        let mut expected = vec!["Intro", "", "$$", ""];
        expected.extend(rendered);
        expected.extend(["", "After"]);
        assert_eq!(render(&source), expected);

        let mut source = vec!["$$", "x = 1", ""];
        source.extend(table);
        let mut expected = vec!["$$", "x = 1", ""];
        expected.extend(rendered);
        assert_eq!(render(&source), expected);

        let source = vec!["$$", "", "| A |", ":---:", "| 1 |"];
        assert_eq!(
            render(&source),
            ["$$", "", "┌───┐", "│ A │", "├───┤", "│ 1 │", "└───┘"]
        );

        let source = vec!["$$", "x^2", "", "Value", "| --- |", "1"];
        assert_eq!(
            render(&source),
            [
                "$$",
                "x^2",
                "",
                "┌───────┐",
                "│ Value │",
                "├───────┤",
                "│ 1     │",
                "└───────┘"
            ]
        );

        // A later `$$` pair still closes on its own.
        let mut source = vec!["Intro", "", "$$", "x = 1", ""];
        source.extend(table);
        source.extend(["", "$$", "y^2", "$$"]);
        let mut expected = vec!["Intro", "", "$$", "x = 1", ""];
        expected.extend(rendered);
        expected.extend(["", "y²"]);
        assert_eq!(render(&source), expected);
    }

    /// A closed multi-line display block whose line starts with a list
    /// marker is math, not a list (`a + b`, upstream marked).
    #[test]
    fn display_math_keeps_list_marker_lines() {
        let source = [
            "$$",
            "a",
            "+ b",
            "$$",
            "",
            "| A | B |",
            "|---|---|",
            "| 1 | 2 |",
        ];
        assert_eq!(
            md(&source.join("\n"))
                .render(80)
                .into_iter()
                .map(|line| strip_ansi(&line).trim_end().to_string())
                .collect::<Vec<_>>(),
            [
                "a + b",
                "",
                "┌───┬───┐",
                "│ A │ B │",
                "├───┼───┤",
                "│ 1 │ 2 │",
                "└───┴───┘"
            ]
        );
    }

    /// Escaped delimiters stay literal even next to CJK punctuation.
    #[test]
    fn escaped_delimiters_next_to_cjk_stay_literal() {
        let rendered = md("。\\*x\\*").render(80).join("\n");
        assert_eq!(
            rendered.trim_end(),
            "。*x*",
            "escaped asterisks must not become emphasis"
        );
    }

    /// Intraword delimiters must stay literal even when a CJK letter follows
    /// (upstream's tokenizer also leaves these alone).
    #[test]
    fn intraword_delimiters_next_to_cjk_letters_stay_literal() {
        assert_eq!(render("foo_bar_中文"), ["foo_bar_中文"]);
    }

    fn theme() -> Arc<MarkdownTheme> {
        // Mirrors test-themes.ts `defaultMarkdownTheme` (chalk level 3).
        fn style(code: &'static str, close: &'static str) -> ThemeTextFn {
            Box::new(move |text: &str| format!("\x1b[{code}m{text}\x1b[{close}m"))
        }
        Arc::new(MarkdownTheme {
            heading: style("36", "0"),
            link: style("34", "0"),
            link_url: style("2", "22"),
            code: style("33", "0"),
            code_block: style("32", "0"),
            code_block_border: style("2", "22"),
            quote: style("3", "23"),
            quote_border: style("2", "22"),
            hr: style("2", "22"),
            list_bullet: style("36", "0"),
            bold: style("1", "22"),
            italic: style("3", "23"),
            strikethrough: style("9", "29"),
            underline: style("4", "24"),
            highlight_code: None,
            streaming_highlighter: None,
            code_block_indent: None,
        })
    }

    fn strip_ansi(line: &str) -> String {
        let mut out = String::with_capacity(line.len());
        let mut chars = line.chars().peekable();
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

    fn md(text: &str) -> Markdown {
        Markdown::new(text, 0, 0, theme(), None, None)
    }

    fn plain(markdown: &Markdown, width: usize) -> Vec<String> {
        markdown
            .render(width)
            .into_iter()
            .map(|line| strip_ansi(&line).trim_end().to_string())
            .collect()
    }

    fn caps(hyperlinks: bool) -> TerminalCapabilities {
        TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks,
        }
    }

    /// Serializes tests that mutate the global capabilities cache (cargo
    /// runs tests in one binary with parallel threads). Shared with the
    /// image/alt-screen/main-screen suites so capabilities cannot change
    /// mid-test.
    use crate::terminal_image::TEST_CAPS_LOCK;

    // ── Lists ──────────────────────────────────────────────────────────────

    #[test]
    fn renders_simple_nested_list() {
        let markdown = md("- Item 1\n  - Nested 1.1\n  - Nested 1.2\n- Item 2");
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("- Item 1")));
        assert!(lines.iter().any(|l| l.contains("    - Nested 1.1")));
        assert!(lines.iter().any(|l| l.contains("    - Nested 1.2")));
        assert!(lines.iter().any(|l| l.contains("- Item 2")));
    }

    #[test]
    fn renders_deeply_nested_list() {
        let markdown = md("- Level 1\n  - Level 2\n    - Level 3\n      - Level 4");
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("- Level 1")));
        assert!(lines.iter().any(|l| l.contains("    - Level 2")));
        assert!(lines.iter().any(|l| l.contains("        - Level 3")));
        assert!(lines.iter().any(|l| l.contains("            - Level 4")));
    }

    #[test]
    fn renders_ordered_nested_list() {
        let markdown = md("1. First\n   1. Nested first\n   2. Nested second\n2. Second");
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("1. First")));
        assert!(lines.iter().any(|l| l.contains("    1. Nested first")));
        assert!(lines.iter().any(|l| l.contains("    2. Nested second")));
        assert!(lines.iter().any(|l| l.contains("2. Second")));
    }

    #[test]
    fn normalizes_ordered_list_markers_by_default() {
        let markdown = md("1. alpha\n1. beta\n1. gamma");
        assert_eq!(plain(&markdown, 80), ["1. alpha", "2. beta", "3. gamma"]);
    }

    #[test]
    fn preserves_source_list_markers_when_configured() {
        let markdown = Markdown::new(
            "  4. forth\n  3. third\n\n10) ten\n7) seven\n\n+ plus\n* star\n- minus\n+",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                preserve_ordered_list_markers: true,
                ..Default::default()
            }),
        );
        assert_eq!(
            plain(&markdown, 80),
            [
                "4. forth", "3. third", "", "10) ten", "7) seven", "", "+ plus", "* star",
                "- minus", "+",
            ]
        );
    }

    #[test]
    fn renders_mixed_ordered_and_unordered_nested_lists() {
        let markdown = md(
            "1. Ordered item\n   - Unordered nested\n   - Another nested\n2. Second ordered\n   - More nested",
        );
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("1. Ordered item")));
        assert!(lines.iter().any(|l| l.contains("    - Unordered nested")));
        assert!(lines.iter().any(|l| l.contains("2. Second ordered")));
    }

    #[test]
    fn renders_blank_lines_between_loose_list_items() {
        let markdown = md(
            "1. Lorem ipsum dolor sit amet.\n\n   Ut enim ad minim veniam.\n\n2. Duis aute irure dolor.\n\n   Excepteur sint occaecat cupidatat.\n\n3. Beep boop",
        );
        assert_eq!(
            plain(&markdown, 80),
            [
                "1. Lorem ipsum dolor sit amet.",
                "",
                "   Ut enim ad minim veniam.",
                "",
                "2. Duis aute irure dolor.",
                "",
                "   Excepteur sint occaecat cupidatat.",
                "",
                "3. Beep boop",
            ]
        );
    }

    #[test]
    fn renders_task_list_markers() {
        let markdown = md("- [ ] beep\n- [x] boop");
        assert_eq!(plain(&markdown, 80), ["- [ ] beep", "- [x] boop"]);
    }

    #[test]
    fn maintains_numbering_when_code_blocks_are_not_indented() {
        // When code blocks aren't indented, each item is a separate list.
        // The list `start` preserves the original numbering.
        let markdown = md(
            "1. First item\n\n```typescript\n// code block\n```\n\n2. Second item\n\n```typescript\n// another code block\n```\n\n3. Third item",
        );
        let lines: Vec<String> = plain(&markdown, 80);
        let numbered_lines: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
            .collect();
        assert_eq!(numbered_lines.len(), 3);
        assert!(numbered_lines[0].starts_with("1."));
        assert!(numbered_lines[1].starts_with("2."));
        assert!(numbered_lines[2].starts_with("3."));
    }

    #[test]
    fn indents_wrapped_unordered_list_lines() {
        let markdown = md("- alpha beta gamma delta epsilon");
        assert_eq!(
            plain(&markdown, 20),
            ["- alpha beta gamma", "  delta epsilon"]
        );
    }

    #[test]
    fn indents_wrapped_ordered_list_lines() {
        let markdown = md("1. alpha beta gamma delta epsilon");
        assert_eq!(
            plain(&markdown, 20),
            ["1. alpha beta gamma", "   delta epsilon"]
        );
    }

    #[test]
    fn indents_wrapped_ordered_list_lines_with_multi_digit_markers() {
        let markdown = md("10. alpha beta gamma delta epsilon");
        assert_eq!(
            plain(&markdown, 21),
            ["10. alpha beta gamma", "    delta epsilon"]
        );
    }

    #[test]
    fn indents_wrapped_nested_list_lines() {
        let markdown = md("- parent\n  - alpha beta gamma delta epsilon");
        assert_eq!(
            plain(&markdown, 24),
            ["- parent", "    - alpha beta gamma", "      delta epsilon"]
        );
    }

    #[test]
    fn indents_wrapped_nested_list_lines_under_ordered_parents() {
        let markdown = md("1. parent\n   - alpha beta gamma delta epsilon");
        assert_eq!(
            plain(&markdown, 24),
            ["1. parent", "    - alpha beta gamma", "      delta epsilon"]
        );
    }

    #[test]
    fn renders_and_wraps_blockquotes_inside_list_items() {
        let markdown = md("- > alpha beta gamma delta epsilon zeta");
        assert_eq!(
            plain(&markdown, 24),
            ["- │ alpha beta gamma", "  │ delta epsilon zeta"]
        );
    }

    #[test]
    fn renders_and_wraps_code_blocks_inside_list_items() {
        let markdown = md("- ```ts\n  alpha beta gamma delta epsilon zeta\n  ```");
        assert_eq!(
            plain(&markdown, 24),
            [
                "- ```ts",
                "    alpha beta gamma",
                "  delta epsilon zeta",
                "  ```"
            ]
        );
    }

    // ── Tables ─────────────────────────────────────────────────────────────

    fn table_markdown() -> &'static str {
        "| Name | Age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |"
    }

    #[test]
    fn renders_simple_table() {
        let markdown = md(table_markdown());
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("Name")));
        assert!(lines.iter().any(|l| l.contains("Age")));
        assert!(lines.iter().any(|l| l.contains("Alice")));
        assert!(lines.iter().any(|l| l.contains("Bob")));
        assert!(lines.iter().any(|l| l.contains("│")));
        assert!(lines.iter().any(|l| l.contains("─")));
    }

    #[test]
    fn renders_row_dividers_between_data_rows() {
        let markdown = md(table_markdown());
        let lines = plain(&markdown, 80);
        let divider_lines = lines.iter().filter(|l| l.contains('┼')).count();
        assert_eq!(divider_lines, 2, "Expected header + row divider");
    }

    #[test]
    fn keeps_column_width_at_least_the_longest_word() {
        let longest_word = "superlongword";
        let markdown = md(&format!(
            "| Column One | Column Two |\n| --- | --- |\n| {longest_word} short | otherword |\n| small | tiny |"
        ));
        let lines = plain(&markdown, 32);
        let data_line = lines
            .iter()
            .find(|l| l.contains(longest_word))
            .expect("Expected data row containing longest word");
        let segments: Vec<&str> = data_line.split('│').skip(1).collect();
        let first_segment = segments[0];
        let first_column_width = first_segment.trim_end().len();
        assert!(first_column_width >= longest_word.len());
    }

    #[test]
    fn renders_table_with_alignment() {
        let markdown = md(
            "| Left | Center | Right |\n| :--- | :---: | ---: |\n| A | B | C |\n| Long text | Middle | End |",
        );
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("Left")));
        assert!(lines.iter().any(|l| l.contains("Center")));
        assert!(lines.iter().any(|l| l.contains("Right")));
        assert!(lines.iter().any(|l| l.contains("Long text")));
    }

    #[test]
    fn handles_tables_with_varying_column_widths() {
        let markdown = md(
            "| Short | Very long column header |\n| --- | --- |\n| A | This is a much longer cell content |\n| B | Short |",
        );
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("Very long column header")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("This is a much longer cell content"))
        );
    }

    #[test]
    fn wraps_table_cells_when_table_exceeds_available_width() {
        let markdown = md(
            "| Command | Description | Example |\n| --- | --- | --- |\n| npm install | Install all dependencies | npm install |\n| npm run build | Build the project | npm run build |",
        );
        let width = 50;
        let lines = plain(&markdown, width);
        for line in &lines {
            assert!(
                line.chars().count() <= width,
                "Line exceeds width {width}: {line:?}"
            );
        }
        let all_text = lines.join(" ");
        assert!(all_text.contains("Command"));
        assert!(all_text.contains("Description"));
        assert!(all_text.contains("npm install"));
        assert!(all_text.contains("Install"));
    }

    #[test]
    fn wraps_long_cell_content_to_multiple_lines() {
        let markdown =
            md("| Header |\n| --- |\n| This is a very long cell content that should wrap |");
        let lines = plain(&markdown, 25);
        let data_rows: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with('│') && !l.contains('─'))
            .collect();
        assert!(
            data_rows.len() > 2,
            "Expected wrapped rows, got {}",
            data_rows.len()
        );
        let all_text = lines.join(" ");
        assert!(all_text.contains("very long"));
        assert!(all_text.contains("cell content"));
        assert!(all_text.contains("should wrap"));
    }

    #[test]
    fn wraps_long_unbroken_tokens_inside_table_cells() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let url = "https://example.com/this/is/a/very/long/url/that/should/wrap";
        let markdown = Markdown::new(
            format!("| Value |\n| --- |\n| prefix {url} |"),
            0,
            0,
            theme(),
            None,
            None,
        );
        set_capabilities(caps(false));
        let width = 30;
        let lines = plain(&markdown, width);
        reset_capabilities_cache();
        for line in &lines {
            assert!(
                line.chars().count() <= width,
                "Line exceeds width {width}: {line:?}"
            );
        }
        let table_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with('│')).collect();
        assert!(!table_lines.is_empty());
        for line in &table_lines {
            let border_count = line.split('│').count() - 1;
            assert_eq!(
                border_count, 2,
                "Expected 2 borders, got {border_count}: {line:?}"
            );
        }
        let extracted: String = lines.join("").replace(['│', '├', '┤', '─', ' '], "");
        assert!(extracted.contains("prefix"));
        assert!(extracted.contains(url));
    }

    /// #12389 (markdown.test.ts @ fb0fe823): an unclosed `$` before a number
    /// (`+$50`) is currency, not a pending formula — the rest of the
    /// paragraph stays Markdown instead of rendering as raw text.
    #[test]
    fn unclosed_dollar_before_a_digit_is_not_pending_latex() {
        let markdown = md("Cost rose +$50 per **unit** today");
        let lines = plain(&markdown, 80);
        let joined = lines.join("\n");
        assert!(
            joined.contains("Cost rose +$50 per unit today"),
            "{joined:?}"
        );
        assert!(
            !joined.contains("**unit**"),
            "the rest of the paragraph is still Markdown: {joined:?}"
        );
        // A genuine pending formula is still recognized as pending LaTeX
        // by the tokenizer (the `$` is followed by a formula, not a digit).
        assert!(tokenize_inline_latex("$x_1 + \\frac{a}{b}").is_some_and(|token| token.pending));
        assert!(tokenize_inline_latex("$50 per unit").is_none());
        assert!(
            tokenize_inline_latex("$x\nrest").is_none(),
            "cannot span lines"
        );
    }

    /// #12017 (markdown.test.ts "keeps hard breaks after an inline image as
    /// separate rows" @ fb0fe823): image lines skip wrapping, so the hard
    /// breaks after a multi-row inline image must still become separate rows
    /// — otherwise the text after the image drew over it.
    #[test]
    fn keeps_hard_breaks_after_an_inline_image_as_separate_rows() {
        let _lock = TEST_CAPS_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut kitty = caps(false);
        kitty.images = Some(crate::terminal_image::ImageProtocol::Kitty);
        set_capabilities(kitty);
        let image = "\x1b_Ga=T,f=100,q=2,c=20,r=3,C=1;AAAA\x1b\\";
        let markdown = md(&format!("`{image}`  \n` `  \n` `\n\n- one"));
        let lines = markdown.render(80);
        reset_capabilities_cache();
        assert!(lines.iter().all(|line| !line.contains('\n')), "{lines:?}");
        assert!(lines[0].contains(image), "{lines:?}");
        let rest: Vec<String> = lines[1..]
            .iter()
            .map(|line| strip_ansi(line).trim().to_owned())
            .collect();
        assert_eq!(rest, vec!["", "", "", "- one"], "{lines:?}");
    }

    #[test]
    fn wraps_styled_inline_code_inside_table_cells_without_breaking_borders() {
        let markdown = md("| Code |\n| --- |\n| `averyveryveryverylongidentifier` |");
        let width = 20;
        let raw_lines = markdown.render(width);
        let joined_output = raw_lines.join("\n");
        assert!(
            joined_output.contains("\x1b[33m"),
            "Inline code should be styled (yellow)"
        );
        let lines = plain(&markdown, width);
        for line in &lines {
            assert!(
                line.chars().count() <= width,
                "Line exceeds width {width}: {line:?}"
            );
        }
        let table_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with('│')).collect();
        for line in &table_lines {
            let border_count = line.split('│').count() - 1;
            assert_eq!(
                border_count, 2,
                "Expected 2 borders, got {border_count}: {line:?}"
            );
        }
    }

    /// Port of the upstream `it("should not leak wrapped link styles into
    /// table borders or plain cells")` (8f2ae3fad, #8363): byte-level
    /// assertions on the reset the fix inserts between wrapped fragments
    /// and the borders/neighbor cells.
    #[test]
    fn does_not_leak_wrapped_link_styles_into_table_borders_or_plain_cells() {
        let markdown_text = "| Link | Plain |\n| --- | --- |\n| [**one two three four five six**](https://example.com) | normal text |";
        for hyperlinks in [true, false] {
            let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            set_capabilities(caps(hyperlinks));
            let lines = md(markdown_text).render(24);

            // Non-final wrapped link fragments end with the exact reset
            // sequence before padding/borders.
            let one_line = lines
                .iter()
                .find(|line| line.contains("one"))
                .unwrap_or_else(|| panic!("missing first fragment in {lines:?}"));
            assert!(
                one_line.contains("\u{1b}[22;23;24;25;27;28;29;39m"),
                "non-final fragment must reset styles: {one_line:?}"
            );
            // After the LAST reset on the row only padding and borders may
            // follow (no leaked link/bold attributes on border columns).
            let after_reset = one_line
                .rsplit("\u{1b}[22;23;24;25;27;28;29;39m")
                .next()
                .unwrap_or_default();
            assert!(
                after_reset.chars().all(|c| c == ' ' || c == '│'),
                "styles leaked past the reset into borders: {after_reset:?}"
            );

            // The final wrapped row (last content row above the bottom
            // border) carries no reset: the cell content closed its styles.
            let last_row = lines
                .iter()
                .rev()
                .find(|line| line.starts_with('│'))
                .unwrap_or_else(|| panic!("missing table rows in {lines:?}"));
            assert!(
                !last_row.contains("\u{1b}[22;23;24;25;27;28;29;39m"),
                "final fragment must not reset: {last_row:?}"
            );
            reset_capabilities_cache();
        }
    }

    /// Port of the upstream `it("should restore the enclosing style after a
    /// wrapped table link")` (8f2ae3fad): inside a blockquote the reset is
    /// followed by the quote style prefix so the table borders keep the
    /// enclosing style.
    #[test]
    fn restores_the_enclosing_style_after_a_wrapped_table_link() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(true));
        let markdown = md(
            "> | Link | Plain |\n> | --- | --- |\n> | [one two three four five six](https://example.com) | normal text |",
        );
        let lines = markdown.render(28);

        let one_line = lines
            .iter()
            .find(|line| line.contains("one two"))
            .unwrap_or_else(|| panic!("missing first quote fragment in {lines:?}"));
        // Reset first, then the restored quote prefix (italic open) before
        // the padding and border columns.
        let restored = "\u{1b}[22;23;24;25;27;28;29;39m\u{1b}[3m\u{1b}[3m";
        assert!(
            one_line.contains(restored),
            "reset must restore the quote prefix: {one_line:?}"
        );
        let after_restore = &one_line[one_line
            .find(restored)
            .map(|i| i + restored.len())
            .unwrap_or(0)..];
        let until_border = &after_restore[..after_border_len(after_restore)];
        assert!(
            until_border.chars().all(|c| c == ' ' || c == '│'),
            "quote table border leaked styles: {after_restore:?}"
        );

        // The final fragment gets the prefix without the reset.
        let five_line = lines
            .iter()
            .find(|line| line.contains("five six"))
            .unwrap_or_else(|| panic!("missing final quote fragment in {lines:?}"));
        assert!(
            !five_line.contains("\u{1b}[22;23;24;25;27;28;29;39m"),
            "final fragment must not reset: {five_line:?}"
        );
        reset_capabilities_cache();
    }

    /// Length of the leading run of padding/border characters (up to and
    /// including the first border column) after a restored style prefix.
    fn after_border_len(text: &str) -> usize {
        let chars: Vec<char> = text.chars().collect();
        let mut end = 0;
        for (index, c) in chars.iter().enumerate() {
            if *c == '│' {
                end = index + 1;
                break;
            }
        }
        chars[..end].iter().map(|c| c.len_utf8()).sum()
    }

    #[test]
    fn handles_extremely_narrow_width_gracefully() {
        let markdown = md("| A | B | C |\n| --- | --- | --- |\n| 1 | 2 | 3 |");
        let lines = plain(&markdown, 15);
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(
                line.chars().count() <= 15,
                "Line exceeds width 15: {line:?}"
            );
        }
    }

    #[test]
    fn renders_table_correctly_when_it_fits_naturally() {
        let markdown = md("| A | B |\n| --- | --- |\n| 1 | 2 |");
        let lines = plain(&markdown, 80);
        let header_line = lines.iter().find(|l| l.contains("A") && l.contains("B"));
        assert!(header_line.is_some());
        assert!(header_line.unwrap().contains('│'));
        assert!(lines.iter().any(|l| l.contains('├') && l.contains('┼')));
        assert!(lines.iter().any(|l| l.contains("1") && l.contains("2")));
    }

    #[test]
    fn respects_padding_x_when_calculating_table_width() {
        let markdown = Markdown::new(
            "| Column One | Column Two |\n| --- | --- |\n| Data 1 | Data 2 |",
            2,
            0,
            theme(),
            None,
            None,
        );
        let width = 40;
        let lines = plain(&markdown, width);
        for line in &lines {
            assert!(
                line.chars().count() <= width,
                "Line exceeds width {width}: {line:?}"
            );
        }
        let table_row = lines.iter().find(|l| l.contains('│'));
        assert!(table_row.is_some());
        assert!(
            table_row.unwrap().starts_with("  "),
            "Table should have left padding"
        );
    }

    #[test]
    fn does_not_add_trailing_blank_line_when_table_is_last_block() {
        let markdown = md("| Name |\n| --- |\n| Alice |");
        let lines = plain(&markdown, 80);
        assert_ne!(lines.last().map(String::as_str), Some(""));
    }

    // ── Combined features ──────────────────────────────────────────────────

    #[test]
    fn renders_lists_and_tables_together() {
        let markdown = md(
            "# Test Document\n\n- Item 1\n  - Nested item\n- Item 2\n\n| Col1 | Col2 |\n| --- | --- |\n| A | B |",
        );
        let lines = plain(&markdown, 80);
        assert!(lines.iter().any(|l| l.contains("Test Document")));
        assert!(lines.iter().any(|l| l.contains("- Item 1")));
        assert!(lines.iter().any(|l| l.contains("    - Nested item")));
        assert!(lines.iter().any(|l| l.contains("Col1")));
        assert!(lines.iter().any(|l| l.contains("│")));
    }

    // ── Backslash escapes ──────────────────────────────────────────────────

    #[test]
    fn normalizes_escaped_punctuation_by_default() {
        let markdown = md("\"\\\"");
        assert_eq!(plain(&markdown, 80), ["\"\""]);
    }

    #[test]
    fn preserves_source_backslash_escapes_when_configured() {
        let markdown = Markdown::new(
            "\"\\\"",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                preserve_backslash_escapes: true,
                ..Default::default()
            }),
        );
        assert_eq!(plain(&markdown, 80), ["\"\\\""]);
    }

    // ── Width-aware transform (markdown.ts:285, T29) ─────────────────────────

    #[test]
    fn transform_applies_before_parsing() {
        let markdown = Markdown::new(
            "original",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                transform: Some(Arc::new(|text, _| format!("**{text}**"))),
                ..Default::default()
            }),
        );
        // The transform output is parsed as markdown: the bold markers are
        // gone from the source and the bold ANSI styling is present.
        let rendered = markdown.render(80).join("\n");
        assert!(!rendered.contains("**original**"));
        assert!(rendered.contains("\x1b[1moriginal\x1b[22m"));
    }

    #[test]
    fn transform_receives_available_content_width() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_inner = Arc::clone(&seen);
        let markdown = Markdown::new(
            "hello",
            3,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                transform: Some(Arc::new(move |text, width| {
                    seen_inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(width);
                    text.to_owned()
                })),
                ..Default::default()
            }),
        );
        markdown.render(80);
        markdown.render(80);
        markdown.render(40);
        let widths = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // width - padding_x * 2 (markdown.ts:284), clamped to >= 1.
        assert_eq!(widths, vec![74, 74, 34]);
    }

    #[test]
    fn transform_result_changes_invalidate_cache() {
        // A stateful transform can return different output for the same
        // source + width; the transformed text is part of the cache key, so
        // the second render must not serve stale lines.
        let state = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let state_inner = Arc::clone(&state);
        let markdown = Markdown::new(
            "hello",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                transform: Some(Arc::new(move |text, _| {
                    if state_inner.load(std::sync::atomic::Ordering::Relaxed) {
                        format!("**{text}**")
                    } else {
                        text.to_owned()
                    }
                })),
                ..Default::default()
            }),
        );
        let first = markdown.render(80).join("\n");
        assert!(first.contains("hello"));
        assert!(!first.contains("\x1b[1mhello\x1b[22m"));

        state.store(true, std::sync::atomic::Ordering::Relaxed);
        let second = markdown.render(80).join("\n");
        assert!(second.contains("\x1b[1mhello\x1b[22m"));
    }

    // ── V19-04 FR-C: rendered block and highlight reuse ────────────────────

    type HighlightCalls = Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;

    /// Theme whose `highlight_code` records every call (lang, code) and
    /// returns a recognizable line prefix.
    fn counting_markdown(calls: HighlightCalls) -> Markdown {
        let mut theme = MarkdownTheme::identity();
        theme.highlight_code = Some(Box::new(move |code: &str, lang: Option<&str>| {
            calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((lang.map(str::to_string), code.to_string()));
            code.split('\n').map(|line| format!("HL({line})")).collect()
        }));
        Markdown::new("", 0, 0, Arc::new(theme), None, None)
    }

    #[test]
    fn reuses_highlighted_code_across_streamed_text_and_resizes() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut markdown = counting_markdown(Arc::clone(&calls));
        markdown.set_text("```ts\nx\n```");
        markdown.render(80);
        assert_eq!(calls.lock().unwrap().len(), 1);

        // The code block's raw is unchanged; only its following block (and
        // therefore its spacing) changes, and the width shrinks. The stable
        // block must not be highlighted again.
        markdown.set_text("```ts\nx\n```\n\nafter");
        let streamed = plain(&markdown, 40);
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "a stable code block must not re-run syntect"
        );
        assert!(streamed.iter().any(|line| line.contains("HL(x)")));

        // `invalidate` drops the block generation (theme change / reload).
        markdown.invalidate();
        markdown.render(40);
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn duplicate_raw_blocks_with_different_spacing_render_correctly() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut markdown = counting_markdown(Arc::clone(&calls));
        let source = "```ts\nx\n```\n\ntext\n\n```ts\nx\n```";
        markdown.set_text(source);
        let streamed = plain(&markdown, 60);
        let mut fresh = counting_markdown(Arc::new(std::sync::Mutex::new(Vec::new())));
        fresh.set_text(source);
        let fresh_lines = plain(&fresh, 60);
        // The second occurrence has no following block, so its spacing
        // differs from the first; the map key is the raw source, so the
        // next-token-type check must re-render instead of serving the first
        // occurrence's lines.
        assert_eq!(streamed, fresh_lines);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn reference_link_documents_disable_block_reuse() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let original = crate::terminal_image::get_capabilities();
        crate::terminal_image::set_capabilities(caps(false));

        let mut markdown = md("[a][x]\n\n[x]: https://one.example");
        let first = plain(&markdown, 80).join("\n");
        assert!(first.contains("one.example"));

        // The link target changes but the link's raw source does not; a
        // reference definition anywhere in the document disables block reuse.
        markdown.set_text("[a][x]\n\n[x]: https://two.example");
        let second = plain(&markdown, 80).join("\n");
        assert!(second.contains("two.example"), "{second}");
        assert!(!second.contains("one.example"), "{second}");

        crate::terminal_image::set_capabilities(original);
    }

    #[test]
    fn reference_definitions_inside_containers_disable_block_reuse() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let original = crate::terminal_image::get_capabilities();
        crate::terminal_image::set_capabilities(caps(false));

        for (first_source, second_source) in [
            (
                "[a][x]\n\n> [x]: https://one.example",
                "[a][x]\n\n> [x]: https://two.example",
            ),
            (
                "[a][x]\n\n- [x]: https://one.example",
                "[a][x]\n\n- [x]: https://two.example",
            ),
            (
                "[a][x]\n\n1. [x]: https://one.example",
                "[a][x]\n\n1. [x]: https://two.example",
            ),
        ] {
            let mut markdown = md(first_source);
            let first = plain(&markdown, 80).join("\n");
            assert!(first.contains("one.example"), "{first}");
            markdown.set_text(second_source);
            let second = plain(&markdown, 80).join("\n");
            assert!(second.contains("two.example"), "{second}");
            assert!(!second.contains("one.example"), "{second}");
        }

        crate::terminal_image::set_capabilities(original);
    }

    /// The block-reuse oracle for reference-definition edge cases: a streamed
    /// `set_text` render must match a fresh component rendering the same final
    /// source (no stale URL from a reused block).
    fn assert_set_text_matches_fresh(first: &str, second: &str) {
        let mut streamed = md(first);
        let _ = streamed.render(80);
        streamed.set_text(second);
        let streamed_lines = plain(&streamed, 80);
        let fresh_lines = plain(&md(second), 80);
        assert_eq!(
            streamed_lines, fresh_lines,
            "stale block after set_text\nfirst: {first:?}\nsecond: {second:?}"
        );
    }

    #[test]
    fn reference_definition_edge_cases_do_not_serve_stale_blocks() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let original = crate::terminal_image::get_capabilities();
        crate::terminal_image::set_capabilities(caps(false));

        // Top-level fence containing a list marker: the AST code-block range
        // covers it, so the definition after the fence is still detected.
        assert_set_text_matches_fresh(
            "```\n- ```\n```\n\n[a][x]\n\n[x]: https://one.example",
            "```\n- ```\n```\n\n[a][x]\n\n[x]: https://two.example",
        );
        // A fence inside a blockquote/list does not hide a later definition.
        assert_set_text_matches_fresh(
            "> ```\n> quote\n\n[a][x]\n\n[x]: https://one.example",
            "> ```\n> quote\n\n[a][x]\n\n[x]: https://two.example",
        );
        assert_set_text_matches_fresh(
            "- ```\n  item\n\n[a][x]\n\n[x]: https://one.example",
            "- ```\n  item\n\n[a][x]\n\n[x]: https://two.example",
        );
        // An illegal backtick info string is a paragraph, not a fence; the
        // definition after it is detected.
        assert_set_text_matches_fresh(
            "```foo```\n\n[a][x]\n\n[x]: https://one.example",
            "```foo```\n\n[a][x]\n\n[x]: https://two.example",
        );
        // An unclosed fence consumes the rest of its container; a definition
        // after the container is still detected.
        assert_set_text_matches_fresh(
            "> ```\n> unclosed\n\n[a][x]\n\n[x]: https://one.example",
            "> ```\n> unclosed\n\n[a][x]\n\n[x]: https://two.example",
        );
        // A link label may span lines (CommonMark); the definition must still
        // disable block reuse.
        assert_set_text_matches_fresh(
            "[a][x]\n\n[x\n]: https://one.example",
            "[a][x]\n\n[x\n]: https://two.example",
        );
        assert_set_text_matches_fresh(
            "[a][x]\n\n> [x\n> ]: https://one.example",
            "[a][x]\n\n> [x\n> ]: https://two.example",
        );
        assert_set_text_matches_fresh(
            "[a][x]\n\n- [x\n  ]: https://one.example",
            "[a][x]\n\n- [x\n  ]: https://two.example",
        );
        // Nested containers with 4+ spaces of content indentation.
        assert_set_text_matches_fresh(
            "[a][x]\n\n- item\n\n    > [x\n    > ]: https://one.example",
            "[a][x]\n\n- item\n\n    > [x\n    > ]: https://two.example",
        );
        assert_set_text_matches_fresh(
            "[a][x]\n\n- a\n  - b\n\n    - [x\n      ]: https://one.example",
            "[a][x]\n\n- a\n  - b\n\n    - [x\n      ]: https://two.example",
        );
        assert_set_text_matches_fresh(
            "[a][x]\n\n- a\n  - b\n\n    1. [x\n       ]: https://one.example",
            "[a][x]\n\n- a\n  - b\n\n    1. [x\n       ]: https://two.example",
        );
        assert_set_text_matches_fresh(
            "[a][x]\n\n- a\n  - b\n\n    > - [x\n    >   ]: https://one.example",
            "[a][x]\n\n- a\n  - b\n\n    > - [x\n    >   ]: https://two.example",
        );

        crate::terminal_image::set_capabilities(original);
    }

    #[test]
    fn reference_definition_detection_is_conservative() {
        assert!(has_reference_definitions("[x]: https://example.com\n", &[]));
        assert!(has_reference_definitions(
            "   [x]: https://example.com\n",
            &[]
        ));
        // Conservative: an indented code block containing a definition-like
        // line disables reuse (it only loses the optimization).
        assert!(has_reference_definitions(
            "    [x]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "> [x]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "- [x]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "1. [x]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "> - [x]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "    > [x]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "    - [x]: https://example.com\n",
            &[]
        ));
        // Escaped closing brackets do not end the label.
        assert!(has_reference_definitions(
            "[x\\]]: https://example.com\n",
            &[]
        ));
        assert!(has_reference_definitions(
            "[x\n]: https://example.com\n",
            &[]
        ));
        assert!(!has_reference_definitions("plain [x] text\n", &[]));
        // The parsed code-block ranges are authoritative: a definition-shaped
        // line inside a fence is not a definition.
        assert!(!has_reference_definitions("```\n[x]: y\n```\n", &[(1, 3)]));
        assert!(!has_reference_definitions("```\n- ```\n```\n", &[(1, 3)]));
    }

    #[test]
    fn cache_revision_tracks_text_and_transform_context() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let context = Arc::new(AtomicU64::new(0));
        let context_inner = Arc::clone(&context);
        let mut markdown = Markdown::new(
            "hello",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                transform: Some(Arc::new(|text: &str, _| text.to_owned())),
                transform_revision: Some(Arc::new(move || context_inner.load(Ordering::Relaxed))),
                ..Default::default()
            }),
        );
        let first = markdown
            .cache_revision()
            .expect("trusted transform revision");
        assert_eq!(markdown.cache_revision(), Some(first));

        context.fetch_add(1, Ordering::Relaxed);
        let second = markdown.cache_revision().expect("revision");
        assert!(second > first, "external context change must bump revision");

        markdown.set_text("world");
        let third = markdown.cache_revision().expect("revision");
        assert!(third > second, "text change must bump revision");

        // An opaque transform without a revision source is untrusted.
        let untrusted = Markdown::new(
            "x",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                transform: Some(Arc::new(|text: &str, _| text.to_owned())),
                ..Default::default()
            }),
        );
        assert_eq!(untrusted.cache_revision(), None);

        // No transform: a plain content revision is trustworthy.
        assert!(md("plain").cache_revision().is_some());
    }

    // ── Pre-styled text (thinking traces) ──────────────────────────────────

    fn gray_italic_default() -> DefaultTextStyle {
        DefaultTextStyle {
            color: Some(Box::new(|text: &str| format!("\x1b[90m{text}\x1b[0m"))),
            bg_color: None,
            bold: false,
            italic: true,
            strikethrough: false,
            underline: false,
        }
    }

    #[test]
    fn preserves_gray_italic_styling_after_inline_code() {
        let markdown = Markdown::new(
            "This is thinking with `inline code` and more text after",
            1,
            0,
            theme(),
            Some(gray_italic_default()),
            None,
        );
        let joined = markdown.render(80).join("\n");
        assert!(joined.contains("inline code"));
        assert!(joined.contains("\x1b[90m"), "Should have gray color code");
        assert!(joined.contains("\x1b[3m"), "Should have italic code");
        assert!(joined.contains("\x1b[33m"), "Should style inline code");
    }

    #[test]
    fn preserves_gray_italic_styling_after_bold_text() {
        let markdown = Markdown::new(
            "This is thinking with **bold text** and more after",
            1,
            0,
            theme(),
            Some(gray_italic_default()),
            None,
        );
        let joined = markdown.render(80).join("\n");
        assert!(joined.contains("bold text"));
        assert!(joined.contains("\x1b[90m"), "Should have gray color code");
        assert!(joined.contains("\x1b[3m"), "Should have italic code");
        assert!(joined.contains("\x1b[1m"), "Should have bold code");
    }

    #[test]
    fn does_not_leak_styles_into_following_lines() {
        // Upstream renders Markdown + an INPUT line through a TUI and asserts
        // the row below the markdown is not italic; here we check the
        // equivalent output-level property: every rendered markdown line
        // closes its styles (ends with a reset) so nothing bleeds into the
        // next TUI row.
        let markdown = Markdown::new(
            "This is thinking with `inline code`",
            1,
            0,
            theme(),
            Some(gray_italic_default()),
            None,
        );
        let lines = markdown.render(80);
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(
                line.trim_end().ends_with("\x1b[0m"),
                "line must end with a style reset: {line:?}"
            );
        }
        // The code span itself is styled yellow and the default gray/italic
        // style is re-applied after it.
        let joined = lines.join("\n");
        assert!(joined.contains("\x1b[33m"));
        assert!(joined.contains("\x1b[90m"));
        assert!(joined.contains("\x1b[3m"));
    }

    // ── Spacing after code blocks ──────────────────────────────────────────

    #[test]
    fn one_blank_line_between_code_block_and_following_paragraph() {
        let markdown =
            md("hello world\n\n```js\nconst hello = \"world\";\n```\n\nagain, hello world");
        let lines = plain(&markdown, 80);
        let closing_backticks = lines
            .iter()
            .position(|l| l == "```")
            .expect("Should have closing backticks");
        let after = &lines[closing_backticks + 1..];
        let empty_count = after.iter().position(|l| !l.is_empty());
        assert_eq!(empty_count, Some(1));
    }

    #[test]
    fn normalizes_paragraph_and_code_block_spacing_to_one_blank_line() {
        let cases = [
            "hello this is text\n```\ncode block\n```\nmore text",
            "hello this is text\n\n```\ncode block\n```\n\nmore text",
        ];
        let expected = [
            "hello this is text",
            "",
            "```",
            "  code block",
            "```",
            "",
            "more text",
        ];
        for text in cases {
            let markdown = md(text);
            assert_eq!(
                plain(&markdown, 80),
                expected,
                "Unexpected spacing for {text:?}"
            );
        }
    }

    #[test]
    fn no_trailing_blank_line_when_code_block_is_last_block() {
        let cases = [
            "```js\nconst hello = 'world';\n```",
            "hello world\n\n```js\nconst hello = 'world';\n```",
        ];
        for text in cases {
            let markdown = md(text);
            let lines = plain(&markdown, 80);
            assert_ne!(lines.last().map(String::as_str), Some(""));
        }
    }

    // ── Spacing after dividers ─────────────────────────────────────────────

    #[test]
    fn one_blank_line_between_divider_and_following_paragraph() {
        let markdown = md("hello world\n\n---\n\nagain, hello world");
        let lines = plain(&markdown, 80);
        let divider = lines
            .iter()
            .position(|l| l.contains('─'))
            .expect("Should have divider");
        let after = &lines[divider + 1..];
        let empty_count = after.iter().position(|l| !l.is_empty());
        assert_eq!(empty_count, Some(1));
    }

    #[test]
    fn no_trailing_blank_line_when_divider_is_last_block() {
        let markdown = md("---");
        let lines = plain(&markdown, 80);
        assert_ne!(lines.last().map(String::as_str), Some(""));
    }

    // ── Spacing after headings ─────────────────────────────────────────────

    #[test]
    fn one_blank_line_between_heading_and_following_paragraph() {
        let markdown = md("# Hello\n\nThis is a paragraph");
        let lines = plain(&markdown, 80);
        let heading = lines
            .iter()
            .position(|l| l.contains("Hello"))
            .expect("Should have heading");
        let after = &lines[heading + 1..];
        let empty_count = after.iter().position(|l| !l.is_empty());
        assert_eq!(empty_count, Some(1));
    }

    #[test]
    fn no_trailing_blank_line_when_heading_is_last_block() {
        let markdown = md("# Hello");
        let lines = plain(&markdown, 80);
        assert_ne!(lines.last().map(String::as_str), Some(""));
    }

    // ── Spacing after blockquotes ──────────────────────────────────────────

    #[test]
    fn one_blank_line_between_blockquote_and_following_paragraph() {
        let markdown = md("hello world\n\n> This is a quote\n\nagain, hello world");
        let lines = plain(&markdown, 80);
        let quote = lines
            .iter()
            .position(|l| l.contains("This is a quote"))
            .expect("Should have blockquote");
        let after = &lines[quote + 1..];
        let empty_count = after.iter().position(|l| !l.is_empty());
        assert_eq!(empty_count, Some(1));
    }

    #[test]
    fn no_trailing_blank_line_when_blockquote_is_last_block() {
        let markdown = md("> This is a quote");
        let lines = plain(&markdown, 80);
        assert_ne!(lines.last().map(String::as_str), Some(""));
    }

    // ── Blockquotes with multiline content ─────────────────────────────────

    #[test]
    fn consistent_styling_in_lazy_continuation_blockquote() {
        let markdown = Markdown::new(
            ">Foo\nbar",
            0,
            0,
            theme(),
            Some(DefaultTextStyle {
                color: Some(Box::new(|text: &str| format!("\x1b[35m{text}\x1b[0m"))),
                ..Default::default()
            }),
            None,
        );
        let lines = markdown.render(80);
        let plain_lines: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
        let quoted: Vec<&String> = plain_lines.iter().filter(|l| l.starts_with("│ ")).collect();
        assert_eq!(quoted.len(), 2);
        let foo_line = lines.iter().find(|l| l.contains("Foo")).expect("Foo line");
        let bar_line = lines.iter().find(|l| l.contains("bar")).expect("bar line");
        assert!(foo_line.contains("\x1b[3m"), "Foo line should have italic");
        assert!(bar_line.contains("\x1b[3m"), "bar line should have italic");
        assert!(
            !foo_line.contains("\x1b[35m"),
            "Foo line should NOT have magenta"
        );
        assert!(
            !bar_line.contains("\x1b[35m"),
            "bar line should NOT have magenta"
        );
    }

    #[test]
    fn consistent_styling_in_explicit_multiline_blockquote() {
        let markdown = Markdown::new(
            ">Foo\n>bar",
            0,
            0,
            theme(),
            Some(DefaultTextStyle {
                color: Some(Box::new(|text: &str| format!("\x1b[36m{text}\x1b[0m"))),
                ..Default::default()
            }),
            None,
        );
        let lines = markdown.render(80);
        let plain_lines: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
        let quoted: Vec<&String> = plain_lines.iter().filter(|l| l.starts_with("│ ")).collect();
        assert_eq!(quoted.len(), 2);
        let foo_line = lines.iter().find(|l| l.contains("Foo")).expect("Foo line");
        let bar_line = lines.iter().find(|l| l.contains("bar")).expect("bar line");
        assert!(foo_line.contains("\x1b[3m"));
        assert!(bar_line.contains("\x1b[3m"));
        assert!(!foo_line.contains("\x1b[36m"));
        assert!(!bar_line.contains("\x1b[36m"));
    }

    #[test]
    fn renders_list_content_inside_blockquotes() {
        let markdown = md("> 1. bla bla\n> - nested bullet");
        let lines = plain(&markdown, 80);
        let quoted: Vec<String> = lines.into_iter().filter(|l| l.starts_with("│ ")).collect();
        assert!(quoted.iter().any(|l| l.contains("1. bla bla")));
        assert!(quoted.iter().any(|l| l.contains("- nested bullet")));
    }

    // ── V111-05 R2-C04: quote colors inside lists, HTML and LaTeX blocks ───

    fn theme_with_quote_colors() -> Arc<MarkdownTheme> {
        let identity: ThemeTextFn = Box::new(|text: &str| text.to_string());
        Arc::new(MarkdownTheme {
            heading: Box::new(|text: &str| text.to_string()),
            link: Box::new(|text: &str| text.to_string()),
            link_url: Box::new(|text: &str| text.to_string()),
            code: Box::new(|text: &str| text.to_string()),
            code_block: Box::new(|text: &str| text.to_string()),
            code_block_border: Box::new(|text: &str| text.to_string()),
            quote: Box::new(|text: &str| format!("\x1b[38;2;18;52;86m{text}\x1b[39m")),
            quote_border: Box::new(|text: &str| text.to_string()),
            hr: Box::new(|text: &str| text.to_string()),
            list_bullet: Box::new(|text: &str| format!("\x1b[38;2;129;162;190m{text}\x1b[39m")),
            bold: identity,
            italic: Box::new(|text: &str| text.to_string()),
            strikethrough: Box::new(|text: &str| text.to_string()),
            underline: Box::new(|text: &str| text.to_string()),
            highlight_code: None,
            streaming_highlighter: None,
            code_block_indent: None,
        })
    }

    fn quote_color_precedes(line: &str, word: &str) -> bool {
        let quote = "\x1b[38;2;18;52;86m";
        let Some(position) = line.find(word) else {
            return false;
        };
        let before = &line[..position];
        match before.rfind("\x1b[39m") {
            Some(reset) => before[reset + "\x1b[39m".len()..].contains(quote),
            None => before.contains(quote),
        }
    }

    #[test]
    fn keeps_the_quote_color_after_list_bullets_inside_blockquotes() {
        let theme = theme_with_quote_colors();
        let markdown = Markdown::new(
            "> - alpha beta gamma delta epsilon\n> 1. one two\n> - [x] done task",
            0,
            0,
            theme,
            None,
            None,
        );
        let lines = markdown.render(30);
        for word in ["alpha", "delta", "one", "done", "task"] {
            let line = lines
                .iter()
                .find(|line| line.contains(word))
                .unwrap_or_else(|| panic!("missing {word} in {lines:?}"));
            assert!(
                quote_color_precedes(line, word),
                "quote color lost before {word}: {line:?}"
            );
        }
        // The bullet itself keeps its own listBullet styling.
        assert!(
            lines
                .iter()
                .any(|line| line.contains("\x1b[38;2;129;162;190m- \x1b[39m")),
            "list bullet style missing: {lines:?}"
        );
    }

    #[test]
    fn quote_html_and_latex_blocks_use_the_quote_color_not_the_default_style() {
        let markdown = Markdown::new(
            "> <div>html</div>\n\n> $$\n> latex\n> $$",
            0,
            0,
            theme(),
            Some(DefaultTextStyle {
                color: Some(Box::new(|text: &str| format!("\x1b[35m{text}\x1b[0m"))),
                ..Default::default()
            }),
            Some(MarkdownOptions {
                render_latex: false,
                ..Default::default()
            }),
        );
        let lines = markdown.render(80);
        for word in ["html", "latex"] {
            let line = lines
                .iter()
                .find(|line| line.contains(word))
                .unwrap_or_else(|| panic!("missing {word} in {lines:?}"));
            assert!(
                line.contains("\x1b[3m"),
                "{word} line should have the quote italic: {line:?}"
            );
            assert!(
                !line.contains("\x1b[35m"),
                "{word} line must not have the default magenta: {line:?}"
            );
        }

        // The same blocks inside a quote with an explicit quote color carry it.
        let theme = theme_with_quote_colors();
        let markdown = Markdown::new(
            "> <div>html</div>\n\n> $$\n> latex\n> $$",
            0,
            0,
            theme,
            Some(DefaultTextStyle {
                color: Some(Box::new(|text: &str| format!("\x1b[35m{text}\x1b[0m"))),
                ..Default::default()
            }),
            Some(MarkdownOptions {
                render_latex: false,
                ..Default::default()
            }),
        );
        let lines = markdown.render(80);
        for word in ["html", "latex"] {
            let line = lines
                .iter()
                .find(|line| line.contains(word))
                .unwrap_or_else(|| panic!("missing {word} in {lines:?}"));
            assert!(
                line.contains("\x1b[38;2;18;52;86m"),
                "{word} line should have the quote color: {line:?}"
            );
            assert!(
                !line.contains("\x1b[35m"),
                "{word} line must not have the default magenta: {line:?}"
            );
        }
    }

    #[test]
    fn top_level_lists_and_blocks_keep_their_default_text_style() {
        let default_style = || DefaultTextStyle {
            color: Some(Box::new(|text: &str| format!("\x1b[35m{text}\x1b[0m"))),
            ..Default::default()
        };
        // Top-level list output is unchanged: the default style prefix is not
        // appended after the list bullet (only quote contexts restore it).
        let lines = Markdown::new("- item", 0, 0, theme(), Some(default_style()), None).render(80);
        assert_eq!(lines[0].trim_end(), "\x1b[36m- \x1b[0m\x1b[35mitem\x1b[0m");

        // Top-level HTML and LaTeX blocks still take the default message style.
        let html = Markdown::new(
            "<div>html</div>",
            0,
            0,
            theme(),
            Some(default_style()),
            None,
        )
        .render(80);
        let html_line = html
            .iter()
            .find(|line| line.contains("html"))
            .expect("html line");
        assert!(html_line.contains("\x1b[35m"), "{html:?}");

        let latex = Markdown::new(
            "$$\nlatex\n$$",
            0,
            0,
            theme(),
            Some(default_style()),
            Some(MarkdownOptions {
                render_latex: false,
                ..Default::default()
            }),
        )
        .render(80);
        let latex_line = latex
            .iter()
            .find(|line| line.contains("latex"))
            .expect("latex line");
        assert!(latex_line.contains("\x1b[35m"), "{latex:?}");
    }

    #[test]
    fn wraps_long_blockquote_lines_and_borders_each_wrapped_line() {
        let markdown = md(
            "> This is a very long blockquote line that should wrap to multiple lines when rendered",
        );
        let lines = plain(&markdown, 30);
        let content: Vec<&String> = lines.iter().filter(|l| !l.is_empty()).collect();
        assert!(content.len() > 1, "Expected multiple wrapped lines");
        for line in &content {
            assert!(
                line.starts_with("│ "),
                "Wrapped line should have quote border: {line:?}"
            );
        }
        let all_text: Vec<&str> = content.iter().map(|s| s.as_str()).collect();
        let all_text = all_text.join(" ");
        assert!(all_text.contains("very long"));
        assert!(all_text.contains("blockquote"));
        assert!(all_text.contains("multiple"));
    }

    #[test]
    fn properly_indents_wrapped_blockquote_lines_with_styling() {
        let markdown = Markdown::new(
            "> This is styled text that is long enough to wrap",
            0,
            0,
            theme(),
            Some(DefaultTextStyle {
                color: Some(Box::new(|text: &str| format!("\x1b[33m{text}\x1b[0m"))),
                italic: true,
                ..Default::default()
            }),
            None,
        );
        let lines = markdown.render(25);
        let plain_lines: Vec<String> = lines
            .iter()
            .map(|l| strip_ansi(l).trim_end().to_string())
            .collect();
        let content: Vec<&String> = plain_lines.iter().filter(|l| !l.is_empty()).collect();
        for line in &content {
            assert!(
                line.starts_with("│ "),
                "Line should have quote border: {line:?}"
            );
        }
        let all_output = lines.join("\n");
        assert!(all_output.contains("\x1b[3m"), "Should have italic");
        assert!(
            !all_output.contains("\x1b[33m"),
            "Should NOT have yellow color from default style"
        );
    }

    #[test]
    fn renders_inline_formatting_inside_blockquotes_and_reapplies_quote_styling() {
        let markdown = md("> Quote with **bold** and `code`");
        let lines = markdown.render(80);
        let plain_lines: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(plain_lines.iter().any(|l| l.starts_with("│ ")));
        let all_plain = plain_lines.join(" ");
        assert!(all_plain.contains("Quote with"));
        assert!(all_plain.contains("bold"));
        assert!(all_plain.contains("code"));
        let all_output = lines.join("\n");
        assert!(all_output.contains("\x1b[1m"), "Should have bold styling");
        assert!(
            all_output.contains("\x1b[33m"),
            "Should have code styling (yellow)"
        );
        assert!(
            all_output.contains("\x1b[3m"),
            "Should have italic from quote styling"
        );
    }

    // ── Headings with inline code ──────────────────────────────────────────

    #[test]
    fn preserves_heading_styling_after_inline_code() {
        let markdown = md("### Why `sourceInfo` should not be optional");
        let joined = markdown.render(80).join("\n");
        assert!(
            joined.contains("\x1b[33m"),
            "Should have yellow for inline code"
        );
        let after_code = joined
            .find("should not be optional")
            .expect("text after inline code");
        let preceding = &joined[after_code.saturating_sub(40)..after_code];
        assert!(
            preceding.contains("\x1b[1m"),
            "Should re-apply bold: {preceding:?}"
        );
        assert!(
            preceding.contains("\x1b[36m"),
            "Should re-apply cyan: {preceding:?}"
        );
    }

    #[test]
    fn preserves_heading_styling_after_inline_code_for_h1() {
        let markdown = md("# Title with `code` inside");
        let joined = markdown.render(80).join("\n");
        let after_code = joined.find("inside").expect("text after inline code");
        let preceding = &joined[after_code.saturating_sub(40)..after_code];
        assert!(
            preceding.contains("\x1b[1m"),
            "Should re-apply bold for h1: {preceding:?}"
        );
        assert!(
            preceding.contains("\x1b[36m"),
            "Should re-apply cyan for h1: {preceding:?}"
        );
        assert!(
            preceding.contains("\x1b[4m"),
            "Should re-apply underline for h1: {preceding:?}"
        );
    }

    #[test]
    fn does_not_leak_h1_underline_into_padding() {
        // Upstream checks xterm buffer cells in the padding region; the
        // equivalent output property: no underline sequence may appear after
        // the last reset that closes the heading content.
        let markdown = md("# Important distinction from `open()`");
        let rendered = markdown.render(80);
        let first = rendered.first().expect("Should render heading line");
        let stripped = strip_ansi(first);
        let content_width = stripped.trim_end().len();
        assert!(content_width > 0, "Should have visible heading content");
        let last_reset = first.rfind("\x1b[0m");
        if let Some(reset_end) = last_reset {
            assert!(
                !first[reset_end..].contains("\x1b[4m"),
                "Underline must not leak into padding: {first:?}"
            );
        }
    }

    #[test]
    fn preserves_heading_styling_after_bold_text() {
        let markdown = md("## Heading with **bold** and more");
        let joined = markdown.render(80).join("\n");
        let after_bold = joined.find("and more").expect("text after bold");
        let preceding = &joined[after_bold.saturating_sub(40)..after_bold];
        assert!(
            preceding.contains("\x1b[1m"),
            "Should re-apply bold for h2: {preceding:?}"
        );
        assert!(
            preceding.contains("\x1b[36m"),
            "Should re-apply cyan for h2: {preceding:?}"
        );
    }

    // ── Strikethrough syntax ───────────────────────────────────────────────

    #[test]
    fn renders_double_tilde_as_strikethrough() {
        let markdown = md("Use ~~strikethrough~~ here");
        let lines = markdown.render(80);
        let joined = lines.join("\n");
        let joined_plain = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("\x1b[9m"),
            "Should apply strikethrough styling"
        );
        assert!(joined_plain.contains("strikethrough"));
        assert!(!joined_plain.contains("~~strikethrough~~"));
    }

    #[test]
    fn keeps_single_tilde_as_plain_text() {
        let markdown = md("Use ~strikethrough~ literally");
        let lines = markdown.render(80);
        let joined = lines.join("\n");
        let joined_plain = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined_plain.contains("~strikethrough~"));
        assert!(
            !joined.contains("\x1b[9m"),
            "Single-tilde text should not use strikethrough"
        );
    }

    #[test]
    fn does_not_strike_whitespace_flanked_or_triple_tilde() {
        // marked's StrictStrikethroughTokenizer edge cases, verified equal in
        // comrak's GFM strikethrough.
        for text in [
            "~~ foo~~",
            "~~foo ~~",
            "~~foo~~~",
            "~~ foo ~~ bar",
            "~~  foo  ~~",
        ] {
            let markdown = md(text);
            let joined = markdown.render(80).join("\n");
            assert!(
                !joined.contains("\x1b[9m"),
                "Should not strike {text:?}: {joined:?}"
            );
        }
    }

    // ── Links ──────────────────────────────────────────────────────────────

    #[test]
    fn does_not_duplicate_url_for_autolinked_emails() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(false));
        let markdown = md("Contact user@example.com for help");
        let lines = markdown.render(80);
        let joined = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("user@example.com"));
        assert!(
            !joined.contains("mailto:"),
            "Should not show mailto: prefix"
        );
        reset_capabilities_cache();
    }

    #[test]
    fn does_not_duplicate_url_for_bare_urls() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(false));
        let markdown = md("Visit https://example.com for more");
        let lines = markdown.render(80);
        let joined = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined.matches("https://example.com").count(), 1);
        reset_capabilities_cache();
    }

    #[test]
    fn shows_url_in_parentheses_when_hyperlinks_not_supported() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(false));
        let markdown = md("[click here](https://example.com)");
        let lines = markdown.render(80);
        let joined = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("click here"));
        assert!(joined.contains("(https://example.com)"));
        reset_capabilities_cache();
    }

    #[test]
    fn shows_mailto_url_in_parentheses_when_hyperlinks_not_supported() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(false));
        let markdown = md("[Email me](mailto:test@example.com)");
        let lines = markdown.render(80);
        let joined = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("Email me"));
        assert!(joined.contains("(mailto:test@example.com)"));
        reset_capabilities_cache();
    }

    #[test]
    fn emits_osc8_hyperlink_sequence_when_terminal_supports_hyperlinks() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(true));
        let markdown = md("[click here](https://example.com)");
        let lines = markdown.render(80);
        let joined = lines.join("");
        assert!(
            joined.contains("\x1b]8;;https://example.com\x1b\\"),
            "OSC 8 open"
        );
        assert!(joined.contains("\x1b]8;;\x1b\\"), "OSC 8 close");
        assert!(joined.contains("click here"));
        assert!(
            !joined.contains("(https://example.com)"),
            "URL should not appear inline"
        );
        reset_capabilities_cache();
    }

    #[test]
    fn uses_osc8_for_mailto_links_when_terminal_supports_hyperlinks() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(true));
        let markdown = md("[Email me](mailto:test@example.com)");
        let joined = markdown.render(80).join("");
        assert!(joined.contains("\x1b]8;;mailto:test@example.com\x1b\\"));
        assert!(joined.contains("\x1b]8;;\x1b\\"));
        reset_capabilities_cache();
    }

    #[test]
    fn uses_osc8_for_bare_urls_when_terminal_supports_hyperlinks() {
        let _guard = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_capabilities(caps(true));
        let markdown = md("Visit https://example.com for more");
        let joined = markdown.render(80).join("");
        assert!(joined.contains("\x1b]8;;https://example.com\x1b\\"));
        assert!(!joined.contains("(https://example.com)"));
        reset_capabilities_cache();
    }

    // ── HTML-like tags in text ─────────────────────────────────────────────

    #[test]
    fn renders_content_with_html_like_tags_as_text() {
        let markdown =
            md("This is text with <thinking>hidden content</thinking> that should be visible");
        let lines = markdown.render(80);
        let joined = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("hidden content") || joined.contains("<thinking>"),
            "Should render HTML-like tags or their content as text"
        );
    }

    #[test]
    fn renders_html_tags_in_code_blocks_correctly() {
        let markdown = md("```html\n<div>Some HTML</div>\n```");
        let lines = markdown.render(80);
        let joined = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("<div>") && joined.contains("</div>"));
    }

    // ── Streaming code fences ──────────────────────────────────────────────

    #[test]
    fn stabilizes_partial_closing_fence_rendering() {
        let cases: &[(&str, &[&str])] = &[
            (
                "```ts\nconst x = 1;\n``",
                &["```ts", "  const x = 1;", "```"],
            ),
            (
                "```md\nnot a closing fence:\n``\n```",
                &["```md", "  not a closing fence:", "  ``", "```"],
            ),
            ("```ts\n``", &["```ts", "", "```"]),
            ("````\n```", &["```", "", "```"]),
            ("~~~~~\n~~~~", &["```", "", "```"]),
            (
                "```md\nnot a closing fence:\n``\n```\n\nafter",
                &[
                    "```md",
                    "  not a closing fence:",
                    "  ``",
                    "```",
                    "",
                    "after",
                ],
            ),
        ];
        for (input, expected) in cases {
            let markdown = md(input);
            assert_eq!(
                plain(&markdown, 80),
                *expected,
                "Unexpected rendering for {input:?}"
            );
        }

        let partial = md("```ts\nconst x = 1;\n``");
        let complete = md("```ts\nconst x = 1;\n```");
        assert_eq!(partial.render(80).len(), complete.render(80).len());
    }

    #[test]
    fn empty_text_renders_single_empty_line() {
        let markdown = md("");
        assert_eq!(markdown.render(80), [""]);
        let whitespace = md("   \n  ");
        assert_eq!(whitespace.render(80), [""]);
    }

    // ── LaTeX math ─────────────────────────────────────────────────────────
    // Ports of the upstream `describe("LaTeX math")` cases (markdown.test.ts
    // @ 4181f66), expectations verified against the upstream renderer.

    #[test]
    fn renders_inline_dollar_and_parenthesis_delimiters() {
        let markdown = md(
            r"A map $\mathbb{C}^3 \to \mathbb{C}^3$, $xy$, $x-y$, $-x$, $\frac{1}{2}$, $\rightarrow$, and \(s \to \infty\).",
        );
        assert_eq!(
            plain(&markdown, 80),
            ["A map ℂ³ → ℂ³, xy, x-y, -x, 1/2, →, and s → ∞."]
        );
    }

    #[test]
    fn renders_display_dollar_delimiters() {
        let markdown = md(r"Before

$$\{3x+2y,\; x \in \{0, \pm 1\}\}$$

after");
        assert_eq!(
            plain(&markdown, 80),
            ["Before", "", "{3x+2y, x ∈ {0, ± 1}}", "", "after"]
        );
    }

    #[test]
    fn renders_display_bracket_delimiters() {
        let markdown = md(r"Before

\[
E \approx \frac{0.1\ \text{lux}}{100\ \text{lm/W}}
\]

after");
        assert_eq!(
            plain(&markdown, 80),
            [
                "Before",
                "",
                "    0.1 lux",
                "E ≈ ────────",
                "    100 lm/W",
                "",
                "after"
            ]
        );
    }

    #[test]
    fn aligns_matrix_rows_with_the_opening_delimiter() {
        let markdown = md(r"Consider the matrix

\[
A=
\begin{pmatrix}
\pi & 0\\
0 & \frac{1}{\pi}
\end{pmatrix}.
\]");
        assert_eq!(
            plain(&markdown, 80),
            [
                "Consider the matrix",
                "",
                "A = ⎛ π │ 0   ⎞",
                "    ⎝ 0 │ 1/π ⎠.",
            ]
        );
    }

    #[test]
    fn renders_lower_limits_beneath_display_operators() {
        let markdown = md(r"\[
\lim_{x\to 0}\frac{\frac{\sin x}{x}-1}{\frac{e^x-1}{x}-1}=0
\]");
        assert_eq!(
            plain(&markdown, 80),
            [
                "     (sin x)/x-1",
                "lim  ─────────── = 0",
                "x→0  (eˣ-1)/x-1"
            ]
        );
    }

    #[test]
    fn renders_math_inside_lists_and_tables() {
        let markdown = md(r"- Formula: $F_1 = u^2$

| Value |
| --- |
| $\mathbb{C}^3$ |");
        assert_eq!(
            plain(&markdown, 80),
            [
                "- Formula: F₁ = u²",
                "",
                "┌───────┐",
                "│ Value │",
                "├───────┤",
                "│ ℂ³    │",
                "└───────┘",
            ]
        );
    }

    #[test]
    fn does_not_treat_currency_shell_variables_or_code_spans_as_math() {
        let source = "Costs $5 and $10 or $8k–$12k; use `$x$`, $HOME, and ${PATH}.";
        let markdown = md(source);
        assert_eq!(
            plain(&markdown, 80),
            ["Costs $5 and $10 or $8k–$12k; use $x$, $HOME, and ${PATH}."]
        );

        let shell_variables = "Paths: $HOME/$USER and $XDG_CONFIG_HOME/$APP_CONFIG";
        let shell_markdown = md(shell_variables);
        assert_eq!(plain(&shell_markdown, 80), [shell_variables]);
    }

    #[test]
    fn preserves_unsupported_and_incomplete_latex() {
        let cases = [
            (
                r"Unknown $x + \unknown{y}$ after",
                "Unknown $x + \\unknown{y}$ after",
            ),
            (r"Streaming $\mathbb{C}^3", "Streaming $\\mathbb{C}^3"),
        ];
        for (source, expected) in cases {
            let markdown = md(source);
            assert_eq!(plain(&markdown, 80), [expected], "source: {source:?}");
        }
    }

    #[test]
    fn preserves_incomplete_backslash_delimiters_while_streaming() {
        let inline = md(r"Map \(\mathbb{C}^3");
        assert_eq!(plain(&inline, 80), [r"Map \(\mathbb{C}^3"]);

        let display = md("\\[\nx^2");
        assert_eq!(plain(&display, 80), ["\\[", "x^2"]);
    }

    #[test]
    fn rewrites_only_lone_operator_lines_inside_display_blocks() {
        let cases: &[(&str, &str)] = &[
            // Lone operator lines inside a display block → same-length `.`.
            ("$$\nx\n=\ny\n$$", "$$\nx\n.\ny\n$$"),
            ("\\[\nx\n-\ny\n\\]", "\\[\nx\n.\ny\n\\]"),
            ("  $$\n  ===  \n  $$", "  $$\n  ...  \n  $$"),
            // Outside any block: setext headings / thematic breaks intact.
            ("Para\n=", "Para\n="),
            ("Para\n---", "Para\n---"),
            // Self-contained one-liners open no block state.
            ("$$x$$\n\nPara\n=", "$$x$$\n\nPara\n="),
            ("\\[x\\]\n\nPara\n-", "\\[x\\]\n\nPara\n-"),
            // Fenced code content is never rewritten.
            ("```text\n$$\n=\n$$\n```", "```text\n$$\n=\n$$\n```"),
            // No delimiters at all: fast path, byte-identical.
            ("a\n=\nb", "a\n=\nb"),
        ];
        for (source, expected) in cases {
            let rewritten = rewrite_setext_lone_operators(source);
            assert_eq!(&rewritten, expected, "source: {source:?}");
            assert_eq!(rewritten.len(), source.len(), "source: {source:?}");
        }
    }

    #[test]
    fn renders_display_latex_with_lone_setext_operator_lines() {
        // Without the shadow-source rewrite, CommonMark turns the lone `=`
        // line into a setext underline and cuts the block into a Heading +
        // Paragraph before the LaTeX recognizer runs.
        let dollar = md("$$\nx + y\n=\nz\n$$");
        assert_eq!(plain(&dollar, 80), ["x + y = z"]);

        let dash = md("$$\nx + y\n-\nz\n$$");
        assert_eq!(plain(&dash, 80), ["x + y - z"]);

        let bracket = md("\\[\nx\n-\ny\n\\]");
        assert_eq!(plain(&bracket, 80), ["x - y"]);

        // Indented + trailing whitespace underline runs are rewritten too.
        let padded = md("$$\nx\n  =  \ny\n$$");
        assert_eq!(plain(&padded, 80), ["x = y"]);

        // A list after the block still renders (lone `-` did not leak out).
        let with_list = md("$$\nx\n=\ny\n$$\n\n- item");
        assert_eq!(plain(&with_list, 80), ["x = y", "", "- item"]);
    }

    #[test]
    fn keeps_setext_headings_outside_display_latex() {
        let heading = md("Paragraph text\n=");
        assert_eq!(plain(&heading, 80), ["Paragraph text"]);

        let dash_heading = md("Paragraph text\n---");
        assert_eq!(plain(&dash_heading, 80), ["Paragraph text"]);

        // `$$x$$` closes within its own line: the following lone `=` is
        // outside any display block and still forms a setext heading.
        let after_one_liner = md("$$x$$\n\nParagraph\n=");
        assert_eq!(plain(&after_one_liner, 80), ["x", "", "Paragraph"]);
    }

    #[test]
    fn does_not_rewrite_setext_lines_inside_code_fences() {
        let source = "```text\n$$\nx\n=\ny\n$$\n```";
        let markdown = md(source);
        assert_eq!(
            plain(&markdown, 80),
            ["```text", "  $$", "  x", "  =", "  y", "  $$", "```"]
        );
    }

    #[test]
    fn leaves_lone_operator_blocks_unrewritten_when_latex_disabled() {
        // With rendering off the raw text is echoed from comrak node
        // values, so the shadow source is skipped and the pre-fix
        // setext-splitting behavior is preserved.
        let markdown = Markdown::new(
            "$$\nx + y\n=\nz\n$$",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                render_latex: false,
                ..Default::default()
            }),
        );
        assert_eq!(plain(&markdown, 80), ["$$", "x + y", "", "z", "$$"]);
    }

    #[test]
    fn streams_display_latex_with_lone_operator_line() {
        // Token-by-token append: every prefix must render without panicking
        // (pending fallback), and the closed block renders the math.
        let mut received = String::new();
        for piece in ["$$", "\nx", " + y", "\n=", "\nz", "\n$$"] {
            received.push_str(piece);
            let _ = plain(&md(&received), 80);
        }
        assert_eq!(plain(&md(&received), 80), ["x + y = z"]);
    }

    #[test]
    fn does_not_render_latex_inside_escaped_delimiters_or_code_fences() {
        let source = "Escaped \\$x-y\\$.\n\n```text\n$\\mathbb{C}^3$\n```";
        let markdown = md(source);
        assert_eq!(
            plain(&markdown, 80),
            ["Escaped $x-y$.", "", "```text", "  $\\mathbb{C}^3$", "```"]
        );
    }

    #[test]
    fn allows_latex_rendering_to_be_disabled() {
        let markdown = Markdown::new(
            r"$$
\widetilde Y_{sf}
=
(1-w_{sf})\mu_{sf}^{\mathrm{MAR}}
$$

Inline \(A_{sf}\)",
            0,
            0,
            theme(),
            None,
            Some(MarkdownOptions {
                render_latex: false,
                ..Default::default()
            }),
        );
        assert_eq!(
            plain(&markdown, 80),
            // Two pre-existing rpi deltas in the latex-disabled path (not
            // part of #8827): a lone `=` line after text is consumed by
            // comrak's setext-heading rule (upstream dumps it raw), and an
            // unclosed `\(...)` inline opener is unwrapped to `(...)`.
            [
                "$$",
                r"\widetilde Y_{sf}",
                "",
                r"(1-w_{sf})\mu_{sf}^{\mathrm{MAR}}",
                "$$",
                "",
                "Inline (A_{sf})"
            ]
        );
    }

    #[test]
    fn switches_from_raw_to_rendered_math_when_a_streamed_delimiter_closes() {
        let mut markdown = md(r"Map $\mathbb{C}^3");
        assert_eq!(plain(&markdown, 80), [r"Map $\mathbb{C}^3"]);
        markdown.set_text(r"Map $\mathbb{C}^3$");
        assert_eq!(plain(&markdown, 80), ["Map ℂ³"]);
    }

    #[test]
    fn splits_paragraphs_at_mid_paragraph_display_math() {
        let markdown = md("text\n$$x^2+1$$\nmore");
        assert_eq!(plain(&markdown, 80), ["text", "", "x²+1", "", "more"]);

        let markdown = md("$$x^2+1$$\nafter");
        assert_eq!(plain(&markdown, 80), ["x²+1", "", "after"]);
    }

    #[test]
    fn renders_math_inside_blockquotes_and_headings() {
        let markdown = md("> quote $x^2$");
        assert_eq!(plain(&markdown, 80), ["│ quote x²"]);

        let markdown = md("# Head $x^2$");
        assert_eq!(plain(&markdown, 80), ["Head x²"]);
    }

    #[test]
    fn latex_output_contains_no_pua_markers() {
        let markdown = md(r"$$
\begin{pmatrix}a & b \\ c & d\end{pmatrix}
$$");
        let output = markdown.render(80).join("\n");
        for marker in '\u{f0000}'..='\u{f0005}' {
            assert!(
                !output.contains(marker),
                "PUA marker leaked: {:#x}",
                marker as u32
            );
        }
    }

    #[test]
    fn render_latex_option_change_invalidates_cache() {
        let mut markdown = md(r"Map $\mathbb{C}^3$");
        assert_eq!(plain(&markdown, 80), ["Map ℂ³"]);
        // No invalidate(): the cache key must include the render_latex flag.
        markdown.options.render_latex = false;
        assert_eq!(plain(&markdown, 80), [r"Map $\mathbb{C}^3$"]);
    }

    fn render(text: &str) -> Vec<String> {
        Markdown::new(text, 0, 0, theme(), None, None)
            .render(80)
            .into_iter()
            .map(|line| line.trim_end().to_string())
            .collect()
    }

    /// #10730/#10154: emphasis delimited next to CJK punctuation.
    #[test]
    fn renders_emphasis_delimited_next_to_cjk_punctuation() {
        assert_eq!(
            render("**这是测试。**后面"),
            ["\x1b[1m这是测试。\x1b[22m后面"]
        );
        assert_eq!(
            render("**一句话说清：**一台机器"),
            ["\x1b[1m一句话说清：\x1b[22m一台机器"]
        );
        assert_eq!(
            render("**要点到此为止。**20 小时"),
            ["\x1b[1m要点到此为止。\x1b[22m20 小时"]
        );
        assert_eq!(render("字**「引用」**字"), ["字\x1b[1m「引用」\x1b[22m字"]);
        assert_eq!(render("*斜体。*后面"), ["\x1b[3m斜体。\x1b[23m后面"]);
    }

    /// CommonMark flanking rules still apply to non-CJK punctuation.
    #[test]
    fn keeps_commonmark_flanking_rules_for_non_cjk_text() {
        assert_eq!(render("**end.**Then next"), ["**end.**Then next"]);
    }

    /// Code spans keep literal delimiters (the fallback only styles text).
    #[test]
    fn code_spans_keep_literal_delimiters() {
        assert_eq!(
            render("`**这是测试。**`"),
            ["\x1b[33m**这是测试。**\x1b[0m"]
        );
    }

    #[test]
    fn html_comments_leave_no_text_or_extra_block_gap() {
        assert_eq!(plain(&md("a <!-- hidden --> b"), 80), ["a b"]);
        assert_eq!(plain(&md("<!-- streamed"), 80), [""]);
        assert_eq!(
            plain(&md("before\n\n<!-- hidden -->\n\nafter"), 80),
            ["before", "", "after"]
        );
        assert_eq!(plain(&md("<!-- first -->\n\nafter"), 80), ["after"]);
        assert_eq!(plain(&md("before\n\n<!-- last -->"), 80), ["before"]);
        assert_eq!(plain(&md("<span>keep</span>"), 80), ["<span>keep</span>"]);
    }

    #[test]
    fn bare_urls_stop_before_cjk_punctuation_but_explicit_links_do_not() {
        let _guard = TEST_CAPS_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        set_capabilities(caps(true));
        let linked = md("https://example.com/path，next").render(120).join("\n");
        assert!(
            linked.contains("\x1b]8;;https://example.com/path\x1b\\"),
            "{linked:?}"
        );
        assert!(linked.contains("path\x1b[24m"), "{linked:?}");
        assert!(linked.contains("，next"), "{linked:?}");
        assert!(
            !linked.contains("\x1b]8;;https://example.com/path，"),
            "{linked:?}"
        );
        let explicit = md("[label](https://example.com/，next)")
            .render(120)
            .join("\n");
        assert!(
            explicit.contains("https://example.com/%EF%BC%8Cnext")
                || explicit.contains("https://example.com/，next")
        );
        reset_capabilities_cache();
    }

    #[test]
    fn overwide_display_math_falls_back_to_raw_source() {
        let math = r"$$\begin{matrix}a&b\\c&d\end{matrix}$$";
        let wide = plain(&md(math), 80).join("\n");
        let narrow = plain(&md(math), 3).join("\n");
        assert!(
            !wide.contains("\\begin{matrix}"),
            "wide={wide:?}; narrow={narrow:?}"
        );
        assert_eq!(
            narrow.replace('\n', ""),
            math,
            "wide={wide:?}; narrow={narrow:?}"
        );
    }

    #[test]
    fn narrow_blockquotes_drop_the_border() {
        assert_eq!(plain(&md("> xy"), 2), ["xy"]);
        assert_eq!(plain(&md("> xy"), 3), ["│ x", "│ y"]);
    }

    #[test]
    fn stable_blocks_are_not_rerendered_after_set_text() {
        reset_block_render_count();
        let mut markdown = md("first\n\nsecond");
        markdown.render(80);
        let initial = block_render_count();
        assert_eq!(initial, 3, "paragraph + space + paragraph");

        // Only the changed top-level block is converted/wrapped again; the
        // unchanged block and the synthesized space come from the previous
        // generation.
        markdown.set_text("first\n\nsecond changed");
        markdown.render(80);
        assert_eq!(block_render_count(), initial + 1);

        // A width change re-wraps every block (the highlighted code, if any,
        // would still be reused).
        markdown.render(40);
        assert_eq!(block_render_count(), initial + 1 + 3);
    }

    #[test]
    fn set_text_with_the_same_text_keeps_the_revision_and_frame_cache() {
        let mut markdown = md("hello");
        let revision = markdown.cache_revision().expect("revision");
        markdown.render(80);
        reset_block_render_count();

        markdown.set_text("hello");
        assert_eq!(markdown.cache_revision(), Some(revision));
        markdown.render(80);
        assert_eq!(
            block_render_count(),
            0,
            "an unchanged slot must keep its frame and block caches"
        );
    }

    // ── V110-05: streaming highlighter of the active code block ─────────────

    /// Whole-block function shared by the theme hook and the test double.
    type WholeBlockFn = Arc<dyn Fn(&str, Option<&str>) -> Vec<String> + Send + Sync>;

    /// Shared record of a [`RecordingStreaming`] test double.
    #[derive(Default)]
    struct StreamingRecord {
        /// (lang, code) of every `highlight` call, in order.
        calls: std::sync::Mutex<Vec<(Option<String>, String)>>,
        dropped: std::sync::atomic::AtomicBool,
        fallbacks: std::sync::atomic::AtomicUsize,
    }

    /// `StreamingCodeHighlighter` test double: records every call, delegates
    /// to the same whole-block function as the theme's `highlight_code`, and
    /// reports its own `Drop`.
    struct RecordingStreaming {
        record: Arc<StreamingRecord>,
        whole_block: WholeBlockFn,
    }

    impl Drop for RecordingStreaming {
        fn drop(&mut self) {
            self.record
                .dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl StreamingCodeHighlighter for RecordingStreaming {
        fn highlight(&mut self, code: &str, lang: Option<&str>) -> Arc<[String]> {
            self.record
                .calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((lang.map(str::to_string), code.to_string()));
            // The trait contract: a trailing newline marks the last line
            // complete and is not part of the rendered lines.
            let body = code.strip_suffix('\n').unwrap_or(code);
            (self.whole_block)(body, lang).into()
        }

        fn fell_back(&self) -> bool {
            self.record
                .fallbacks
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
        }
    }

    /// Theme with a recording `highlight_code` and a recording streaming
    /// highlighter factory (V110-05 wiring tests).
    fn streaming_markdown(calls: &HighlightCalls, record: &Arc<StreamingRecord>) -> Markdown {
        let whole_block: WholeBlockFn = Arc::new(|code: &str, _lang: Option<&str>| {
            code.split('\n').map(|line| format!("HL({line})")).collect()
        });
        let mut theme = MarkdownTheme::identity();
        theme.highlight_code = Some(Box::new({
            let calls = Arc::clone(calls);
            let whole_block = Arc::clone(&whole_block);
            move |code: &str, lang: Option<&str>| {
                calls
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((lang.map(str::to_string), code.to_string()));
                whole_block(code, lang)
            }
        }));
        theme.streaming_highlighter = Some(Box::new({
            let record = Arc::clone(record);
            let whole_block = Arc::clone(&whole_block);
            move || {
                Box::new(RecordingStreaming {
                    record: Arc::clone(&record),
                    whole_block: Arc::clone(&whole_block),
                })
            }
        }));
        let mut markdown = Markdown::new("", 0, 0, Arc::new(theme), None, None);
        markdown.set_streaming_highlight_enabled(true);
        markdown
    }

    fn streaming_calls(record: &StreamingRecord) -> Vec<(Option<String>, String)> {
        record
            .calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[test]
    fn active_code_block_streams_through_the_state_and_releases_on_close() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);

        markdown.set_text("```rust\nfn");
        let frame = plain(&markdown, 80);
        assert_eq!(
            streaming_calls(&record),
            vec![(Some("rust".into()), "fn".into())]
        );
        assert!(
            calls.lock().unwrap().is_empty(),
            "the active block must not run the whole-block path"
        );
        assert!(markdown.has_streaming_highlight_state());

        markdown.set_text("```rust\nfn main() {}\n");
        let frame2 = plain(&markdown, 80);
        assert_eq!(streaming_calls(&record).len(), 2);
        // The fenced literal keeps its trailing newline: the last line is
        // complete in the frame the newline arrives.
        assert_eq!(streaming_calls(&record)[1].1, "fn main() {}\n");
        assert!(calls.lock().unwrap().is_empty());
        assert!(frame2.iter().any(|line| line.contains("HL(fn main() {})")));

        // The closing fence completes the block: the state serves this last
        // frame, then is dropped; the final lines stay cached for V19-04.
        markdown.set_text("```rust\nfn main() {}\n```\n");
        let frame3 = plain(&markdown, 80);
        assert_eq!(streaming_calls(&record).len(), 3);
        assert!(
            !markdown.has_streaming_highlight_state(),
            "closed block releases the state"
        );
        assert!(record.dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            calls.lock().unwrap().is_empty(),
            "the closing frame is still incremental"
        );

        // A resize of the closed block is served from `highlighted_code`.
        let frame4 = plain(&markdown, 40);
        assert_eq!(calls.lock().unwrap().len(), 0);
        assert_eq!(streaming_calls(&record).len(), 3);
        assert!(!markdown.has_streaming_highlight_state());
        assert!(frame4.iter().any(|line| line.contains("HL(fn main() {})")));
        assert!(frame3.iter().any(|line| line.contains("HL(fn main() {})")));
        assert!(frame.iter().any(|line| line.contains("HL(fn)")));
    }

    #[test]
    fn streaming_output_is_byte_identical_to_the_whole_block_path() {
        // Every frame of the streamed document equals the same document
        // rendered by a theme without a streaming highlighter.
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut streaming = streaming_markdown(&calls, &record);
        let mut whole = counting_markdown(Arc::new(std::sync::Mutex::new(Vec::new())));
        let frames = [
            "```rust\n",
            "```rust\nfn",
            "```rust\nfn main() {",
            "```rust\nfn main() {\n    let x",
            "```rust\nfn main() {\n    let x = 1;\n",
            "```rust\nfn main() {\n    let x = 1;\n}\n``",
            "```rust\nfn main() {\n    let x = 1;\n}\n```",
            "```rust\nfn main() {\n    let x = 1;\n}\n```\n\nAfter.\n",
        ];
        for (i, text) in frames.iter().enumerate() {
            for width in [80, 40] {
                streaming.set_text(*text);
                whole.set_text(*text);
                assert_eq!(
                    streaming.render(width),
                    whole.render(width),
                    "frame {i} at {width}"
                );
            }
        }
    }

    #[test]
    fn trimmed_trailing_newline_commits_the_last_line_when_it_completes() {
        // The assistant component trims the message text (`text.trim()`,
        // assistant-message.ts:155-158), so the active block's last line
        // never carries its newline. The owner reports the trimmed newline;
        // the highlighter then sees `line\n` and commits the line in the
        // frame the newline arrived — one parse per line instead of open +
        // committed one frame later — while the rendered lines stay those of
        // the trimmed text.
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        let mut whole = counting_markdown(Arc::new(std::sync::Mutex::new(Vec::new())));
        markdown.set_source_trailing_newline_trimmed(true);
        // The fence-only first frame: the trimmed newline closed the fence
        // line, the block has no content line yet.
        markdown.set_text("```rust");
        markdown.set_source_trailing_newline_trimmed(false);
        whole.set_text("```rust");
        assert_eq!(markdown.render(80), whole.render(80));
        assert_eq!(
            streaming_calls(&record),
            vec![(Some("rust".into()), String::new())]
        );
        markdown.set_source_trailing_newline_trimmed(true);
        for text in [
            "```rust\nfn",
            "```rust\nfn main() {}\nlet x",
            "```rust\nfn main() {}\nlet x = 1;\nlet y",
        ] {
            markdown.set_text(text);
            whole.set_text(text);
            assert_eq!(markdown.render(80), whole.render(80), "{text:?}");
        }
        let state_calls = streaming_calls(&record);
        assert_eq!(state_calls.len(), 4);
        assert_eq!(
            state_calls[1..]
                .iter()
                .map(|(_, code)| code.as_str())
                .collect::<Vec<_>>(),
            [
                "fn\n",
                "fn main() {}\nlet x\n",
                "fn main() {}\nlet x = 1;\nlet y\n"
            ],
            "every frame's last line is complete in the message"
        );
        // The closing frame: the literal already ends with the newline, no
        // addition; the trimmed text renders identically.
        markdown.set_text("```rust\nfn main() {}\nlet x = 1;\nlet y\n```\n");
        whole.set_text("```rust\nfn main() {}\nlet x = 1;\nlet y\n```\n");
        assert_eq!(markdown.render(80), whole.render(80));
        assert_eq!(streaming_calls(&record).len(), 5);
        assert!(!markdown.has_streaming_highlight_state());
    }

    #[test]
    fn finished_message_with_unclosed_fence_keeps_no_parser_state() {
        // R1.5.4: a message that stopped streaming while its last block is
        // still an open fence must not keep parser state. The owner disables
        // the streaming highlight when `is_streaming` ends; the state goes at
        // once, rendering stays byte-identical, and a slot that streams again
        // (a message continuing after a tool call) cold-starts a new state.
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        let mut whole = counting_markdown(Arc::new(std::sync::Mutex::new(Vec::new())));
        markdown.set_source_trailing_newline_trimmed(true);
        markdown.set_text("```rust\nfn a() {}\nfn b");
        whole.set_text("```rust\nfn a() {}\nfn b");
        assert_eq!(markdown.render(80), whole.render(80));
        assert!(markdown.has_streaming_highlight_state());
        // Streaming ends with the fence still open.
        markdown.set_streaming_highlight_enabled(false);
        assert!(
            !markdown.has_streaming_highlight_state(),
            "a finished message keeps no parser state"
        );
        assert!(record.dropped.load(std::sync::atomic::Ordering::SeqCst));
        markdown.set_text("```rust\nfn a() {}\nfn b() {}");
        whole.set_text("```rust\nfn a() {}\nfn b() {}");
        assert_eq!(markdown.render(80), whole.render(80));
        assert!(!markdown.has_streaming_highlight_state());
        assert_eq!(
            streaming_calls(&record).len(),
            1,
            "no state is created while disabled"
        );
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "the block is served by the whole-block path"
        );
        // The message streams again: a fresh state cold-starts for the open block.
        markdown.set_streaming_highlight_enabled(true);
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\nfn c");
        whole.set_text("```rust\nfn a() {}\nfn b() {}\nfn c");
        assert_eq!(markdown.render(80), whole.render(80));
        assert!(markdown.has_streaming_highlight_state());
        assert_eq!(streaming_calls(&record).len(), 2);
        assert_eq!(
            record.fallbacks.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn streaming_highlight_is_opt_in_and_off_by_default() {
        // Only the component that knows it is streaming opts in; every other
        // Markdown built with the interactive theme keeps the V19-04 path.
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        markdown.set_streaming_highlight_enabled(false);
        markdown.set_text("```rust\nfn");
        let _ = plain(&markdown, 80);
        assert!(streaming_calls(&record).is_empty());
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(!markdown.has_streaming_highlight_state());
    }

    #[test]
    fn closing_fence_indentation_follows_commonmark() {
        // Up to three spaces of indentation still close the block; four or
        // more make the line content (and the probe counts it as open).
        assert!(code_block_is_closed("```rust\na\n```"));
        assert!(code_block_is_closed("```rust\na\n   ```"));
        assert!(code_block_is_closed("```rust\na\n```   "));
        assert!(!code_block_is_closed("```rust\na\n    ```"));
        assert!(!code_block_is_closed("```rust\na\n```x"));
    }

    #[test]
    fn stable_code_blocks_never_touch_the_streaming_state() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        // First block closed and stable, second block open and streaming.
        markdown.set_text("```rust\nfn a() {}\n```\n\n```rust\nfn b");
        let _ = plain(&markdown, 80);
        let state_calls = streaming_calls(&record);
        assert_eq!(state_calls, vec![(Some("rust".into()), "fn b".into())]);
        let whole = calls.lock().unwrap().clone();
        assert_eq!(whole, vec![(Some("rust".into()), "fn a() {}".into())]);

        // Resize re-renders both blocks: the stable one from `highlighted_code`,
        // the active one through the state with its unchanged code.
        let _ = plain(&markdown, 40);
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "stable block must not re-highlight"
        );
        assert_eq!(streaming_calls(&record).len(), 2);
        assert_eq!(streaming_calls(&record)[1].1, "fn b");

        markdown.set_text("```rust\nfn a() {}\n```\n\n```rust\nfn b() {}\n");
        let _ = plain(&markdown, 40);
        assert_eq!(streaming_calls(&record).len(), 3);
        assert_eq!(streaming_calls(&record)[2].1, "fn b() {}\n");
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn closing_fence_with_following_text_releases_the_state_in_the_same_frame() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        markdown.set_text("```rust\nfn");
        let _ = plain(&markdown, 80);
        assert!(markdown.has_streaming_highlight_state());
        // The Mermaid replay's last delta: closing fence and a paragraph.
        markdown.set_text("```rust\nfn\n```\nAfter the diagram.\n");
        let _ = plain(&markdown, 80);
        assert_eq!(
            streaming_calls(&record).len(),
            2,
            "the closing frame is still served incrementally"
        );
        assert_eq!(streaming_calls(&record)[1].1, "fn\n");
        assert!(!markdown.has_streaming_highlight_state());
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn stream_moving_on_to_a_paragraph_releases_the_state() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        markdown.set_text("```rust\nfn");
        let _ = plain(&markdown, 80);
        assert!(markdown.has_streaming_highlight_state());
        // A transform-style rewrite that turns the active code block into a
        // paragraph (Mermaid art): the last block is not a code block, so
        // the stale state is released and never rebuilt for it.
        markdown.set_text("Some paragraph instead.\n");
        let _ = plain(&markdown, 80);
        assert!(!markdown.has_streaming_highlight_state());
        assert!(record.dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(streaming_calls(&record).len(), 1);
    }

    #[test]
    fn non_prefix_set_text_and_invalidate_release_the_state() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        markdown.set_text("```rust\nfn a");
        let _ = plain(&markdown, 80);
        assert!(markdown.has_streaming_highlight_state());
        // Append-only text keeps it.
        markdown.set_text("```rust\nfn a() {}");
        let _ = plain(&markdown, 80);
        assert!(markdown.has_streaming_highlight_state());
        assert!(!record.dropped.load(std::sync::atomic::Ordering::SeqCst));
        // A non-prefix rewrite drops it before the next render.
        markdown.set_text("```python\ndef a():\n    pass");
        assert!(!markdown.has_streaming_highlight_state());
        assert!(record.dropped.load(std::sync::atomic::Ordering::SeqCst));
        let _ = plain(&markdown, 80);
        assert!(
            markdown.has_streaming_highlight_state(),
            "the new active block cold-starts a fresh state"
        );
        assert_eq!(streaming_calls(&record).len(), 3);
        assert_eq!(
            streaming_calls(&record)[2],
            (Some("python".into()), "def a():\n    pass".into())
        );
        // `invalidate()` (theme generation change) drops it as well; the next
        // render rebuilds the active block from a fresh state (a cold start
        // through the state, never a counted fallback).
        markdown.invalidate();
        assert!(!markdown.has_streaming_highlight_state());
        let _ = plain(&markdown, 80);
        assert!(
            calls.lock().unwrap().is_empty(),
            "the only code block is the active one: no whole-block run at all"
        );
        assert_eq!(
            streaming_calls(&record).len(),
            4,
            "the active block cold-starts again"
        );
        assert_eq!(
            streaming_calls(&record)[3],
            (Some("python".into()), "def a():\n    pass".into())
        );
        assert_eq!(
            record.fallbacks.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn streaming_state_is_not_created_for_themes_without_a_factory() {
        // `counting_markdown` has `highlight_code` but no factory: the
        // whole-block path serves every frame (unchanged V19-04 behavior).
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut markdown = counting_markdown(Arc::clone(&calls));
        markdown.set_text("```rust\nfn");
        let _ = plain(&markdown, 80);
        markdown.set_text("```rust\nfn main() {}\n");
        let _ = plain(&markdown, 80);
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert!(!markdown.has_streaming_highlight_state());
    }

    #[test]
    fn nested_code_blocks_of_the_active_list_do_not_fall_back_or_steal() {
        // A streaming list item with two code blocks: the first nested block
        // is closed, so it keeps the whole-block path (and its cache entry);
        // the second (open) block owns the fresh state. Never a fallback.
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = streaming_markdown(&calls, &record);
        markdown.set_text("- item\n\n  ```rust\n  fn a() {}\n  ```\n\n  ```rust\n  fn b");
        let _ = plain(&markdown, 80);
        let state_calls = streaming_calls(&record);
        assert_eq!(state_calls.len(), 1);
        assert!(state_calls[0].1.contains("fn b"), "{state_calls:?}");
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "the first nested block uses the whole-block path"
        );
        assert_eq!(
            record.fallbacks.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(markdown.has_streaming_highlight_state());
    }

    #[test]
    fn active_code_block_lines_match_the_judgment_derivation() {
        // V110-05 probe: the complete-line count of the last code block must
        // equal `judge.py::_split_fences` (every line between the fences
        // except the still-open last line of the source).
        let cases: &[(&str, u64, bool)] = &[
            ("```rust", 0, false),
            ("```rust\n", 0, false),
            ("```rust\nfn", 0, false),
            ("```rust\nfn\n", 1, false),
            ("```rust\na\nb", 1, false),
            ("```rust\na\nb\n``", 2, false),
            ("```rust\na\nb\n```", 2, true),
            ("```rust\na\nb\n```\n", 2, true),
            ("```rust\na\nb\n```\n\nAfter.\n", 2, true),
            // Tilde fences: comrak closes them like backtick fences (the
            // judgment script derives backtick fences only).
            ("~~~sh\necho\n", 1, false),
            ("~~~sh\necho\n~~~\n", 1, true),
            ("````md\n```\ninner\n```\n````\n", 3, true),
            // Nested in a list item whose content column is 4: comrak judges
            // the closing fence relative to the container and closes the block.
            ("- a\n\n    ```rust\n    fn a() {}\n    ```\n", 1, true),
            ("- a\n\n    ```rust\n    fn a() {}\n", 1, false),
        ];
        for &(text, expected_lines, expected_closed) in cases {
            let index = LineIndex::build(text);
            let arena = Arena::new();
            let root = parse_document(&arena, text, &parser_options());
            let last = root
                .descendants()
                .filter(|node| matches!(node.data.borrow().value, NodeValue::CodeBlock(_)))
                .last()
                .expect("a code block");
            let sp = last.data.borrow().sourcepos;
            let NodeValue::CodeBlock(block) = &last.data.borrow().value else {
                unreachable!()
            };
            // The renderer's source of truth is comrak's flag; the text
            // derivation is the oracle it is checked against.
            let closed = block.fenced && block.closed;
            assert_eq!(closed, expected_closed, "closed for {text:?}");
            if !text.starts_with("- ") {
                // The text oracle agrees on top-level blocks; inside a
                // container the slice's closing line keeps the container's
                // indentation, which the absolute-indent oracle counts
                // against the three-space rule (comrak judges relative to
                // the container) — that is why the renderer reads the flag.
                assert_eq!(
                    code_block_is_closed(node_slice(text, &index, sp)),
                    expected_closed,
                    "text oracle for {text:?}"
                );
            }
            assert_eq!(
                active_code_block_lines(text, &index, sp, true, closed, false),
                expected_lines,
                "complete lines for {text:?}"
            );
        }
    }

    // ── V110-06: active-block line cache, segment assembly, borrowed keys ──

    fn wrapped_token_lines() -> usize {
        WRAPPED_TOKEN_LINES.with(std::cell::Cell::get)
    }

    /// Largest byte index `<= at` that is a char boundary of `text`.
    fn floor_char_boundary(text: &str, at: usize) -> usize {
        let mut at = at.min(text.len());
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    fn reset_wrapped_token_lines() {
        WRAPPED_TOKEN_LINES.with(|count| count.set(0));
    }

    fn rewrapped_complete_lines() -> usize {
        REWRAPPED_COMPLETE_LINES.with(std::cell::Cell::get)
    }

    fn reset_rewrapped_complete_lines() {
        REWRAPPED_COMPLETE_LINES.with(|count| count.set(0));
    }

    fn materialized_line_bytes() -> usize {
        MATERIALIZED_LINE_BYTES.with(std::cell::Cell::get)
    }

    fn reset_materialized_line_bytes() {
        MATERIALIZED_LINE_BYTES.with(|count| count.set(0));
    }

    fn block_key_allocations() -> usize {
        BLOCK_KEY_ALLOCATIONS.with(std::cell::Cell::get)
    }

    fn reset_block_key_allocations() {
        BLOCK_KEY_ALLOCATIONS.with(|count| count.set(0));
    }

    /// Theme whose `highlight_code` colors every line (ANSI injection) and
    /// whose streaming highlighter is the V110-05 recording double over the
    /// same whole-block function.
    fn ansi_streaming_markdown(record: &Arc<StreamingRecord>, streaming: bool) -> Markdown {
        let whole_block: WholeBlockFn = Arc::new(|code: &str, _lang: Option<&str>| {
            code.split('\n')
                .map(|line| format!("\x1b[38;2;1;2;3m{line}\x1b[0m"))
                .collect()
        });
        let mut theme = MarkdownTheme::identity();
        theme.highlight_code = Some(Box::new({
            let whole_block = Arc::clone(&whole_block);
            move |code: &str, lang: Option<&str>| whole_block(code, lang)
        }));
        theme.streaming_highlighter = Some(Box::new({
            let record = Arc::clone(record);
            let whole_block = Arc::clone(&whole_block);
            move || {
                Box::new(RecordingStreaming {
                    record: Arc::clone(&record),
                    whole_block: Arc::clone(&whole_block),
                })
            }
        }));
        let mut markdown = Markdown::new("", 1, 0, Arc::new(theme), None, None);
        markdown.set_streaming_highlight_enabled(streaming);
        markdown
    }

    /// The frames of a code block streaming under the line cache (the flag
    /// on) must equal the same frames laid out whole (the flag off), through
    /// wraps, CJK/emoji, tabs, ANSI-styled lines, resizes, a background
    /// style, `invalidate()` and the frames after the stream moved on.
    #[test]
    fn line_cache_output_is_byte_identical_to_the_whole_block_layout() {
        let long = format!("let x = {};", "a".repeat(150));
        let lines = [
            "fn main() {".to_string(),
            "    let s = \"中文注释 🦀 crème\"; // 组合字符 e\u{301}".to_string(),
            "\tlet tab = 1;\t// tabbed".to_string(),
            long.clone(),
            "    // https://example.com/very/long/unbroken/url/path/that/wraps?query=1&other=2"
                .to_string(),
            "}".to_string(),
        ];
        // Frames: the fence, every line first half-arrived then complete,
        // the closing fence, a paragraph after the block, and finally a
        // non-prefix rewrite of the whole document (the slot must not leak).
        let mut frames: Vec<String> = vec!["```rust".to_string(), "```rust\n".to_string()];
        let mut text = String::from("```rust\n");
        for line in &lines {
            let half = line.len() / 2;
            let half = floor_char_boundary(line, half);
            frames.push(format!("{text}{}", &line[..half]));
            text.push_str(line);
            text.push('\n');
            frames.push(text.clone());
        }
        frames.push(format!("{text}```"));
        frames.push(format!("{text}````"));
        frames.push(format!("{text}```\n"));
        frames.push(format!("{text}````\n"));
        frames.push(format!("{text}```\n\nAfter the block: 段落 🦀.\n"));
        frames.push(format!("{text}```\n\nAfter the block: 段落 🦀.\n\nmore"));
        frames.push("```rust\nfn other() {}\n```".to_string());

        for bg in [false, true] {
            let bg_style = || {
                bg.then(|| DefaultTextStyle {
                    bg_color: Some(Box::new(|text: &str| {
                        format!("\x1b[48;2;9;9;9m{text}\x1b[0m")
                    })),
                    ..Default::default()
                })
            };
            let cached_record = Arc::new(StreamingRecord::default());
            let whole_record = Arc::new(StreamingRecord::default());
            let mut cached = ansi_streaming_markdown(&cached_record, true);
            let mut whole = ansi_streaming_markdown(&whole_record, false);
            cached.default_text_style = bg_style();
            whole.default_text_style = bg_style();
            for (index, frame) in frames.iter().enumerate() {
                cached.set_text(frame.clone());
                whole.set_text(frame.clone());
                for width in [80usize, 40, 120] {
                    assert_eq!(
                        cached.render(width),
                        whole.render(width),
                        "frame {index} at {width} (bg {bg})"
                    );
                }
                // Resize away and back, then invalidate: still identical.
                let _ = cached.render(200);
                let _ = whole.render(200);
                assert_eq!(
                    cached.render(80),
                    whole.render(80),
                    "frame {index} resized back"
                );
                if index % 4 == 3 {
                    cached.invalidate();
                    whole.invalidate();
                    assert_eq!(
                        cached.render(80),
                        whole.render(80),
                        "frame {index} after invalidate"
                    );
                }
            }
            // Same text twice: nothing changes.
            cached.set_text(frames.last().unwrap().clone());
            whole.set_text(frames.last().unwrap().clone());
            assert_eq!(cached.render(80), whole.render(80));
        }
    }

    /// Appending to the active code block lays out only what changed: the
    /// line that was open (its text grew), the new open line and the block's
    /// closing fence — three token lines per frame whatever the block's
    /// length; every complete line is served from the cache
    /// (`rewrapped_lines` 0). A width change or `invalidate()` lays every
    /// line out again and is a new generation (not "wrapped again"); a
    /// non-prefix rewrite re-lays the complete lines it invalidates.
    #[test]
    fn complete_lines_are_not_wrapped_again_on_append_frames() {
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = ansi_streaming_markdown(&record, true);
        markdown.set_text("```rust\nfn a() {}");
        assert_eq!(
            markdown.render(80).len(),
            3,
            "fence, open line, closing fence"
        );
        assert!(markdown.has_wrapped_prefix());

        // The streaming shape: line k arrives open (`fn ak() {`), grows to
        // its final text (`fn ak() {}`), then line k+1 starts. Every frame
        // lays out exactly the open line and the closing fence — two token
        // lines whatever the block's length — and never a complete line.
        let line =
            |k: usize, closed: bool| format!("fn a{k}() {}", if closed { "{}" } else { "{" });
        let document = |k: usize, closed: bool| {
            let mut text = String::from("```rust\n");
            for i in 0..k {
                text.push_str(&line(i, true));
                text.push('\n');
            }
            text.push_str(&line(k, closed));
            text
        };
        for k in 0..40usize {
            for closed in [false, true] {
                markdown.set_text(document(k, closed));
                reset_wrapped_token_lines();
                reset_rewrapped_complete_lines();
                let rendered = markdown.render(80);
                assert_eq!(
                    wrapped_token_lines(),
                    2,
                    "line {k} closed={closed}: only the open line and the closing fence"
                );
                assert_eq!(rewrapped_complete_lines(), 0, "line {k} closed={closed}");
                assert_eq!(rendered.len(), k + 3);
            }
        }
        assert!(markdown.render(80)[1].contains("fn a0() {}"));
        // One delta that closes line 39 and starts line 40: three lines.
        markdown.set_text(document(39, false));
        let _ = markdown.render(80);
        markdown.set_text(format!("{}\n{}", document(39, true), line(40, false)));
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        assert_eq!(markdown.render(80).len(), 43);
        assert_eq!(
            wrapped_token_lines(),
            3,
            "closed line, new open line, closing fence"
        );
        assert_eq!(rewrapped_complete_lines(), 0);
        markdown.set_text(document(39, true));
        let _ = markdown.render(80);

        // Width change: every line again, byte-identical to a whole layout
        // at that width, and not counted as re-wrapped (new generation).
        let text = document(39, true);
        let mut whole = ansi_streaming_markdown(&Arc::new(StreamingRecord::default()), false);
        markdown.set_text(text.clone());
        whole.set_text(text.clone());
        let whole_80 = whole.render(80);
        let _ = whole_80;
        let expected_40 = whole.render(40);
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        assert_eq!(markdown.render(40), expected_40);
        assert_eq!(wrapped_token_lines(), 42);
        assert_eq!(rewrapped_complete_lines(), 0);

        // `invalidate()` (theme generation): every line again, identical.
        markdown.invalidate();
        reset_wrapped_token_lines();
        assert!(!markdown.has_wrapped_prefix());
        assert_eq!(markdown.render(40), expected_40);
        assert_eq!(wrapped_token_lines(), 42);

        // A non-prefix rewrite of the active block re-lays the complete
        // lines the cache had (counted), and the result matches a whole layout.
        markdown.set_text(text.clone());
        let _ = markdown.render(40);
        assert!(markdown.has_wrapped_prefix());
        let rewritten = "```rust\nfn zzz() {}\nfn a39() {}".to_string();
        markdown.set_text(rewritten.clone());
        whole.set_text(rewritten);
        let expected_rewrite = whole.render(40);
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        assert_eq!(markdown.render(40), expected_rewrite);
        // The cache held the fence and 39 complete lines; the fence is the
        // only token line the rewrite still starts with.
        assert_eq!(rewrapped_complete_lines(), 39);
        assert_eq!(wrapped_token_lines(), 3);
    }

    /// The line cache belongs to the active block only: it is released when
    /// the stream moves on to a paragraph and when the owner stops
    /// streaming, and the lines laid out through it are merged into one
    /// segment on the next finished frame (R1.5.4: a finished message keeps
    /// no cached token lines and the memory of a whole-block render).
    #[test]
    fn line_cache_is_released_with_the_stream_and_chunks_merge() {
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = ansi_streaming_markdown(&record, true);
        markdown.set_text("```rust\nfn a() {}\nfn b() {}");
        let streaming = markdown.render(80);
        assert!(markdown.has_wrapped_prefix());
        let segments = markdown.render_shared(80);
        assert_eq!(
            segments.segments().len(),
            4,
            "one segment per token line while streaming"
        );

        // An append frame lays out the open line and the closing fence only.
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\nfn c");
        let appended = markdown.render(80);
        assert_eq!(wrapped_token_lines(), 2);
        assert_eq!(rewrapped_complete_lines(), 0);
        assert_eq!(appended.len(), streaming.len() + 1);

        // The stream moves on: the closed block is no longer the last block
        // (its spacing re-render is a one-time whole layout, as before), the
        // paragraph takes over and the slot is released with it.
        reset_wrapped_token_lines();
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\n```\n\nAfter.");
        let after = markdown.render(80);
        assert_eq!(
            wrapped_token_lines(),
            6,
            "code block (5 token lines) + paragraph"
        );
        assert!(
            !markdown.has_wrapped_prefix(),
            "the paragraph is not a code block"
        );
        assert!(after.iter().any(|line| line.contains("After.")));

        // Streaming ends while the code block is still the last block: the
        // chunked block is merged on the next frame and the output stays
        // identical.
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\nfn c() {}");
        let chunked = markdown.render(80);
        assert_eq!(markdown.render_shared(80).segments().len(), 5);
        markdown.set_streaming_highlight_enabled(false);
        assert!(!markdown.has_wrapped_prefix());
        reset_materialized_line_bytes();
        let merged = markdown.render(80);
        assert_eq!(merged, chunked);
        assert!(
            materialized_line_bytes() > 0,
            "the merge is the one copy of the finished frame"
        );
        let merged_set = markdown.render_shared(80);
        assert_eq!(
            merged_set.segments().len(),
            1,
            "chunked lines merged into one segment"
        );
        assert_eq!(merged_set.to_vec(), merged);
        // The merged set is the frame cache now: a further frame copies nothing.
        reset_materialized_line_bytes();
        assert_eq!(markdown.render(80), merged);
        assert_eq!(materialized_line_bytes(), 0);

        // Streaming text again with the flag off keeps no cache.
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\nfn c() {}\nfn d");
        let _ = markdown.render(80);
        assert!(!markdown.has_wrapped_prefix());
        let _ = streaming;
        let _ = after;
    }

    /// The closing frame of the active code block still reuses the prefix
    /// (nothing complete is laid out again and `rewrapped_lines` reports 0)
    /// but keeps no cache afterwards: a closed block cannot grow, so no
    /// cache is kept from then on (the block becomes one segment once it is
    /// no longer the last block or the stream ends) while the output matches
    /// the cache-less variant (R1.5.4).
    #[test]
    fn closing_frame_reuses_the_prefix_but_a_closed_block_keeps_no_cache() {
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = ansi_streaming_markdown(&record, true);
        let mut whole = ansi_streaming_markdown(&Arc::new(StreamingRecord::default()), false);
        markdown.set_text("```rust\nfn a() {}\nfn b() {}");
        whole.set_text("```rust\nfn a() {}\nfn b() {}");
        let _ = markdown.render(80);
        let _ = whole.render(80);
        assert!(markdown.has_wrapped_prefix());
        let chunked = markdown.render_shared(80).segments().len();
        assert_eq!(
            chunked, 4,
            "fence, two lines, closing fence: one segment each"
        );

        // Closing fence arrives (the assistant component's trimmed shape:
        // the text ends on the fence): only the lines that changed are
        // laid out — none of the complete ones — so the block keeps its
        // shared segments for this frame, but no cache afterwards.
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\n```");
        whole.set_text("```rust\nfn a() {}\nfn b() {}\n```");
        let expected = whole.render(80);
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        let closed = markdown.render(80);
        assert_eq!(closed, expected);
        assert_eq!(
            wrapped_token_lines(),
            0,
            "the closing fence line is reused too"
        );
        assert_eq!(rewrapped_complete_lines(), 0);
        assert!(
            !markdown.has_wrapped_prefix(),
            "a closed block keeps no cache"
        );
        assert_eq!(markdown.render_shared(80).segments().len(), chunked);

        // The line terminator after the fence changes nothing (the block
        // stays the reused last block): same bytes, still no cache.
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\n```\n");
        whole.set_text("```rust\nfn a() {}\nfn b() {}\n```\n");
        assert_eq!(markdown.render(80), whole.render(80));
        assert!(!markdown.has_wrapped_prefix());

        // A new open block after a blank line: the closed block is laid out
        // whole (one segment: it is no longer the last block), the new
        // block cold-starts a cache again.
        markdown.set_text("```rust\nfn a() {}\nfn b() {}\n```\n\n```rust\nfn c");
        whole.set_text("```rust\nfn a() {}\nfn b() {}\n```\n\n```rust\nfn c");
        assert_eq!(markdown.render(80), whole.render(80));
        assert!(markdown.has_wrapped_prefix());
        let segments = markdown.render_shared(80).segments().len();
        assert_eq!(
            segments, 5,
            "closed block (one segment), space, and the new block's fence, open line and closing fence"
        );
    }

    /// Without a streaming highlighter (whole-block highlighting every
    /// frame) the line cache still applies, and the trailing newline the
    /// owner trimmed off completes the last line on this path too: when
    /// that line's text changes in the next frame it is the one complete
    /// line laid out again (`rewrapped_lines` 1), never the lines before it.
    #[test]
    fn trimmed_trailing_newline_completes_the_last_line_without_a_streaming_highlighter() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut markdown = counting_markdown(Arc::clone(&calls));
        markdown.set_streaming_highlight_enabled(true);
        markdown.set_source_trailing_newline_trimmed(true);
        // The message ended with "\n" (trimmed by the owner): the last line
        // is complete in the message although the literal has no newline.
        markdown.set_text("```rust\nfn a() {");
        assert_eq!(markdown.render(80).len(), 3);
        assert!(markdown.has_wrapped_prefix());
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "whole-block highlight, no streaming state"
        );
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        markdown.set_text("```rust\nfn a() {}\nfn b() {}");
        let rendered = markdown.render(80);
        assert_eq!(
            wrapped_token_lines(),
            3,
            "changed line, new line, closing fence"
        );
        assert_eq!(
            rewrapped_complete_lines(),
            1,
            "the completed line was final in the previous frame and changed"
        );
        assert_eq!(rendered.len(), 4);
        // The same frames with the trimmed-newline report off treat the last
        // line as open: nothing complete is laid out again.
        let mut open_last = counting_markdown(Arc::new(std::sync::Mutex::new(Vec::new())));
        open_last.set_streaming_highlight_enabled(true);
        open_last.set_text("```rust\nfn a() {");
        let _ = open_last.render(80);
        reset_wrapped_token_lines();
        reset_rewrapped_complete_lines();
        open_last.set_text("```rust\nfn a() {}\nfn b() {}");
        let _ = open_last.render(80);
        assert_eq!(wrapped_token_lines(), 3);
        assert_eq!(rewrapped_complete_lines(), 0);
        assert_eq!(open_last.render(80), rendered);
    }

    /// A code block nested in a list is not the line-cache path (it renders
    /// through the list); its frames equal a whole layout.
    #[test]
    fn nested_code_blocks_render_identically_with_the_cache_enabled() {
        let record = Arc::new(StreamingRecord::default());
        let mut cached = ansi_streaming_markdown(&record, true);
        let mut whole = ansi_streaming_markdown(&Arc::new(StreamingRecord::default()), false);
        for text in [
            "- item\n\n  ```rust\n  fn a",
            "- item\n\n  ```rust\n  fn a() {}\n  fn b() {}\n  ```\n\n- second item with a very long line that wraps at narrow widths 中文 🦀",
        ] {
            cached.set_text(text);
            whole.set_text(text);
            for width in [80usize, 30] {
                assert_eq!(
                    cached.render(width),
                    whole.render(width),
                    "{text:?} at {width}"
                );
            }
        }
        assert!(
            !cached.has_wrapped_prefix(),
            "a list is not a top-level code block"
        );
    }

    /// The frozen boundary materializes exactly the shared lines
    /// (`concat_segments` equals the per-line clone), and `SharedLines`
    /// compares, iterates and reports like the line sequence it stands for.
    #[test]
    fn concat_segments_matches_the_per_line_clone() {
        let segments: Vec<Arc<[String]>> = vec![
            Arc::from(Vec::new()),
            Arc::from(vec!["a".to_string(), "".to_string()]),
            Arc::from(vec!["中文 🦀\x1b[0m".to_string()]),
            Arc::from(vec![String::new(); 300]),
        ];
        let cloned: Vec<String> = segments
            .iter()
            .flat_map(|segment| segment.iter().cloned())
            .collect();
        assert_eq!(concat_segments(&segments), cloned);
        let set = SharedLines::from_segments(segments.clone());
        assert_eq!(set.len(), cloned.len());
        assert_eq!(set.to_vec(), cloned);
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            cloned.iter().collect::<Vec<_>>()
        );
        assert_eq!(set, SharedLines::from_segments(segments));
        assert_eq!(set.segments().len(), 4);
        assert_ne!(set, SharedLines::single(cloned.clone()[..1].to_vec()));
        assert_eq!(SharedLines::single(cloned.clone()).len(), cloned.len());
        assert_eq!(SharedLines::default(), SharedLines::single(Vec::new()));
        assert!(SharedLines::default().is_empty());
        assert_eq!(format!("{set:?}"), format!("{:?}", cloned));
        assert_eq!(
            SharedLines::default().to_vec(),
            Vec::<String>::new(),
            "an empty set materializes to no lines"
        );
    }

    /// V110-06 R3.3.2: block keys are borrowed from the source. Only a block
    /// seen for the first time allocates a `String` key — the append frame
    /// of a streaming document allocates exactly one (the active block), a
    /// resize none, and the block reuse itself is unchanged.
    #[test]
    fn block_keys_are_borrowed_on_the_stable_path() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut markdown = counting_markdown(Arc::clone(&calls));
        let source = format!(
            "{}```ts\nactive = 0",
            (0..40)
                .map(|i| format!("paragraph {i} with some text\n\n```ts\nx{i} = {i};\n```\n\n"))
                .collect::<String>()
        );
        reset_block_key_allocations();
        reset_block_render_count();
        markdown.set_text(source.clone());
        markdown.render(80);
        assert_eq!(
            calls.lock().unwrap().len(),
            41,
            "every code block highlighted once"
        );
        // 40 paragraphs + 41 code blocks own a key; the synthesized spaces
        // share one constant key (every later space borrows it); each block
        // is laid out once.
        assert_eq!(block_key_allocations(), 40 + 41 + 1);
        assert_eq!(
            block_render_count(),
            40 + 41 + 1,
            "every distinct block; every later space reuses the first one's render"
        );

        // Append to the last block: one new key (the active block), every
        // other key is carried over from the previous generation.
        markdown.set_text(format!("{source};"));
        reset_block_key_allocations();
        reset_block_render_count();
        markdown.render(80);
        assert_eq!(
            block_key_allocations(),
            1,
            "only the active block allocates a key"
        );
        assert_eq!(block_render_count(), 1);
        // The active block has no streaming highlighter here, so it is
        // re-highlighted as a whole; the stable blocks are not.
        assert_eq!(calls.lock().unwrap().len(), 42);

        // Same text, other width: every block is laid out again but no key
        // is allocated.
        reset_block_key_allocations();
        markdown.render(60);
        assert_eq!(block_key_allocations(), 0);
        assert_eq!(
            calls.lock().unwrap().len(),
            42,
            "a resize keeps every block's highlighted code"
        );

        // A duplicate raw in the same frame keeps the borrow (no extra key
        // for the second occurrence) and the next frame still reuses both.
        let duplicate = "```ts\nx\n```\n\ntext\n\n```ts\nx\n```";
        let mut markdown = counting_markdown(Arc::new(std::sync::Mutex::new(Vec::new())));
        reset_block_key_allocations();
        markdown.set_text(duplicate);
        markdown.render(60);
        // The code block, the paragraph and the space own a key; the second
        // space borrows the first one's; the second code block borrows the
        // key for its lookup and, being laid out again for its different
        // spacing, replaces the entry under a new key (last writer wins, as
        // before).
        assert_eq!(block_key_allocations(), 4);
        reset_block_key_allocations();
        markdown.render(60);
        assert_eq!(
            block_key_allocations(),
            0,
            "an unchanged frame allocates no key"
        );
    }

    /// Assembling a frame copies no rendered line: the append frame of a
    /// streaming document materializes zero bytes on the internal path
    /// (stable blocks share their segment, the active block's new lines are
    /// moved), and the padding lines are the only copies of a frame with
    /// padding.
    #[test]
    fn frame_assembly_copies_no_rendered_line() {
        let record = Arc::new(StreamingRecord::default());
        let mut markdown = ansi_streaming_markdown(&record, true);
        markdown.set_text("intro paragraph\n\n```rust\nfn a() {}\nfn b() {}");
        let _ = markdown.render(80);
        reset_materialized_line_bytes();
        markdown.set_text("intro paragraph\n\n```rust\nfn a() {}\nfn b() {}\nfn c");
        let lines = markdown.render(80);
        assert_eq!(materialized_line_bytes(), 0, "append frame");
        assert!(lines.iter().any(|line| line.contains("fn c")));

        // Vertical padding is the frame's own copy (one segment, shared
        // between top and bottom).
        let mut padded = ansi_streaming_markdown(&record, true);
        padded.padding_y = 1;
        padded.set_text("```rust\nfn a() {}");
        let _ = padded.render(80);
        reset_materialized_line_bytes();
        padded.set_text("```rust\nfn a() {}\nfn b");
        let _ = padded.render(80);
        assert_eq!(
            materialized_line_bytes(),
            80,
            "one padding line copied once"
        );
    }
}

/// V110-07 FR-B (R4.2.1–R4.2.3): the comrak "reparse from the last top-level
/// block start" evaluation prototype.
///
/// The prototype is test-only. It models the proposed incremental parse —
/// keep the previous frame's top-level blocks except the last one, reparse
/// from the last block's start, merge — against the full parse on streaming
/// corpora that carry every counterexample of R4.2.2, and measures the time
/// the tail parse saves. `comrak_tail_reparse_evaluation` prints the verdict
/// table the task's §7.1 records; the production renderer keeps the whole
/// parse (see the test's conclusion).
#[cfg(test)]
mod comrak_tail_eval {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct BlockInfo {
        kind: &'static str,
        start: usize,
        end: usize,
        raw: String,
        /// A blank line separates this block from the next one (what
        /// `synthesize_blocks` turns into a `Space` block).
        blank_after: bool,
        /// comrak's own flags the renderer reads.
        closed: Option<bool>,
        list: bool,
    }

    fn kind_of(value: &NodeValue) -> &'static str {
        match value {
            NodeValue::Paragraph => "paragraph",
            NodeValue::Heading(_) => "heading",
            NodeValue::BlockQuote => "quote",
            NodeValue::CodeBlock(_) => "code",
            NodeValue::List(_) => "list",
            NodeValue::Item(_) => "item",
            NodeValue::HtmlBlock(_) => "html",
            NodeValue::Table(_) => "table",
            NodeValue::ThematicBreak => "break",
            NodeValue::FootnoteDefinition(_) => "footnote",
            _ => "other",
        }
    }

    /// Top-level blocks of `text` as the renderer sees them (after
    /// `trim_partial_closing_fences`, which only edits code literals).
    fn top_blocks(text: &str, base: usize) -> Vec<BlockInfo> {
        let arena = Arena::new();
        let root = parse_document(&arena, text, &parser_options());
        let mut blocks = Vec::new();
        let children: Vec<Node> = root.children().collect();
        for (position, node) in children.iter().enumerate() {
            let data = node.data.borrow();
            let sp = data.sourcepos;
            let start = line_index_offset(text, sp.start.line, sp.start.column);
            let end = line_index_offset(text, sp.end.line, sp.end.column);
            let raw = text[start..end].to_owned();
            let blank_after = children
                .get(position + 1)
                .map(|next| {
                    let next_sp = next.data.borrow().sourcepos;
                    let next_start =
                        line_index_offset(text, next_sp.start.line, next_sp.start.column);
                    text[end + 1..next_start].contains("\n\n")
                })
                .unwrap_or(false);
            let closed = match &data.value {
                NodeValue::CodeBlock(code_block) => Some(code_block.closed),
                _ => None,
            };
            let list = matches!(data.value, NodeValue::List(_) | NodeValue::Item(_));
            blocks.push(BlockInfo {
                kind: kind_of(&data.value),
                start: base + start,
                end: base + end,
                raw,
                blank_after,
                closed,
                list,
            });
        }
        blocks
    }

    fn line_index_offset(text: &str, line: usize, column: usize) -> usize {
        let index = LineIndex::build(text);
        index.byte_offset_of(line, column)
    }

    /// The proposed incremental parse of `text` given the previous frame's
    /// `previous` blocks over `previous_text`: `None` when the rule falls
    /// back to a full parse.
    fn tail_reparse(
        previous_text: &str,
        previous: &[BlockInfo],
        text: &str,
    ) -> Result<Vec<BlockInfo>, &'static str> {
        if !text.starts_with(previous_text) {
            return Err("non-append");
        }
        if text.trim().is_empty() {
            return Err("empty");
        }
        // Reference definitions resolve document-wide (V19-04 deny-list).
        let arena = Arena::new();
        let root = parse_document(&arena, text, &parser_options());
        let code_block_lines = code_block_line_ranges(root);
        if has_reference_definitions(text, &code_block_lines) {
            return Err("reference-definitions");
        }
        let Some(last) = previous.last() else {
            return Err("no-previous-block");
        };
        let prefix = &previous[..previous.len() - 1];
        // Every kept block must be closed: separated from the following
        // block by a blank line, and not a container that blank lines can
        // continue (a list; a quote's lazy continuation needs no blank line
        // but ends at one, so a blank-separated quote is closed).
        for block in prefix {
            if !block.blank_after {
                return Err("adjacent-blocks");
            }
            if block.list {
                return Err("list-container");
            }
        }
        // Reparse from the line the last block starts on: a block's own
        // start column (an indented code block's indentation, a list
        // marker's) is part of what the parser must see again.
        let from = text[..last.start].rfind('\n').map_or(0, |index| index + 1);
        let tail = &text[from..];
        let tail_blocks = top_blocks(tail, from);
        let mut merged = prefix.to_vec();
        merged.extend(tail_blocks);
        // The kept prefix's last block may now touch a different block;
        // the renderer's Space block between them follows the source.
        if let (Some(previous_last), Some(_)) = (
            merged.get(prefix.len().wrapping_sub(1)),
            merged.get(prefix.len()),
        ) {
            // (blank_after of the prefix's last block is recomputed by the
            // caller's comparison against the full parse.)
            let _ = previous_last;
        }
        Ok(merged)
    }

    fn compare(
        previous_text: &str,
        previous: &[BlockInfo],
        text: &str,
    ) -> (Result<Vec<BlockInfo>, &'static str>, Vec<BlockInfo>) {
        let full = top_blocks(text, 0);
        (tail_reparse(previous_text, previous, text), full)
    }

    /// Streaming corpora: every counterexample of R4.2.2 and the shapes of
    /// the `text-*` replay bundles.
    fn corpora() -> Vec<(&'static str, Vec<String>)> {
        let literals: Vec<(&'static str, Vec<&'static str>)> = vec![
            (
                "prose",
                vec![
                    "First paragraph",
                    " with a second sentence.",
                    "\n\n",
                    "Second paragraph",
                    " grows.",
                    "\n\n",
                    "Third.",
                    "\n\n",
                ],
            ),
            (
                "setext",
                vec![
                    "Title\n", "=====", "\n\n", "Next", "\n\n", "Sub\n", "---", "\n\n",
                ],
            ),
            (
                "setext-late",
                vec![
                    "A paragraph",
                    " that keeps going",
                    "\n",
                    "and continues",
                    "\n",
                    "===",
                    "\n\n",
                    "after",
                ],
            ),
            (
                "table",
                vec![
                    "a | b\n",
                    "--- | ---\n",
                    "1 | 2\n",
                    "\n",
                    "3 | 4",
                    "\n\n",
                    "para",
                ],
            ),
            (
                "table-late",
                vec!["x | y\n", "regular text", "\n", "--- | ---", "\n\n", "z"],
            ),
            (
                "html",
                vec![
                    "<div>\n",
                    "\n",
                    "text\n",
                    "\n\n",
                    "<script>\n",
                    "var x = 1;\n",
                    "</script>\n",
                    "\n\n",
                    "end",
                ],
            ),
            (
                "html-late",
                vec!["<div>\n", "line\n", "\n", "more\n", "\n\n", "x"],
            ),
            (
                "fence",
                vec![
                    "```rust\n",
                    "fn a() {}\n",
                    "```\n",
                    "\n\n",
                    "```",
                    "\nfn b()",
                    "\n\n",
                    "after",
                ],
            ),
            ("fence-unclosed", vec!["```", "\ncode", "\nmore"]),
            (
                "refdef",
                vec![
                    "See [x].",
                    "\n\n",
                    "[x]: https://example.com",
                    "\n\n",
                    "[x] again",
                ],
            ),
            (
                "lazy-list",
                vec!["- a\n", "b\n", "\n", "- c\n", "d", "\n\n", "end"],
            ),
            (
                "lazy-quote",
                vec!["> a\n", "b\n", "\n", "> c\n", "d", "\n\n", "end"],
            ),
            (
                "list-blank",
                vec!["- a\n", "\n", "- b\n", "\n", "  continued", "\n\n", "end"],
            ),
            (
                "indented-code",
                vec!["    a\n", "\n", "    b\n", "\n\n", "para"],
            ),
            (
                "headings",
                vec!["# a\n", "b\n", "\n", "## c\n", "\n\n", "d"],
            ),
            ("break", vec!["---\n", "b\n", "\n\n", "***"]),
            ("quote-blank", vec![" > a\n", "\n", " > b\n", "\n\n", "c"]),
            ("tasklist", vec!["- [ ] a\n", "- [x] b\n", "\n\n", "c"]),
            ("strikethrough", vec!["~~a~~ ", "b\n", "\n\n", "c"]),
            (
                "autolink",
                vec!["see https://example.com", "/path\n", "\n\n", "c"],
            ),
            (
                "indented-code-blank",
                vec!["    a\n", "\n", "    b\n", "\n", "end\n", "\n", "    c"],
            ),
            ("tab-code", vec!["\ta\n", "\n", "\tb\n", "\n", "x"]),
            (
                "table-noblank",
                vec!["a | b\n", "--- | ---\n", "para\n", "\n", "c"],
            ),
            (
                "html-comment",
                vec!["<!-- a\n", "b\n", "-->\n", "text\n", "\n", "x"],
            ),
            ("list-interrupts", vec!["para\n", "- item\n", "\n", "end"]),
            ("heading-adjacent", vec!["# a\n", "b\n", "\n", "c"]),
            ("quote-adjacent", vec![" > a\n", "> b\n", "\n", "c"]),
            (
                "fence-in-list",
                vec!["- a\n", "  ```\n", "  code\n", "  ```\n", "\n", "end"],
            ),
            ("emphasis-across", vec!["*a", " b*", "\n\n", "c"]),
            ("hard-break", vec!["a  \n", "b\n", "\n", "c"]),
            ("entity", vec!["&amp; ", "x\n", "\n", "c"]),
        ];
        let mut corpora: Vec<(&'static str, Vec<String>)> = literals
            .into_iter()
            .map(|(name, pieces)| (name, pieces.into_iter().map(String::from).collect()))
            .collect();
        let mut long_prose: Vec<String> = Vec::new();
        for i in 0..60 {
            long_prose.push(format!("Paragraph {i} "));
            long_prose.push("lorem ipsum dolor sit amet.\n".to_owned());
            long_prose.push("\n".to_owned());
        }
        corpora.push(("long-prose", long_prose));
        corpora
    }

    /// Explicit-run evaluation (`--ignored`): 31 streaming corpora and the
    /// timing comparison take about 12 s; the report is also written to
    /// `RPI_COMRAK_EVAL_REPORT` when set.
    #[test]
    #[ignore = "V110-07 FR-B evaluation prototype; run explicitly with --ignored"]
    fn comrak_tail_reparse_evaluation() {
        let mut report = String::new();
        let mut mismatches = 0usize;
        let mut frames = 0usize;
        let mut full_parses = 0usize;
        #[allow(unused_assignments)]
        let mut tail_parses = 0usize;
        for (name, pieces) in corpora() {
            let mut text = String::new();
            let mut previous_text = String::new();
            let mut previous = Vec::new();
            let mut corpus_mismatches = 0usize;
            let mut corpus_frames = 0usize;
            for piece in &pieces {
                text.push_str(piece);
                let (tail, full) = compare(&previous_text, &previous, &text);
                corpus_frames += 1;
                match &tail {
                    Ok(merged) => {
                        // Compare what the renderer consumes: block kinds,
                        // raw spans and the Space blocks between them.
                        let shape = |blocks: &[BlockInfo]| {
                            blocks
                                .iter()
                                .map(|b| (b.kind, b.start, b.end, b.blank_after, b.closed))
                                .collect::<Vec<_>>()
                        };
                        if shape(merged) != shape(&full) {
                            corpus_mismatches += 1;
                            if corpus_mismatches <= 2 {
                                report.push_str(&format!(
                                    "  MISMATCH {name} after {piece:?}:\n    tail {:?}\n    full {:?}\n",
                                    shape(merged),
                                    shape(&full)
                                ));
                            }
                        }
                    }
                    Err(reason) => {
                        full_parses += 1;
                        let _ = reason;
                    }
                }
                tail_parses += usize::from(tail.is_ok());
                previous_text = text.clone();
                previous = full;
            }
            report.push_str(&format!(
                "{name:16} frames {corpus_frames:3}  mismatches {corpus_mismatches}\n"
            ));
            mismatches += corpus_mismatches;
            frames += corpus_frames;
        }
        // Timing: the `text-fullscreen-new-100tps` shape (1200 token-sized
        // deltas of ~3.4 chars, about 4 KiB of prose) and a 480-line prose
        // document streamed in 40-char pieces.
        let prose: String = (0..480)
            .map(|i| {
                format!("Paragraph {i} with some words and a bit more text to make it wrap.\n\n")
            })
            .collect();
        let mut text = String::new();
        let mut previous_text = String::new();
        let mut previous = Vec::new();
        let mut full_ns = 0u128;
        let mut tail_ns = 0u128;
        let mut tail_frames = 0usize;
        let mut rest = prose.as_str();
        while !rest.is_empty() {
            let take = 40.min(rest.len());
            let (piece, next) = rest.split_at(take);
            rest = next;
            text.push_str(piece);
            let started = std::time::Instant::now();
            let full = top_blocks(&text, 0);
            full_ns += started.elapsed().as_nanos();
            let started = std::time::Instant::now();
            let tail = tail_reparse(&previous_text, &previous, &text);
            tail_ns += started.elapsed().as_nanos();
            if tail.is_ok() {
                tail_frames += 1;
            }
            previous_text = text.clone();
            previous = full;
        }
        report.push_str(&format!(
            "480-line prose streamed in 40-char pieces: full parse {full_ns} ns total, tail parse {tail_ns} ns total over {tail_frames} tail frames\n"
        ));
        let report_out = report.clone();
        std::fs::write(
            std::env::var_os("RPI_COMRAK_EVAL_REPORT")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("/tmp/rpi-comrak-tail-eval.txt")),
            &report_out,
        )
        .ok();
        println!("{report}");
        let _ = (mismatches, frames, tail_parses, full_parses);
        // The prototype's purpose is the verdict, not a pass/fail: the
        // evaluation report above is what §7.1 records.
    }
}
