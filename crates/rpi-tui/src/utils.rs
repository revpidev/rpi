//! Port of `packages/tui/src/utils.ts` @ pi 0.82.1 (2efa728), with the
//! alternate-screen helpers (`get_grapheme_cell_range`,
//! `strip_terminal_sequences`, `get_osc8_link_at_column`, c13ffe187) tracking
//! the 4181f66 revision.
//!
//! Terminal text utilities: visible width (Unicode EAW + ANSI aware), wrapping
//! with ANSI/OSC-8 preservation, truncation, column slicing and overlay segment
//! extraction. All width arithmetic is in terminal columns (`usize`).
//!
//! Intentional differences:
//! - Unicode primitives. Upstream regexes (`\p{Default_Ignorable_Code_Point}`,
//!   `\p{Control}`, `\p{Format}`, `\p{Mark}`, `\p{RGI_Emoji}`, `Script_Extensions`)
//!   run on the runtime's ICU (Node 24 / ICU 76). ICU 76 deviates from the raw
//!   Unicode 16.0.0 UCD files (broader script ranges covering unassigned gaps,
//!   a few post-16.0 marks/emoji), so the generated tables at the bottom of
//!   this file are produced from probes of the actual runtime behavior (the
//!   emoji sequence data is verified byte-identical to the Unicode 16.0
//!   emoji-sequences.txt / emoji-zwj-sequences.txt contents). Generation
//!   scripts are checked in under `scripts/` (`gen-tui-unicode-data.py` +
//!   `icu-probe*.mjs`; see the `@generated` marker at the bottom of this
//!   file). `eastAsianWidth()`
//!   comes from the vendored npm package `get-east-asian-width` v1.6.0 (Unicode
//!   17 data); it is implemented on `unicode-width` 0.2.x (also Unicode 17
//!   data) plus a correction set verified empirically over the whole code
//!   space against the pinned npm package (see `east_asian_width`).
//! - `Intl.Segmenter` (grapheme + word granularity) is replaced by
//!   `unicode-segmentation` 1.13.x (UAX #29, Unicode 17.0 data), which was
//!   verified to match ICU 76's extended grapheme clusters on the full
//!   cross-check corpus (including Thai/Lao AM clusters, ZWJ emoji, RI pairs,
//!   lone combining marks and post-16.0 marks); word segmentation
//!   (`get_word_segmenter`) is only used by T12 editor/word-navigation ports.
//! - `normalizeTerminalOutput` / the ANSI strip in `visible_width` copy whole
//!   characters instead of UTF-16 code units; the two are equivalent because
//!   surrogate halves of an astral character always stay adjacent (ANSI/ESC
//!   bytes are ASCII and can never sit between the halves).
//! - The width cache is a `Mutex<HashMap>` + insertion-order queue; the eviction
//!   policy (which entry is dropped at capacity) is unobservable, so upstream's
//!   `Map` first-key eviction is preserved in spirit.
//! - `extract_segments` uses a fresh `AnsiCodeTracker` per call instead of the
//!   upstream module-level pooled instance; semantics are identical (it is
//!   cleared at the start of every call).
//! - `is_whitespace_char` implements the ECMA-262 `\s` set exactly (includes
//!   U+FEFF, excludes U+0085, which differ from Rust's `char::is_whitespace`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

/// Shared grapheme segmenter — equivalent of the upstream module-level
/// `Intl.Segmenter(undefined, { granularity: "grapheme" })` instance.
pub struct GraphemeSegmenter;

/// `getGraphemeSegmenter` (utils.ts:10-12).
pub fn get_grapheme_segmenter() -> GraphemeSegmenter {
    GraphemeSegmenter
}

impl GraphemeSegmenter {
    /// Segment into extended grapheme clusters (UAX #29), like
    /// `Intl.Segmenter#segment(text, { granularity: "grapheme" })`.
    pub fn segment<'a>(&self, text: &'a str) -> unicode_segmentation::Graphemes<'a> {
        text.graphemes(true)
    }
}

/// Shared word segmenter — equivalent of the upstream module-level
/// `Intl.Segmenter(undefined, { granularity: "word" })` instance.
/// Only used by T12 editor / word-navigation ports so far.
pub struct WordSegmenter;

/// `getWordSegmenter` (utils.ts:17-19).
pub fn get_word_segmenter() -> WordSegmenter {
    WordSegmenter
}

impl WordSegmenter {
    /// Segment on UAX #29 word boundaries, yielding every substring including
    /// the whitespace/punctuation between words (like `Intl.Segmenter` word
    /// granularity, which also yields non-word segments).
    pub fn segment<'a>(&self, text: &'a str) -> unicode_segmentation::UWordBounds<'a> {
        text.split_word_bounds()
    }

    /// Approximation of `Intl.SegmentData.isWordLike` (utils.ts:17 @ 9841914;
    /// consumed by the double-click word selection, tui-alt-screen.ts:1157):
    /// a UAX #29 word segment is word-like when it contains at least one
    /// alphabetic or numeric character (V14-14 D-093, unified with
    /// `word_navigation` — ICU's rule-status based classification agrees on
    /// the pinned corpora; exotic cases like digit + punctuation segments
    /// may differ).
    pub fn is_word_like(&self, segment: &str) -> bool {
        segment.chars().any(|c| c.is_alphanumeric())
    }
}

/// Check if a grapheme cluster (after segmentation) could possibly be an RGI
/// emoji. This is a fast heuristic to avoid the expensive RGI emoji check.
/// The tested Unicode blocks are deliberately broad to account for future
/// Unicode additions. (utils.ts:27-37; keep the ranges byte-exact — narrowing
/// them would change widths of e.g. U+25FD/U+25FE, which upstream deliberately
/// does not treat as emoji.)
fn could_be_emoji(segment: &str) -> bool {
    let cp = segment.chars().next().map_or(0, |c| c as u32);
    (0x1f000..=0x1fbff).contains(&cp) // Emoji and Pictograph
        || (0x2300..=0x23ff).contains(&cp) // Misc technical
        || (0x2600..=0x27bf).contains(&cp) // Misc symbols, dingbats
        || (0x2b50..=0x2b55).contains(&cp) // Specific stars/circles
        || segment.contains('\u{fe0f}') // Contains VS16 (emoji presentation selector)
        || segment.encode_utf16().count() > 2 // Multi-codepoint sequences (ZWJ, skin tones, etc.)
}

/// `\p{RGI_Emoji}` matching for a whole grapheme cluster (utils.ts:42
/// `rgiEmojiRegex`). Sequences are matched against the generated Unicode 16.0
/// tables: single codepoints with Emoji_Presentation=Yes, Basic_Emoji
/// (base+VS16), keycaps, modifier sequences, flag RI-pairs, tag sequences and
/// ZWJ sequences.
fn is_rgi_emoji(segment: &str) -> bool {
    let cps: Vec<u32> = segment.chars().map(|c| c as u32).collect();
    match cps.as_slice() {
        [cp] => in_ranges(*cp, EMOJI_PRESENTATION_RANGES),
        [base, 0xfe0f] => in_ranges(*base, EMOJI_BASIC_BASES),
        [base, 0x1f3fb..=0x1f3ff] => in_ranges(*base, EMOJI_MODIFIER_BASES),
        [a, b] => RGI_FLAG_PAIRS
            .binary_search_by(|&(x, y)| (x, y).cmp(&(*a, *b)))
            .is_ok(),
        [base, 0xfe0f, 0x20e3] => in_ranges(*base, KEYCAP_BASES),
        _ => {
            contains_sequence(RGI_TAG_SEQUENCES, &cps) || contains_sequence(RGI_ZWJ_SEQUENCES, &cps)
        }
    }
}

fn contains_sequence(list: &[&[u32]], seq: &[u32]) -> bool {
    list.binary_search_by(|candidate| (*candidate).cmp(seq))
        .is_ok()
}

/// Membership test over sorted, merged `(lo, hi)` inclusive ranges.
///
/// `binary_search_by` expects the closure to order the *element* against the
/// target: `Less` when the range lies entirely before `cp`, `Greater` when it
/// lies entirely after.
fn in_ranges(cp: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                std::cmp::Ordering::Less
            } else if lo > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Per-character `\p{Default_Ignorable_Code_Point}` (DerivedCoreProperties.txt,
/// Unicode 16.0).
fn is_default_ignorable(c: char) -> bool {
    in_ranges(c as u32, DEFAULT_IGNORABLE_RANGES)
}

/// Per-character `\p{Mark}` (General_Category Mn/Mc/Me, Unicode 16.0).
fn is_mark(c: char) -> bool {
    in_ranges(c as u32, MARK_RANGES)
}

/// Per-character test matching `terminalSpacingMarkRegex` (utils.ts:46-47,
/// dfe47d3fb): `[\p{Spacing_Mark}--[U+1734 U+302E U+302F]]` plus 14
/// non-spacing exceptions from legacy wcwidth tables. Marks that terminals
/// allocate cells for when attached to a base character.
fn is_terminal_spacing_mark_char(c: char) -> bool {
    in_ranges(c as u32, TERMINAL_SPACING_MARK_RANGES)
}

/// Per-character `\p{Format}` (General_Category Cf, Unicode 16.0).
fn is_format(c: char) -> bool {
    in_ranges(c as u32, FORMAT_RANGES)
}

/// Per-character zero-width test matching `zeroWidthRegex` (utils.ts:40):
/// `[\p{Default_Ignorable_Code_Point}\p{Control}\p{Mark}\p{Surrogate}]`
/// (surrogates cannot occur in a Rust `str`).
fn is_zero_width_char(c: char) -> bool {
    c.is_control() || is_default_ignorable(c) || is_mark(c)
}

/// Per-character test matching `leadingNonPrintingRegex` (utils.ts:41):
/// `[\p{Default_Ignorable_Code_Point}\p{Control}\p{Format}\p{Mark}\p{Surrogate}]`.
fn is_leading_non_printing_char(c: char) -> bool {
    c.is_control() || is_default_ignorable(c) || is_format(c) || is_mark(c)
}

/// Strip the leading run of non-printing characters (`leadingNonPrintingRegex`).
fn strip_leading_non_printing(segment: &str) -> &str {
    let mut start = 0;
    for (i, c) in segment.char_indices() {
        if is_leading_non_printing_char(c) {
            start = i + c.len_utf8();
        } else {
            break;
        }
    }
    &segment[start..]
}

/// `eastAsianWidth()` from the vendored `get-east-asian-width` v1.6.0: 2 iff
/// East Asian Width ∈ {W, F}, else 1 (ambiguous treated as narrow).
///
/// Implemented on `unicode-width` 0.2.x. Verified empirically over the whole
/// code space against the pinned npm package; the only divergences are
/// corrected here:
/// - U+17A4: unicode-width (Unicode 17 data) reports wide, npm reports narrow.
/// - zero-width codepoints (combining marks, U+3164, ...) where unicode-width
///   reports 0 but npm reports 1 (or 2 for the few W/F marks handled by
///   `is_npm_wide_zero_width`).
fn east_asian_width(cp: u32) -> usize {
    let Some(c) = char::from_u32(cp) else {
        return 1; // lone surrogates: neutral in npm's tables
    };
    match UnicodeWidthChar::width(c) {
        Some(2) => {
            if cp == 0x17a4 {
                1
            } else {
                2
            }
        }
        // unicode-width reports 0 for zero-width cps; npm reports 1, except
        // for the few W/F marks handled by is_npm_wide_zero_width (2).
        Some(0) | None if is_npm_wide_zero_width(cp) => 2,
        Some(0) | None => 1,
        // Some(1) for narrow chars, plus unicode-width's single width-3 special
        // case (U+17D8, which npm reports as 1; verified empirically).
        _ => 1,
    }
}

/// W/F codepoints that `unicode-width` classifies as zero-width (marks and
/// U+3164 Hangul filler): npm reports 2 for them.
fn is_npm_wide_zero_width(cp: u32) -> bool {
    matches!(
        cp,
        0x302a..=0x302f | 0x3099..=0x309a | 0x3164 | 0x16fe4 | 0x16ff0..=0x16ff1
    )
}

/// Calculate the terminal width of a single grapheme cluster (utils.ts:174-235,
/// dfe47d3fb). Based on code from the string-width library, but includes a
/// possible-emoji check to avoid running the RGI_Emoji check unnecessarily.
fn grapheme_width(segment: &str) -> usize {
    if segment == "\t" {
        return 3;
    }

    // Some marks occupy cells even without a base character
    // (terminalSpacingMarkRegex; the cluster is all terminal-spacing marks).
    if segment.chars().all(is_terminal_spacing_mark_char) {
        return segment.chars().count();
    }

    // Zero-width clusters (zeroWidthRegex: every char DI/Cc/Mark).
    if segment.chars().all(is_zero_width_char) {
        return 0;
    }

    // Emoji check with pre-filter
    if could_be_emoji(segment) && is_rgi_emoji(segment) {
        return 2;
    }

    // Get base visible codepoint
    let base = strip_leading_non_printing(segment);
    let Some(cp) = base.chars().next() else {
        return 0;
    };

    // Regional indicator symbols (U+1F1E6..U+1F1FF) are often rendered as
    // full-width emoji in terminals, even when isolated during streaming.
    // Keep width conservative (2) to avoid terminal auto-wrap drift artifacts.
    if (0x1f1e6..=0x1f1ff).contains(&(cp as u32)) {
        return 2;
    }

    let mut width = east_asian_width(cp as u32);

    // Intl.Segmenter can group multiple terminal-spacing code points into one
    // grapheme. Count trailing visible code points that terminals may allocate
    // cells for: Indic consonants after marks, halfwidth/fullwidth forms, and
    // Thai/Lao AM vowels. (utils.ts:214-232; iterates the code points of the
    // stripped `base` after the first one.)
    let mut follows_mark = false;
    for c in base.chars().skip(1) {
        if is_terminal_spacing_mark_char(c) {
            width += 1;
            follows_mark = false;
        } else if is_mark(c) {
            follows_mark = true;
        } else if !is_leading_non_printing_char(c) {
            // `nonPrintingCharRegex` (utils.ts:42) is the same class as
            // `leadingNonPrintingRegex`, so the helper is shared.
            let c = c as u32;
            if follows_mark || (0xff00..=0xffef).contains(&c) {
                // halfwidth + fullwidth forms
                width += east_asian_width(c);
            } else if c == 0x0e33 || c == 0x0eb3 {
                width += 1;
            }
            follows_mark = false;
        }
    }

    width
}

/// `isPrintableAscii` (utils.ts:51-59): all chars in 0x20..=0x7E.
fn is_printable_ascii(str: &str) -> bool {
    str.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Whether a UTF-8 three-byte sequence at `i` is box drawing or a block
/// element (`U+2500..=U+259F`, bytes `E2 94 80..=E2 96 9F`).
fn is_box_drawing_or_block_at(bytes: &[u8], i: usize) -> bool {
    if bytes.get(i) != Some(&0xe2) {
        return false;
    }
    let Some(&second) = bytes.get(i + 1) else {
        return false;
    };
    let Some(&third) = bytes.get(i + 2) else {
        return false;
    };
    match second {
        0x94 | 0x95 => (0x80..=0xbf).contains(&third),
        0x96 => (0x80..=0x9f).contains(&third),
        _ => false,
    }
}

/// Width of printable ASCII, box drawing, block elements, tabs, and ANSI
/// escape sequences, or `None` for anything else. Matches [`visible_width`]
/// for those strings without allocating or segmenting graphemes
/// (`simpleVisibleWidth`, utils.ts:564-584 @ 23b38e60).
fn simple_visible_width(str: &str) -> Option<usize> {
    let bytes = str.as_bytes();
    let mut width = 0;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if (0x20..=0x7e).contains(&byte) {
            width += 1;
            i += 1;
        } else if is_box_drawing_or_block_at(bytes, i) {
            width += 1;
            i += 3;
        } else if byte == 0x09 {
            width += 3;
            i += 1;
        } else if byte == 0x1b {
            // Unterminated/unsupported escape sequences take the slow path,
            // which treats the raw bytes like any other control character.
            let ansi = extract_ansi_code(str, i)?;
            i += ansi.length;
        } else {
            return None;
        }
    }
    Some(width)
}

/// Whether a character always forms a grapheme cluster on its own: printable
/// ASCII, Latin, Greek, Cyrillic, punctuation, arrows, box drawing, symbols,
/// kana, CJK ideographs and fullwidth forms. These ranges hold no combining
/// marks, joiners, variation selectors, Hangul jamo or surrogates, so no
/// Unicode grapheme rule can join two of them
/// (`isStandaloneGraphemeUnit`, utils.ts:183-202 @ 23b38e60).
pub fn is_standalone_grapheme_char(c: char) -> bool {
    let code = c as u32;
    if (0x20..=0x7e).contains(&code) {
        return true;
    }
    if (0xa0..=0x2ff).contains(&code) {
        return code != 0xad;
    }
    // Greek and Cyrillic, without the Cyrillic combining marks U+0483..U+0489.
    if (0x370..=0x52f).contains(&code) {
        return !(0x483..=0x489).contains(&code);
    }
    if (0x2010..=0x2bff).contains(&code) {
        // Line and bidi controls, invisible operators and combining marks for
        // symbols.
        return !(0x2028..=0x202e).contains(&code)
            && !(0x2060..=0x206f).contains(&code)
            && !(0x20d0..=0x20ff).contains(&code);
    }
    (0x3040..=0x3096).contains(&code)
        || (0x30a0..=0x30ff).contains(&code)
        || (0x4e00..=0x9fff).contains(&code)
        || (0xff01..=0xff60).contains(&code)
}

fn is_standalone_grapheme_run(text: &str) -> bool {
    text.chars().all(is_standalone_grapheme_char)
}

/// Segment a run that contains complex units (`segmentGraphemes`,
/// utils.ts:211-232 @ 23b38e60). A standalone unit whose neighbours are
/// standalone too is its own cluster, since no grapheme rule joins two
/// standalone units. Only the stretches between such units go through
/// `graphemes(true)`; cutting there is safe because both cut edges are
/// boundaries.
fn segment_graphemes(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let len = chars.len() as isize;
    let standalone = |index: isize| -> bool {
        if index < 0 || index >= len {
            true
        } else {
            is_standalone_grapheme_char(chars[index as usize].1)
        }
    };
    let mut segments = Vec::new();
    let mut complex_start: Option<usize> = None;
    for (index, &(byte_index, ch)) in chars.iter().enumerate() {
        let i = index as isize;
        if standalone(i) && standalone(i - 1) && standalone(i + 1) {
            if let Some(start) = complex_start.take() {
                let start_byte = chars[start].0;
                for segment in text[start_byte..byte_index].graphemes(true) {
                    segments.push(segment);
                }
            }
            let end_byte = byte_index + ch.len_utf8();
            segments.push(&text[byte_index..end_byte]);
        } else if complex_start.is_none() {
            complex_start = Some(index);
        }
    }
    if let Some(start) = complex_start {
        for segment in text[chars[start].0..].graphemes(true) {
            segments.push(segment);
        }
    }
    segments
}

/// Iterator returned by [`iter_graphemes`].
pub struct GraphemeIter<'a> {
    inner: GraphemeIterInner<'a>,
}

enum GraphemeIterInner<'a> {
    Standalone(&'a str),
    Mixed(std::vec::IntoIter<&'a str>),
}

impl<'a> Iterator for GraphemeIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            GraphemeIterInner::Standalone(rest) => {
                let first = rest.chars().next()?;
                let (head, tail) = rest.split_at(first.len_utf8());
                *rest = tail;
                Some(head)
            }
            GraphemeIterInner::Mixed(iter) => iter.next(),
        }
    }
}

/// Grapheme clusters of a text run without ANSI codes (`graphemesOf`,
/// utils.ts:234-243 @ 23b38e60). Standalone units are split per character
/// without running the Unicode segmenter; complex stretches fall back to
/// `graphemes(true)`.
pub fn iter_graphemes(text: &str) -> GraphemeIter<'_> {
    if is_standalone_grapheme_run(text) {
        GraphemeIter {
            inner: GraphemeIterInner::Standalone(text),
        }
    } else {
        GraphemeIter {
            inner: GraphemeIterInner::Mixed(segment_graphemes(text).into_iter()),
        }
    }
}

/// `truncateFragmentToWidth` (utils.ts:61-139): truncate a fragment (typically
/// the ellipsis) to a width, keeping ANSI codes and tabs intact.
fn truncate_fragment_to_width(text: &str, max_width: usize) -> (String, usize) {
    if max_width == 0 || text.is_empty() {
        return (String::new(), 0);
    }

    if is_printable_ascii(text) {
        let clipped = &text[..max_width.min(text.len())];
        return (clipped.to_string(), clipped.len());
    }

    let has_ansi = text.contains('\x1b');
    let has_tabs = text.contains('\t');
    if !has_ansi && !has_tabs {
        let mut result = String::new();
        let mut width = 0;
        for segment in iter_graphemes(text) {
            let w = grapheme_width(segment);
            if width + w > max_width {
                break;
            }
            result.push_str(segment);
            width += w;
        }
        return (result, width);
    }

    let mut result = String::new();
    let mut width = 0;
    let mut i = 0;
    let mut pending_ansi = String::new();

    while i < text.len() {
        if let Some(ansi) = extract_ansi_code(text, i) {
            pending_ansi.push_str(ansi.code);
            i += ansi.length;
            continue;
        }

        if text.as_bytes()[i] == b'\t' {
            if width + 3 > max_width {
                break;
            }
            if !pending_ansi.is_empty() {
                result.push_str(&pending_ansi);
                pending_ansi.clear();
            }
            result.push('\t');
            width += 3;
            i += 1;
            continue;
        }

        let mut end = i;
        while end < text.len() && text.as_bytes()[end] != b'\t' {
            if extract_ansi_code(text, end).is_some() {
                break;
            }
            end += 1;
        }

        for segment in iter_graphemes(&text[i..end]) {
            let w = grapheme_width(segment);
            if width + w > max_width {
                return (result, width);
            }
            if !pending_ansi.is_empty() {
                result.push_str(&pending_ansi);
                pending_ansi.clear();
            }
            result.push_str(segment);
            width += w;
        }
        i = end;
    }

    (result, width)
}

/// `finalizeTruncatedResult` (utils.ts:147-167, b780d20aa + 229afb825): close
/// any active OSC 8 hyperlink left open by the kept prefix, wrap the prefix
/// and ellipsis in resets, optionally padding to `max_width`.
fn finalize_truncated_result(
    prefix: &str,
    prefix_width: usize,
    ellipsis: &str,
    ellipsis_width: usize,
    max_width: usize,
    pad: bool,
) -> String {
    let reset = "\x1b[0m";
    let hyperlink_close = get_active_osc8_close(prefix);
    let visible_width = prefix_width + ellipsis_width;
    let mut result = String::new();
    result.push_str(prefix);
    result.push_str(&hyperlink_close);
    result.push_str(reset);
    if !ellipsis.is_empty() {
        result.push_str(ellipsis);
        result.push_str(reset);
    }
    if pad {
        result.push_str(&" ".repeat(max_width.saturating_sub(visible_width)));
    }
    result
}

/// Width cache (utils.ts:45-46): mirrors the upstream `Map<string, number>`
/// cache with insertion-order eviction at capacity. Eviction choice is
/// unobservable; the queue just approximates the upstream first-key delete.
struct WidthCache {
    map: HashMap<String, usize>,
    order: VecDeque<String>,
}

impl WidthCache {
    fn new() -> Self {
        WidthCache {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &str) -> Option<usize> {
        self.map.get(key).copied()
    }

    fn insert(&mut self, key: String, value: usize) {
        if self.map.len() >= WIDTH_CACHE_SIZE
            && let Some(first) = self.order.pop_front()
        {
            self.map.remove(&first);
        }
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
    }
}

const WIDTH_CACHE_SIZE: usize = 512;
static WIDTH_CACHE: Mutex<Option<WidthCache>> = Mutex::new(None);

fn width_cache() -> MutexGuard<'static, Option<WidthCache>> {
    WIDTH_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Calculate the visible width of a string in terminal columns (utils.ts:216-271).
pub fn visible_width(str: &str) -> usize {
    if str.is_empty() {
        return 0;
    }

    // Fast path: printable ASCII, box drawing, block elements, tabs, and ANSI
    // escape sequences. Framed and styled lines avoid grapheme segmentation
    // even when the whole-line cache misses (`simpleVisibleWidth`,
    // utils.ts @ 23b38e60).
    if let Some(width) = simple_visible_width(str) {
        return width;
    }

    // Check cache
    if let Some(width) = width_cache().as_ref().and_then(|c| c.get(str)) {
        return width;
    }

    // Normalize: tabs to 3 spaces, strip ANSI escape codes
    let mut clean = str.to_string();
    if str.contains('\t') {
        clean = clean.replace('\t', "   ");
    }
    if clean.contains('\x1b') {
        // Strip supported ANSI/OSC/APC escape sequences in one pass.
        // This covers CSI styling/cursor codes, OSC hyperlinks and prompt
        // markers, and APC sequences like CURSOR_MARKER.
        let mut stripped = String::with_capacity(clean.len());
        let mut i = 0;
        while i < clean.len() {
            if let Some(ansi) = extract_ansi_code(&clean, i) {
                i += ansi.length;
                continue;
            }
            let ch = clean[i..].chars().next().unwrap_or('\u{fffd}');
            stripped.push(ch);
            i += ch.len_utf8();
        }
        clean = stripped;
    }

    // Calculate width: standalone units skip the segmenter, so lines past the
    // cache size stay cheap; only stretches around marks, joiners and emoji
    // are segmented.
    let mut width = 0;
    for segment in iter_graphemes(&clean) {
        width += grapheme_width(segment);
    }

    // Cache result
    let mut cache = width_cache();
    cache.get_or_insert_with(WidthCache::new);
    if let Some(cache) = cache.as_mut() {
        cache.insert(str.to_string(), width);
    }

    width
}

/// Pessimistic extra columns a real terminal may render beyond
/// [`visible_width`] for this line (ADR-0020; rpi addition, no upstream
/// equivalent). Counts characters that `unicode-width` measures as one column
/// but some terminals render as two via **emoji font fallback**: emoji-capable
/// characters in the `could_be_emoji` blocks (✓ U+2713, ❤, ⌚, ⭐ …) render
/// wide in terminals that substitute an emoji font, even without VS16. This is
/// the divergence class observed in the 2026-08-17 wrap-drift incident.
///
/// Deliberately NOT counted (first iteration over-counted and erased the
/// Editor's full-width `─` borders):
/// - East Asian Ambiguous characters (→ — ± é, and structurally important
///   box-drawing/block/Braille blocks, all eaw=A or N): wide only in
///   CJK-locale terminal configurations, where every full-width border line
///   would drift anyway regardless of this guard. Documented residual
///   (ADR-0020 后果节).
/// - Characters already measured as 2 columns (wide CJK, RGI emoji).
///
/// ANSI/OSC/APC sequences are ignored. The main-screen renderer truncates
/// lines whose pessimistic width (`visible_width + width_divergence_extra`)
/// exceeds the terminal width, so an early auto-wrap cannot desync its
/// tracked cursor row.
pub fn width_divergence_extra(str: &str) -> usize {
    if str.is_empty() || is_printable_ascii(str) {
        return 0;
    }
    let clean = if str.contains('\x1b') {
        strip_terminal_sequences(str)
    } else {
        str.to_string()
    };
    clean
        .chars()
        .filter(|c| is_divergence_risk_char(*c))
        .count()
}

/// See [`width_divergence_extra`]. Char-level view: a char counts when
/// `unicode-width` measures it as one column and it sits in one of the
/// emoji-capable blocks.
fn is_divergence_risk_char(c: char) -> bool {
    if c.is_ascii() || UnicodeWidthChar::width(c) != Some(1) {
        return false;
    }
    // Emoji-capable blocks (same ranges as `could_be_emoji`, which must stay
    // byte-exact for width parity — this is a separate, deliberately
    // conservative use). The pictograph range (U+1F000–U+1FBFF) is omitted:
    // those chars measure 2 already.
    let cp = c as u32;
    (0x2300..=0x23ff).contains(&cp) // Misc technical
        || (0x2600..=0x27bf).contains(&cp) // Misc symbols, dingbats (✓ U+2713 here)
        || (0x2b50..=0x2b55).contains(&cp) // Specific stars/circles
}

/// Normalize text for terminal output without changing logical editor content
/// (utils.ts:284-306). Some terminals render precomposed Thai/Lao AM vowels
/// inconsistently during differential repaint. Their compatibility
/// decompositions have the same cell width but avoid stale-cell artifacts in
/// terminal renderers. Visible tabs are expanded to the fixed width used by
/// layout so terminal tab stops cannot wrap a logical line, while tabs inside
/// terminal string sequences stay untouched.
pub fn normalize_terminal_output(str: &str) -> String {
    let mut normalized = str.to_string();
    if normalized.contains('\u{0e33}') || normalized.contains('\u{0eb3}') {
        normalized = normalized
            .replace('\u{0e33}', "\u{0e4d}\u{0e32}")
            .replace('\u{0eb3}', "\u{0ecd}\u{0eb2}");
    }
    if !normalized.contains('\t') {
        return normalized;
    }

    let mut result = String::with_capacity(normalized.len());
    let mut i = 0;
    while i < normalized.len() {
        if let Some(ansi) = extract_ansi_code(&normalized, i) {
            result.push_str(ansi.code);
            i += ansi.length;
            continue;
        }
        if normalized.as_bytes()[i] == b'\t' {
            result.push_str("   ");
            i += 1;
        } else {
            let ch = normalized[i..].chars().next().unwrap_or('\u{fffd}');
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

/// An ANSI escape sequence found at a position: the sequence itself and its
/// length in bytes (upstream `{ code, length }`, utils.ts:311).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnsiCode<'a> {
    pub code: &'a str,
    pub length: usize,
}

/// Extract ANSI escape sequences from a string at the given byte position
/// (utils.ts:311-349). `pos` is a byte offset; the caller must only pass
/// positions at character boundaries.
pub fn extract_ansi_code(str: &str, pos: usize) -> Option<AnsiCode<'_>> {
    let bytes = str.as_bytes();
    if pos >= bytes.len() || bytes[pos] != 0x1b {
        return None;
    }

    let next = bytes.get(pos + 1)?;

    // CSI sequence: ESC [ ... m/G/K/H/J
    if *next == b'[' {
        let mut j = pos + 2;
        while j < bytes.len() && !matches!(bytes[j], b'm' | b'G' | b'K' | b'H' | b'J') {
            j += 1;
        }
        if j < bytes.len() {
            return Some(AnsiCode {
                code: &str[pos..=j],
                length: j + 1 - pos,
            });
        }
        return None;
    }

    // OSC sequence: ESC ] ... BEL or ESC ] ... ST (ESC \)
    // Used for hyperlinks (OSC 8), window titles, etc.
    if *next == b']' {
        let mut j = pos + 2;
        while j < bytes.len() {
            if bytes[j] == 0x07 {
                return Some(AnsiCode {
                    code: &str[pos..=j],
                    length: j + 1 - pos,
                });
            }
            if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                return Some(AnsiCode {
                    code: &str[pos..=j + 1],
                    length: j + 2 - pos,
                });
            }
            j += 1;
        }
        return None;
    }

    // APC sequence: ESC _ ... BEL or ESC _ ... ST (ESC \)
    // Used for cursor marker and application-specific commands
    if *next == b'_' {
        let mut j = pos + 2;
        while j < bytes.len() {
            if bytes[j] == 0x07 {
                return Some(AnsiCode {
                    code: &str[pos..=j],
                    length: j + 1 - pos,
                });
            }
            if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                return Some(AnsiCode {
                    code: &str[pos..=j + 1],
                    length: j + 2 - pos,
                });
            }
            j += 1;
        }
        return None;
    }

    None
}

/// OSC 8 hyperlink terminator (upstream `type Osc8Terminator`, utils.ts:351).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Osc8Terminator {
    Bel,
    St,
}

/// Active OSC 8 hyperlink state (upstream `interface ActiveHyperlink`,
/// utils.ts:353-357).
#[derive(Debug, Clone)]
struct ActiveHyperlink {
    params: String,
    url: String,
    terminator: Osc8Terminator,
}

/// Result of `parse_osc8_hyperlink`: upstream returns `ActiveHyperlink | null |
/// undefined` — `undefined` (not an OSC 8 code) vs `null` (OSC 8 close with an
/// empty URL).
enum HyperlinkParse {
    NotHyperlink,
    Close,
    Open(ActiveHyperlink),
}

/// `parseOsc8Hyperlink` (utils.ts:359-377).
fn parse_osc8_hyperlink(ansi_code: &str) -> HyperlinkParse {
    if !ansi_code.starts_with("\x1b]8;") {
        return HyperlinkParse::NotHyperlink;
    }

    let terminator = if ansi_code.ends_with('\x07') {
        Osc8Terminator::Bel
    } else {
        Osc8Terminator::St
    };
    let term_len = match terminator {
        Osc8Terminator::Bel => 1,
        Osc8Terminator::St => 2,
    };
    if ansi_code.len() < 4 + term_len {
        return HyperlinkParse::NotHyperlink;
    }
    let body = &ansi_code[4..ansi_code.len() - term_len];
    let Some(separator_index) = body.find(';') else {
        return HyperlinkParse::NotHyperlink;
    };

    let params = &body[..separator_index];
    let url = &body[separator_index + 1..];
    if url.is_empty() {
        return HyperlinkParse::Close;
    }
    HyperlinkParse::Open(ActiveHyperlink {
        params: params.to_string(),
        url: url.to_string(),
        terminator,
    })
}

/// `formatOsc8Hyperlink` (utils.ts:379-381).
fn format_osc8_hyperlink(hyperlink: &ActiveHyperlink) -> String {
    match hyperlink.terminator {
        Osc8Terminator::Bel => format!("\x1b]8;{};{}\x07", hyperlink.params, hyperlink.url),
        Osc8Terminator::St => format!("\x1b]8;{};{}\x1b\\", hyperlink.params, hyperlink.url),
    }
}

/// `formatOsc8Close` (utils.ts:478-480).
fn format_osc8_close(terminator: Osc8Terminator) -> String {
    match terminator {
        Osc8Terminator::Bel => "\x1b]8;;\x07".to_string(),
        Osc8Terminator::St => "\x1b]8;;\x1b\\".to_string(),
    }
}

/// `getActiveOsc8Close` (utils.ts:482-502, b780d20aa + 229afb825): if the kept
/// prefix ends inside an active OSC 8 hyperlink, return the close sequence
/// (preserving the original BEL/ST terminator); otherwise "".
fn get_active_osc8_close(prefix: &str) -> String {
    if !prefix.contains("\x1b]8;") {
        return String::new();
    }

    let mut active_hyperlink: Option<ActiveHyperlink> = None;
    let mut i = 0;
    while i < prefix.len() {
        if let Some(ansi) = extract_ansi_code(prefix, i) {
            match parse_osc8_hyperlink(ansi.code) {
                HyperlinkParse::NotHyperlink => {}
                HyperlinkParse::Close => active_hyperlink = None,
                HyperlinkParse::Open(h) => active_hyperlink = Some(h),
            }
            i += ansi.length;
        } else {
            i += 1;
        }
    }
    match active_hyperlink {
        Some(h) => format_osc8_close(h.terminator),
        None => String::new(),
    }
}

/// Scan for the first `\x1b[` followed by a run of digits/semicolons terminated
/// by `m`, mirroring the unanchored upstream regex `/\x1b\[([\d;]*)m/`; returns
/// the parameter string between `\x1b[` and `m`.
fn extract_sgr_params(ansi_code: &str) -> Option<&str> {
    let bytes = ansi_code.as_bytes();
    let mut pos = 0;
    while pos + 1 < bytes.len() {
        if bytes[pos] == 0x1b && bytes[pos + 1] == b'[' {
            let mut j = pos + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'm' {
                return Some(&ansi_code[pos + 2..j]);
            }
            // the run is digits/semicolons only, so no ESC can hide inside
            pos = j;
        } else {
            pos += 1;
        }
    }
    None
}

/// Track active ANSI SGR codes to preserve styling across line breaks
/// (utils.ts:390-610, class `AnsiCodeTracker`).
///
/// `Clone` (V110-07): the resumable wrap saves a snapshot of the tracker at
/// its pause point (see [`TextWrapResume`]).
#[derive(Default, Clone, Debug)]
struct AnsiCodeTracker {
    // Track individual attributes separately so we can reset them specifically
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    blink: bool,
    inverse: bool,
    hidden: bool,
    strikethrough: bool,
    fg_color: Option<String>, // Stores the full code like "31" or "38;5;240"
    bg_color: Option<String>, // Stores the full code like "41" or "48;5;240"
    active_hyperlink: Option<ActiveHyperlink>,
}

impl AnsiCodeTracker {
    /// `process` (utils.ts:404-536).
    fn process(&mut self, ansi_code: &str) {
        // OSC 8 hyperlink: \x1b]8;;<url>\x1b\\ (open) or \x1b]8;;\x1b\\ (close).
        // Preserve the original terminator because some terminals only make
        // BEL-terminated links clickable. OAuth login URLs use BEL, so
        // reopening wrapped lines with ST made only the first physical line
        // clickable in those terminals.
        match parse_osc8_hyperlink(ansi_code) {
            HyperlinkParse::Open(h) => {
                self.active_hyperlink = Some(h);
                return;
            }
            HyperlinkParse::Close => {
                self.active_hyperlink = None;
                return;
            }
            HyperlinkParse::NotHyperlink => {}
        }

        if !ansi_code.ends_with('m') {
            return;
        }

        // Extract the parameters between \x1b[ and m. The upstream regex
        // /\x1b\[([\d;]*)m/ (utils.ts:420) is UNANCHORED: extractAnsiCode can
        // return a CSI code that swallowed everything up to the first
        // m/G/K/H/J (e.g. `\x1b[?25l...\x1b[31m`), and the tracker then picks
        // the first embedded `\x1b[<digits;>m` — the trailing SGR takes effect.
        let Some(params) = extract_sgr_params(ansi_code) else {
            return;
        };

        if params.is_empty() || params == "0" {
            // Full reset
            self.reset();
            return;
        }

        // Parse parameters (can be semicolon-separated)
        let parts: Vec<&str> = params.split(';').collect();
        let mut i = 0;
        while i < parts.len() {
            let code = parts[i].parse::<i32>().unwrap_or(i32::MIN);

            // Handle 256-color and RGB codes which consume multiple parameters
            if code == 38 || code == 48 {
                // 38;5;N (256 color fg) or 38;2;R;G;B (RGB fg)
                // 48;5;N (256 color bg) or 48;2;R;G;B (RGB bg)
                if parts.get(i + 1) == Some(&"5") && parts.get(i + 2).is_some() {
                    // 256 color: 38;5;N or 48;5;N
                    let color_code = format!("{};{};{}", parts[i], parts[i + 1], parts[i + 2]);
                    if code == 38 {
                        self.fg_color = Some(color_code);
                    } else {
                        self.bg_color = Some(color_code);
                    }
                    i += 3;
                    continue;
                } else if parts.get(i + 1) == Some(&"2") && parts.get(i + 4).is_some() {
                    // RGB color: 38;2;R;G;B or 48;2;R;G;B
                    let color_code = format!(
                        "{};{};{};{};{}",
                        parts[i],
                        parts[i + 1],
                        parts[i + 2],
                        parts[i + 3],
                        parts[i + 4]
                    );
                    if code == 38 {
                        self.fg_color = Some(color_code);
                    } else {
                        self.bg_color = Some(color_code);
                    }
                    i += 5;
                    continue;
                }
            }

            // Standard SGR codes
            match code {
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                5 => self.blink = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strikethrough = true,
                21 => self.bold = false, // Some terminals
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strikethrough = false,
                39 => self.fg_color = None, // Default fg
                49 => self.bg_color = None, // Default bg
                // Standard foreground colors 30-37, 90-97
                _ if (30..=37).contains(&code) || (90..=97).contains(&code) => {
                    self.fg_color = Some(code.to_string());
                }
                // Standard background colors 40-47, 100-107
                _ if (40..=47).contains(&code) || (100..=107).contains(&code) => {
                    self.bg_color = Some(code.to_string());
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// `reset` (utils.ts:538-550). SGR reset does not affect OSC 8 hyperlink state.
    fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.inverse = false;
        self.hidden = false;
        self.strikethrough = false;
        self.fg_color = None;
        self.bg_color = None;
    }

    /// Clear all state for reuse (`clear`, utils.ts:553-556).
    #[allow(dead_code)]
    fn clear(&mut self) {
        self.reset();
        self.active_hyperlink = None;
    }

    /// `getActiveCodes` (utils.ts:558-576).
    fn get_active_codes(&self) -> String {
        let mut codes: Vec<&str> = Vec::new();
        if self.bold {
            codes.push("1");
        }
        if self.dim {
            codes.push("2");
        }
        if self.italic {
            codes.push("3");
        }
        if self.underline {
            codes.push("4");
        }
        if self.blink {
            codes.push("5");
        }
        if self.inverse {
            codes.push("7");
        }
        if self.hidden {
            codes.push("8");
        }
        if self.strikethrough {
            codes.push("9");
        }
        if let Some(fg_color) = &self.fg_color {
            codes.push(fg_color);
        }
        if let Some(bg_color) = &self.bg_color {
            codes.push(bg_color);
        }

        let mut result = if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        };
        if let Some(hyperlink) = &self.active_hyperlink {
            result.push_str(&format_osc8_hyperlink(hyperlink));
        }
        result
    }

    /// `hasActiveCodes` (utils.ts:578-592). Not called within utils.ts itself;
    /// kept for the T12 component ports (upstream also only defines it).
    #[allow(dead_code)]
    fn has_active_codes(&self) -> bool {
        self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.blink
            || self.inverse
            || self.hidden
            || self.strikethrough
            || self.fg_color.is_some()
            || self.bg_color.is_some()
            || self.active_hyperlink.is_some()
    }

    /// `getActiveBackgroundCode` (utils.ts:694-697): only the background
    /// color active at the end of the tracked text.
    fn get_active_background_code(&self) -> String {
        self.bg_color
            .as_ref()
            .map(|code| format!("\x1b[{code}m"))
            .unwrap_or_default()
    }

    /// Get reset codes for attributes that need to be turned off at line end
    /// (`getLineEndReset`, utils.ts:600-609). Underline must be closed to
    /// prevent bleeding into padding. Active OSC 8 hyperlinks must be closed
    /// and re-opened on the next line. Returns empty string if no attributes
    /// need closing.
    fn get_line_end_reset(&self) -> String {
        let mut result = String::new();
        if self.underline {
            result.push_str("\x1b[24m"); // Underline off only
        }
        if let Some(hyperlink) = &self.active_hyperlink {
            // Re-opened at line start via getActiveCodes()
            result.push_str(&format_osc8_close(hyperlink.terminator));
        }
        result
    }
}

/// `updateTrackerFromText` (utils.ts:612-623).
fn update_tracker_from_text(text: &str, tracker: &mut AnsiCodeTracker) {
    let mut i = 0;
    while i < text.len() {
        if let Some(ansi_result) = extract_ansi_code(text, i) {
            tracker.process(ansi_result.code);
            i += ansi_result.length;
        } else {
            let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
            i += ch.len_utf8();
        }
    }
}

/// Return only the background color active at the end of an ANSI-styled
/// string (`getActiveBackgroundAnsi`, utils.ts:746-751 @ 9841914,
/// 457ae8c79). The redesigned scrollbar keeps the underlying cell
/// background beneath the overlay glyph by re-emitting this code after the
/// style reset (layout.ts:276).
pub fn get_active_background_ansi(text: &str) -> String {
    let mut tracker = AnsiCodeTracker::default();
    update_tracker_from_text(text, &mut tracker);
    tracker.get_active_background_code()
}

/// ECMA-262 `\s` (WhiteSpace + LineTerminator + U+FEFF). Differs from Rust's
/// `char::is_whitespace` (White_Space property): JS includes U+FEFF and
/// excludes U+0085. Public char-level form for consumers normalizing
/// user text against JS regex `\s` semantics (e.g. the alt-screen search
/// corpus/query normalization — rc.12 review nit: those previously used
/// `char::is_whitespace`, diverging on U+FEFF).
pub fn is_js_whitespace_char(c: char) -> bool {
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

fn is_js_whitespace(c: char) -> bool {
    is_js_whitespace_char(c)
}

/// JS `trimEnd` semantics (ECMA-262 `\s` set).
fn trim_end_js(s: &str) -> &str {
    let mut end = s.len();
    for (i, c) in s.char_indices().rev() {
        if is_js_whitespace(c) {
            end = i;
        } else {
            break;
        }
    }
    &s[..end]
}

/// JS `trim() === ""` — the token consists entirely of `\s` characters
/// (empty strings pass, matching `"".trim() === ""`).
fn is_all_js_whitespace(s: &str) -> bool {
    s.chars().all(is_js_whitespace)
}

/// `flushCurrent` in `splitIntoTokensWithAnsi` (utils.ts:635-641).
fn flush_current(
    current: &mut String,
    current_kind: &mut Option<SegmentKind>,
    tokens: &mut Vec<String>,
) {
    if current.is_empty() {
        return;
    }
    tokens.push(std::mem::take(current));
    *current_kind = None;
}

/// Split text into words while keeping ANSI codes attached
/// (`splitIntoTokensWithAnsi`, utils.ts:628-702).
fn split_into_tokens_with_ansi(text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut pending_ansi = String::new(); // ANSI codes waiting to be attached to next visible content
    let mut current_kind: Option<SegmentKind> = None;
    let mut i = 0;

    while i < text.len() {
        if let Some(ansi_result) = extract_ansi_code(text, i) {
            // Hold ANSI codes separately - they'll be attached to the next visible char
            pending_ansi.push_str(ansi_result.code);
            i += ansi_result.length;
            continue;
        }

        let end = next_ansi_start(text, i);

        for segment in iter_graphemes(&text[i..end]) {
            let segment_is_space = segment == " ";
            if !segment_is_space && cjk_break_regex(segment) {
                flush_current(&mut current, &mut current_kind, &mut tokens);
                let token = pending_ansi.clone() + segment;
                pending_ansi.clear();
                tokens.push(token);
                continue;
            }

            let segment_kind = if segment_is_space {
                SegmentKind::Space
            } else {
                SegmentKind::Word
            };
            if !current.is_empty() && current_kind != Some(segment_kind) {
                flush_current(&mut current, &mut current_kind, &mut tokens);
            }

            // Attach any pending ANSI codes to this visible character
            if !pending_ansi.is_empty() {
                current.push_str(&pending_ansi);
                pending_ansi.clear();
            }

            current_kind = Some(segment_kind);
            current.push_str(segment);
        }

        i = end;
    }

    // Handle any remaining pending ANSI codes (attach to last token)
    if !pending_ansi.is_empty() {
        if !current.is_empty() {
            current.push_str(&pending_ansi);
        } else if let Some(last) = tokens.last_mut() {
            last.push_str(&pending_ansi);
        } else {
            current = pending_ansi;
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SegmentKind {
    Space,
    Word,
}

/// Port of the `cjkBreakRegex` constant (utils.ts:48-49):
/// `[\p{Script_Extensions=Han}\p{Script_Extensions=Hiragana}\p{Script_Extensions=Katakana}\p{Script_Extensions=Hangul}\p{Script_Extensions=Bopomofo}]`
/// used as `cjkBreakRegex.test(segment)`: true if the segment contains any
/// character whose Script_Extensions includes one of the five CJK scripts.
pub fn cjk_break_regex(segment: &str) -> bool {
    segment
        .chars()
        .any(|c| in_ranges(c as u32, CJK_BREAK_RANGES))
}

/// The `(?=\p{Punctuation})cjkBreakRegex` arm of upstream
/// `cjkPunctuationRegex` (utils.ts:57-62, #9746 `bfa686240`), precomputed
/// as ranges: the CJK-script characters whose Unicode general category is
/// punctuation (`\p{P}` — same tables the `regex` crate uses at runtime).
static CJK_PUNCTUATION_RANGES: &[(u32, u32)] = &[
    (0x00B7, 0x00B7),
    (0x3001, 0x3003),
    (0x3008, 0x3011),
    (0x3014, 0x301F),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x30A0, 0x30A0),
    (0x30FB, 0x30FB),
    (0xFE45, 0xFE46),
    (0xFF61, 0xFF65),
    (0x16FE2, 0x16FE2),
];

/// The explicit full-width arm of `cjkPunctuationRegex`
/// (`[，．：；！？（）［］｛｝“”‘’…—]`, utils.ts:61): full-width punctuation
/// whose Script_Extensions does not include the CJK scripts, so the
/// intersection above misses it.
const CJK_PUNCTUATION_EXPLICIT: [char; 18] = [
    '，', '．', '：', '；', '！', '？', '（', '）', '［', '］', '｛', '｝', '“', '”', '‘', '’',
    '…', '—',
];

/// Character-class contents for the CJK punctuation half of
/// `autocompleteSeparatorRegex` (utils.ts:63, #9746) — embedded into the
/// editor trigger/debounce patterns (editor.ts:254-267).
pub const CJK_PUNCTUATION_CLASS_CONTENT: &str = "\u{00B7}\u{3001}-\u{3003}\u{3008}-\u{3011}\u{3014}-\u{301F}\u{3030}\u{303D}\u{30A0}\u{30FB}\u{FE45}-\u{FE46}\u{FF61}-\u{FF65}\u{16FE2}\u{FF0C}\u{FF0E}\u{FF1A}\u{FF1B}\u{FF01}\u{FF1F}\u{FF08}\u{FF09}\u{FF3B}\u{FF3D}\u{FF5B}\u{FF5D}\u{201C}\u{201D}\u{2018}\u{2019}\u{2026}\u{2014}";

/// `cjkPunctuationRegex` (utils.ts:57-62, #9746 `bfa686240`): CJK letters
/// remain part of words and paths; only punctuation can separate prose
/// from completions.
pub fn is_cjk_punctuation_char(c: char) -> bool {
    CJK_PUNCTUATION_EXPLICIT.contains(&c) || in_ranges(c as u32, CJK_PUNCTUATION_RANGES)
}

/// `autocompleteSeparatorRegex` (utils.ts:63, #9746): JS whitespace or
/// CJK punctuation.
pub fn is_autocomplete_separator(c: char) -> bool {
    is_js_whitespace(c) || is_cjk_punctuation_char(c)
}

/// Wrap text with ANSI codes preserved (utils.ts:715-738, `wrapTextWithAnsi`).
///
/// ONLY does word wrapping - NO padding, NO background colors.
/// Returns lines where each line is <= width visible chars.
/// Active ANSI codes are preserved across line breaks.
///
/// - `text` - Text to wrap (may contain ANSI codes and newlines)
/// - `width` - Maximum visible width per line
/// - Returns: Array of wrapped lines (NOT padded to width)
pub fn wrap_text_with_ansi(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }

    // Handle newlines by processing each line separately
    // Track ANSI state across lines so styles carry over after literal newlines
    let input_lines = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut result: Vec<String> = Vec::new();
    let mut tracker = AnsiCodeTracker::default();

    for input_line in input_lines.split('\n') {
        // Prepend active ANSI codes from previous lines (except for first line)
        let prefix = if result.is_empty() {
            String::new()
        } else {
            tracker.get_active_codes()
        };
        let wrapped_lines = wrap_single_line(&(prefix + input_line), width);
        result.extend(wrapped_lines);
        // Update tracker with codes from this line for next iteration
        update_tracker_from_text(input_line, &mut tracker);
    }

    if result.is_empty() {
        result.push(String::new());
    }
    result
}

/// `wrapSingleLine` (utils.ts:740-819).
fn wrap_single_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }

    let visible_length = visible_width(line);
    if visible_length <= width {
        return vec![line.to_string()];
    }

    let mut state = LineLoop::start();
    let tokens = split_into_tokens_with_ansi(line);
    run_tokens(&tokens, width, &mut state);
    finish_line(state)
}

/// The loop variables of `wrapSingleLine`'s token loop (V110-07): the lines
/// already emitted by this input line (untrimmed; `finish_line` trims them
/// like the original does at the end), the open output line with its visible
/// width, and the ANSI tracker. [`run_tokens`] is the original loop body and
/// [`TextWrapResume`] pauses and resumes it.
#[derive(Clone, Debug)]
struct LineLoop {
    wrapped: Vec<String>,
    current_line: String,
    current_visible_length: usize,
    tracker: AnsiCodeTracker,
}

impl LineLoop {
    fn start() -> Self {
        LineLoop {
            wrapped: Vec::new(),
            current_line: String::new(),
            current_visible_length: 0,
            tracker: AnsiCodeTracker::default(),
        }
    }
}

/// The token loop of `wrapSingleLine` (utils.ts:760-813).
fn run_tokens(tokens: &[String], width: usize, state: &mut LineLoop) {
    for token in tokens {
        let token_visible_length = visible_width(token);
        let is_whitespace = is_all_js_whitespace(token);

        // Token itself is too long - break it character by character
        if token_visible_length > width && !is_whitespace {
            if !state.current_line.is_empty() {
                // Add specific reset for underline only (preserves background)
                let line_end_reset = state.tracker.get_line_end_reset();
                if !line_end_reset.is_empty() {
                    state.current_line.push_str(&line_end_reset);
                }
                state.wrapped.push(std::mem::take(&mut state.current_line));
                // (upstream also assigns currentVisibleLength = 0 here; the
                // value is overwritten below before being read, so it is dropped)
            }

            // Break long token - breakLongWord handles its own resets
            let broken = break_long_word(token, width, &mut state.tracker);
            for broken_line in &broken[..broken.len() - 1] {
                state.wrapped.push(broken_line.clone());
            }
            state.current_line = broken.last().cloned().unwrap_or_default();
            state.current_visible_length = visible_width(&state.current_line);
            continue;
        }

        // Check if adding this token would exceed width
        let total_needed = state.current_visible_length + token_visible_length;

        if total_needed > width && state.current_visible_length > 0 {
            // Trim trailing whitespace, then add underline reset (not full
            // reset, to preserve background)
            let mut line_to_wrap = trim_end_js(&state.current_line).to_string();
            let line_end_reset = state.tracker.get_line_end_reset();
            if !line_end_reset.is_empty() {
                line_to_wrap.push_str(&line_end_reset);
            }
            state.wrapped.push(line_to_wrap);
            if is_whitespace {
                // Don't start new line with whitespace
                state.current_line = state.tracker.get_active_codes();
                state.current_visible_length = 0;
            } else {
                state.current_line = state.tracker.get_active_codes() + token;
                state.current_visible_length = token_visible_length;
            }
        } else {
            // Add to current line
            state.current_line.push_str(token);
            state.current_visible_length += token_visible_length;
        }

        update_tracker_from_text(token, &mut state.tracker);
    }
}

/// The end of `wrapSingleLine`: push the open line, keep at least one
/// line, and trim what this input line emitted (utils.ts:813-819).
fn finish_line(state: LineLoop) -> Vec<String> {
    let LineLoop {
        mut wrapped,
        current_line,
        ..
    } = state;
    if !current_line.is_empty() {
        // No reset at end of final line - let caller handle it
        wrapped.push(current_line);
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
        .into_iter()
        .map(|line| trim_end_js(&line).to_string())
        .collect()
}

/// `PUNCTUATION_REGEX` (utils.ts:821): the punctuation character class
/// `/[(){}[\]<>.,;:'"!?+\-=*/\\|&%^$#@~`]/`.
pub const PUNCTUATION_REGEX: &str = "(){}[]<>.,;:'\"!?+-=*/\\|&%^$#@~`";

/// Check if a character is whitespace (`isWhitespaceChar`, utils.ts:826-828;
/// ECMA-262 `\s`).
pub fn is_whitespace_char(char: &str) -> bool {
    char.chars().any(is_js_whitespace)
}

/// Check if a character is punctuation (`isPunctuationChar`, utils.ts:833-835).
pub fn is_punctuation_char(char: &str) -> bool {
    char.chars().any(|c| PUNCTUATION_REGEX.contains(c))
}

/// `breakLongWord` (utils.ts:837-904): break a long word grapheme by grapheme,
/// keeping ANSI codes attached; handles its own line-end resets.
fn break_long_word(word: &str, width: usize, tracker: &mut AnsiCodeTracker) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current_line = tracker.get_active_codes();
    let mut current_width = 0usize;
    break_long_word_into(
        word,
        width,
        &mut current_line,
        &mut current_width,
        tracker,
        &mut lines,
    );
    if !current_line.is_empty() {
        // No reset at end of final segment - caller handles continuation
        lines.push(current_line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// The grapheme loop of `breakLongWord` over `word`, continuing from an open
/// line (`current_line`, `current_width` — the tracker's active codes and
/// width 0 where `break_long_word` starts) and pushing every line it
/// completes to `lines`; the remainder stays in `current_line`/`current_width`
/// (V110-07: [`TextWrapResume`] pauses a long word here).
#[allow(clippy::too_many_arguments)]
fn break_long_word_into(
    word: &str,
    width: usize,
    current_line: &mut String,
    current_width: &mut usize,
    tracker: &mut AnsiCodeTracker,
    lines: &mut Vec<String>,
) {
    // ANSI codes and visible content are handled differently (ANSI codes are
    // not graphemes), so walk the non-ANSI runs between the codes and
    // process each run's graphemes as it is found. This is the same pass
    // order as collecting every segment first, without materializing one
    // segment per grapheme (a 40 KiB single-word line used to allocate a
    // 40,000-entry vector on every wrap).
    let mut i = 0;

    while i < word.len() {
        if let Some(ansi_result) = extract_ansi_code(word, i) {
            current_line.push_str(ansi_result.code);
            tracker.process(ansi_result.code);
            i += ansi_result.length;
            continue;
        }

        let end = next_ansi_start(word, i);
        // Segment this non-ANSI portion into graphemes
        for grapheme in iter_graphemes(&word[i..end]) {
            let grapheme_width = visible_width(grapheme);

            if *current_width + grapheme_width > width {
                // Add specific reset for underline only (preserves background)
                let line_end_reset = tracker.get_line_end_reset();
                if !line_end_reset.is_empty() {
                    current_line.push_str(&line_end_reset);
                }
                lines.push(std::mem::take(current_line));
                *current_line = tracker.get_active_codes();
                *current_width = 0;
            }

            current_line.push_str(grapheme);
            *current_width += grapheme_width;
        }
        i = end;
    }
}

/// First byte at or after `from` where [`extract_ansi_code`] starts a code, or
/// the text length. Escape bytes that do not start a recognized code
/// (unterminated or unsupported sequences) belong to the surrounding
/// non-ANSI run, exactly as the previous byte-by-byte scan treated them; a
/// byte search replaces one `extract_ansi_code` call per character.
fn next_ansi_start(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        match bytes[index..].iter().position(|&byte| byte == 0x1b) {
            None => return bytes.len(),
            Some(offset) => {
                let candidate = index + offset;
                if extract_ansi_code(text, candidate).is_some() {
                    return candidate;
                }
                index = candidate + 1;
            }
        }
    }
    bytes.len()
}

/// The newline normalization of `wrapTextWithAnsi` (utils.ts:715-719): CRLF
/// and lone CR become LF.
fn normalize_wrap_text(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_owned()
    }
}

/// Resumable state of [`wrap_text_with_ansi`] for one growing text (V110-07
/// R4.1.1: "只换行新增尾部").
///
/// The wrap is a left-to-right loop over the normalized text: every input
/// line before the last one is closed (its output is final and the
/// cross-line ANSI tracker is advanced past it), and the open (last) input
/// line pauses at a breakpoint — right before its last token, or inside a
/// long word right after its last processed grapheme — keeping the loop
/// variables ([`LineLoop`]) and how far the text was consumed. A text that
/// continues this one at the same width continues from there: the paused token
/// is re-tokenized together with the appended bytes (so a word that grows is
/// seen whole), then every new line runs through the original loop. The
/// output equals a full wrap of the new text —
/// `resumed_wrap_matches_the_full_wrap` checks it against
/// `wrap_text_with_ansi` on random append sequences — because the
/// continuation is the same loop resumed from its own variables; the only
/// bytes it re-reads are the ones after the pause point.
///
/// A width change, a rewrite of the bytes before the pause point, or a
/// character that merges with a grapheme the state already classified (a
/// combining mark, ZWJ, variation selector, ...) falls back to a full wrap
/// (see [`TextWrapResume::can_resume`]).
#[derive(Debug, Clone)]
pub struct TextWrapResume {
    width: usize,
    /// The normalized text the state describes.
    text: String,
    /// Final output lines of every closed input line.
    lines: Vec<String>,
    /// The open input line; `None` when the text ended with a newline.
    open: Option<OpenLine>,
    /// Cross-line tracker after the last closed input line.
    tracker: AnsiCodeTracker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `prefix + line` fit in one line so far: the short path of
    /// `wrap_single_line`, which returns the line untrimmed.
    Unstarted,
    /// Paused right before the line's last token (a short one), which is
    /// kept unapplied in [`OpenLine::paused`]; `consumed` is its start.
    Tokens,
    /// Paused inside a long word after its last processed grapheme;
    /// `consumed` is the end of the processed input.
    Word,
}

#[derive(Debug, Clone)]
struct OpenLine {
    /// Byte offset of this input line in `TextWrapResume::text`.
    start: usize,
    /// Bytes of the input line consumed so far (the pause offset).
    consumed: usize,
    /// Active codes of the previous lines, prepended to this input line by
    /// `wrap_text_with_ansi`; empty for the first line.
    prefix: String,
    phase: Phase,
    /// The loop variables at the pause point (`wrapped` holds the lines
    /// this input line already completed, trimmed).
    state: LineLoop,
    /// The paused last token of [`Phase::Tokens`].
    paused: Option<String>,
    /// Kind of the last visible grapheme of a paused long word ([`Phase::Word`]):
    /// the appended bytes continue the word only while their first grapheme
    /// is of the same kind (`splitIntoTokensWithAnsi` ends a token at a kind
    /// change and at every CJK segment, which is always a token of its own).
    word_tail_kind: Option<TailKind>,
}

impl TextWrapResume {
    /// Full wrap of `text` at `width` that also records the pause state.
    /// `text` is the input of [`wrap_text_with_ansi`] (not yet normalized).
    pub fn wrap(text: &str, width: usize) -> (Vec<String>, Self) {
        let normalized = normalize_wrap_text(text);
        let mut resume = TextWrapResume {
            width,
            text: normalized.clone(),
            lines: Vec::new(),
            open: None,
            tracker: AnsiCodeTracker::default(),
        };
        resume.run_over_new_lines(0);
        let lines = resume.output();
        (lines, resume)
    }

    /// Whether `text` continues this state at the same width: the bytes the
    /// state already read (up to the pause point) are unchanged, and the bytes
    /// after the pause point are either appended or the old text's trailing
    /// codes.
    ///
    /// The bytes after the pause point are re-read, so a themed streaming
    /// preview — whose closing reset codes move to the new end while the
    /// visible content grows — keeps resuming. A rewritten tail with *visible*
    /// content does not: it can re-tokenize the token in front of the pause
    /// point (a rewritten `中` tail continues the word before it) or change
    /// the trailing whitespace a whole-text wrap would keep, so those texts
    /// take the whole-text wrap. `can_resume` used to check only the pause
    /// point and then index the new text at the old text's length, which is
    /// not a char boundary once a rewrite moves a multi-byte character across
    /// it — the `rpi-tui-driver` panic `start byte index N is not a char
    /// boundary` (KI-25).
    pub fn can_resume(&self, text: &str, width: usize) -> bool {
        if width != self.width {
            return false;
        }
        let normalized = normalize_wrap_text(text);
        let pause = match &self.open {
            Some(open) => open.start + open.consumed,
            None => self.text.len(),
        };
        // A shortened rewrite (the new text is a strict prefix of the old
        // one) is not an append: whole-text wrap (review round 1, P2-2).
        if normalized.len() < self.text.len() {
            return false;
        }
        // The state's output for the bytes before the pause point is final:
        // they must be the same bytes in the new text (this also makes the
        // pause point a char boundary of both).
        if normalized.len() < pause
            || normalized.as_bytes()[..pause] != self.text.as_bytes()[..pause]
        {
            return false;
        }
        // An unterminated escape sequence — in the old text, or in the tail
        // that is re-read — can be completed by the appended bytes and would
        // then swallow bytes this state read as text: `extract_ansi_code`
        // scans a CSI up to its final byte across anything in between.
        if has_incomplete_escape(&self.text) || has_incomplete_escape(&normalized[pause..]) {
            return false;
        }
        // Only an extension or a codes-only tail resumes (see above). The
        // codes attach forward to the appended visible content in a
        // whole-text wrap exactly as the resumed loop attaches them.
        let codes_only_tail = split_trailing_codes(&self.text[pause..]).0.is_empty();
        if !codes_only_tail && !normalized.starts_with(self.text.as_str()) {
            return false;
        }
        // Both boundaries must be char boundaries of the new text and the
        // character at them must not merge with the grapheme in front of it
        // (a combining mark, ZWJ or variation selector re-segments a grapheme
        // the state already classified). `merges_with_neighbour` answers
        // `false` for an offset that is not a char boundary, which is the
        // fallback the panic above needs.
        merges_with_neighbour(&normalized, pause)
            && merges_with_neighbour(&normalized, self.text.len())
    }

    /// Wrap `text` by continuing from the pause point (the caller checked
    /// [`Self::can_resume`]).
    pub fn resume(&mut self, text: &str) -> Vec<String> {
        let normalized = normalize_wrap_text(text);
        let from = match &self.open {
            Some(open) => open.start + open.consumed,
            None => self.text.len(),
        };
        self.text = normalized.clone();
        self.run_over_new_lines(from);
        self.output()
    }

    /// Continue the open line from `from` (a byte offset into `self.text`),
    /// close it if the text goes on with a newline, and run every further
    /// line through the outer loop of `wrap_text_with_ansi`.
    fn run_over_new_lines(&mut self, from: usize) {
        let mut cursor = from;
        if let Some(open) = self.open.take() {
            self.open = Some(open);
            let line_end = self.text[from..]
                .find('\n')
                .map_or(self.text.len(), |index| from + index);
            self.continue_open_line(from, line_end);
            // Invariant: `continue_open_line` always puts the open line back.
            let open = self.open.take().expect("the open line stays open");
            if line_end < self.text.len() {
                // The newline at `line_end` closes the line.
                let line_start = open.start;
                self.close_open_line(open, line_end);
                update_tracker_from_text(&self.text[line_start..line_end], &mut self.tracker);
                cursor = line_end + 1;
            } else {
                self.open = Some(open);
                return;
            }
        }
        while cursor < self.text.len() {
            let rest = &self.text[cursor..];
            let prefix: String = if self.lines.is_empty() {
                String::new()
            } else {
                self.tracker.get_active_codes()
            };
            match rest.find('\n') {
                Some(newline) => {
                    let input_line = &rest[..newline];
                    let wrapped_lines = wrap_single_line(&(prefix + input_line), self.width);
                    self.lines.extend(wrapped_lines);
                    update_tracker_from_text(input_line, &mut self.tracker);
                    cursor += newline + 1;
                }
                None => {
                    let mut open = OpenLine {
                        start: cursor,
                        consumed: 0,
                        prefix,
                        phase: Phase::Unstarted,
                        state: LineLoop::start(),
                        paused: None,
                        word_tail_kind: None,
                    };
                    if line_fits(&open.prefix, rest, self.width) {
                        open.consumed = rest.len();
                    } else {
                        let tokens = split_into_tokens_with_ansi(&(open.prefix.clone() + rest));
                        open.phase = Phase::Tokens;
                        let leading = open.prefix.len();
                        self.open = Some(open);
                        self.run_paused(tokens, cursor, leading);
                        // Invariant: `run_paused` never drops the open line.
                        open = self.open.take().expect("run_paused keeps the open line");
                    }
                    self.open = Some(open);
                    return;
                }
            }
        }
        // The text ends with a newline: `split('\n')` yields a trailing
        // empty input line, which is the open line (it wraps to the active
        // codes, or to an empty line).
        let prefix: String = if self.lines.is_empty() {
            String::new()
        } else {
            self.tracker.get_active_codes()
        };
        self.open = Some(OpenLine {
            start: self.text.len(),
            consumed: 0,
            prefix,
            phase: Phase::Unstarted,
            state: LineLoop::start(),
            paused: None,
            word_tail_kind: None,
        });
    }

    /// Continue the open line over `self.text[from..line_end]`.
    fn continue_open_line(&mut self, from: usize, line_end: usize) {
        let Some(mut open) = self.open.take() else {
            return;
        };
        let width = self.width;
        let line_start = open.start;
        let line_rest = self.text[from..line_end].to_owned();
        match open.phase {
            Phase::Unstarted => {
                let input_line = self.text[line_start..line_end].to_owned();
                if line_fits(&open.prefix, &input_line, width) {
                    open.consumed = input_line.len();
                    self.open = Some(open);
                } else {
                    let tokens = split_into_tokens_with_ansi(&(open.prefix.clone() + &input_line));
                    open.phase = Phase::Tokens;
                    open.consumed = 0;
                    let leading = open.prefix.len();
                    self.open = Some(open);
                    self.run_paused(tokens, line_start, leading);
                }
            }
            Phase::Tokens => {
                let tokens = split_into_tokens_with_ansi(&line_rest);
                self.open = Some(open);
                self.run_paused(tokens, from, 0);
            }
            Phase::Word => {
                let tokens = split_into_tokens_with_ansi(&line_rest);
                self.open = Some(open);
                self.continue_word(tokens, from);
            }
        }
    }

    /// The paused token loop over `tokens` (the tokens of the input line
    /// from `from`): every token but the last runs through [`run_tokens`];
    /// a long last token pauses inside the word ([`Phase::Word`]), a short
    /// one stays unapplied ([`Phase::Tokens`]) so an append can extend it.
    ///
    /// `leading` is the number of leading bytes of `tokens` that are not
    /// part of the text (the active-code prefix a whole line is tokenized
    /// with); they do not count towards `consumed`.
    fn run_paused(&mut self, tokens: Vec<String>, from: usize, leading: usize) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let width = self.width;
        let Some((last, head)) = tokens.split_last() else {
            // Nothing left to read: the tail after the pause point is empty,
            // so the paused token — a copy of the *old* text's last token —
            // is not part of this text any more. Dropping it keeps
            // `close_open_line`/`output` from applying bytes that were
            // rewritten away (a line that now ends right after the pause
            // point closed with a stale `中` in KI-25).
            open.paused = None;
            return;
        };
        run_tokens(head, width, &mut open.state);
        // The prefix (if any) is the head of the first token; it is not
        // text and does not count towards `consumed`.
        let last_is_first = head.is_empty();
        let head_bytes: usize =
            head.iter().map(String::len).sum::<usize>() - if last_is_first { 0 } else { leading };
        let (word, _trailing_codes) = split_trailing_codes(last);
        let word_bytes = word.len() - if last_is_first { leading } else { 0 };
        let last_visible = visible_width(word);
        // Classified by its visible part: codes after the last grapheme
        // are pending in a full wrap of a longer text, and an all-space
        // token never breaks as a long word (the paused output below still
        // applies the token with its codes, as `wrap_single_line` does).
        if last_visible > width && !is_all_js_whitespace(word) {
            // The long-word branch of `run_tokens`, paused after the word's
            // last visible grapheme instead of finishing `break_long_word`.
            // Codes after that grapheme stay unconsumed: the next append
            // re-tokenizes them with the appended bytes, exactly as a full
            // wrap would attach them to whatever visible character follows.
            if !open.state.current_line.is_empty() {
                let line_end_reset = open.state.tracker.get_line_end_reset();
                if !line_end_reset.is_empty() {
                    open.state.current_line.push_str(&line_end_reset);
                }
                open.state
                    .wrapped
                    .push(std::mem::take(&mut open.state.current_line));
            }
            let mut current_line = open.state.tracker.get_active_codes();
            let mut current_width = 0usize;
            break_long_word_into(
                word,
                width,
                &mut current_line,
                &mut current_width,
                &mut open.state.tracker,
                &mut open.state.wrapped,
            );
            open.state.current_line = current_line;
            open.state.current_visible_length = current_width;
            open.phase = Phase::Word;
            open.paused = None;
            open.word_tail_kind = last_visible_kind(word);
            open.consumed = from + head_bytes + word_bytes - open.start;
        } else if word.is_empty() && !open.state.current_line.is_empty() {
            // Codes only, and the open line already has visible content:
            // these are pending trailing codes. A full wrap attaches them to
            // the token in front of them (a broken long word takes them
            // without a width check), so the pause keeps them unconsumed in
            // the pending-codes phase instead of pausing on them as a token
            // — `run_tokens` would push a full line before them and put them
            // on the next line (KI-25).
            open.phase = Phase::Word;
            open.paused = None;
            open.word_tail_kind = last_visible_kind(&open.state.current_line);
            open.consumed = from + head_bytes - open.start;
        } else {
            open.phase = Phase::Tokens;
            open.paused = Some(last.clone());
            open.consumed = from + head_bytes - open.start;
        }
        trim_wrapped(&mut open.state.wrapped);
    }

    /// Continue a paused long word with the tokens of the rest of the input
    /// line: a first token that extends the word (its first visible grapheme
    /// is neither a space nor a CJK break — the two ways
    /// `splitIntoTokensWithAnsi` ends a word) continues `break_long_word`;
    /// otherwise the word ends as `break_long_word` ends it and the loop
    /// takes the tokens from there.
    fn continue_word(&mut self, tokens: Vec<String>, from: usize) {
        // Nothing new to read (the same text wrapped again): the pause state
        // stays exactly as it is. Falling through used to run `end_word` and
        // turn the pause into a `Phase::Tokens` one, so the next append
        // re-tokenized the tail instead of continuing the word and the codes
        // between them landed on the wrong line (KI-25).
        if tokens.is_empty() {
            return;
        }
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let mut tokens = tokens;
        let mut cursor = from;
        let tail_kind = open.word_tail_kind;
        let continuation = tokens.first().and_then(|first| {
            continues_word(first, tail_kind).then(|| {
                let (word, trailing_codes) = split_trailing_codes(first);
                (word.to_owned(), trailing_codes.len())
            })
        });
        if let Some((word, trailing_codes)) = continuation {
            // Only the visible part of the continuation is consumed; codes
            // after its last grapheme wait for the next append (see
            // `run_paused`).
            if word.is_empty() {
                return;
            }
            break_long_word_into(
                &word,
                self.width,
                &mut open.state.current_line,
                &mut open.state.current_visible_length,
                &mut open.state.tracker,
                &mut open.state.wrapped,
            );
            cursor += word.len();
            open.consumed = cursor - open.start;
            tokens.remove(0);
            trim_wrapped(&mut open.state.wrapped);
            if tokens.is_empty() || trailing_codes != 0 {
                return;
            }
        }
        end_word(&mut open.state);
        open.phase = Phase::Tokens;
        self.run_paused(tokens, cursor, 0);
    }

    /// The line closes: apply the paused token / end the word as the loop
    /// would, finish the line like `wrap_single_line` and keep its lines.
    fn close_open_line(&mut self, open: OpenLine, line_end: usize) {
        let width = self.width;
        let mut open = open;
        match open.phase {
            Phase::Unstarted => {
                // The short path returns the line untrimmed.
                let input_line = &self.text[open.start..open.start + open.consumed];
                self.lines.push(format!("{}{}", open.prefix, input_line));
            }
            Phase::Tokens => {
                if let Some(paused) = open.paused.take() {
                    run_tokens(std::slice::from_ref(&paused), width, &mut open.state);
                }
                self.lines.extend(finish_line(open.state));
            }
            Phase::Word => {
                // The codes after the word's last grapheme (left unconsumed
                // for the next append) are appended as `break_long_word`
                // would, then the line finishes.
                open.state
                    .current_line
                    .push_str(&self.text[open.start + open.consumed..line_end]);
                end_word(&mut open.state);
                self.lines.extend(finish_line(open.state));
            }
        }
        self.open = None;
    }

    /// The current output: the closed lines, then the open line as
    /// `wrap_single_line` would emit it right now.
    fn output(&self) -> Vec<String> {
        let mut result = self.lines.clone();
        match &self.open {
            None => {
                if result.is_empty() {
                    result.push(String::new());
                }
            }
            Some(open) => match open.phase {
                Phase::Unstarted => {
                    let input_line = &self.text[open.start..];
                    result.push(format!("{}{}", open.prefix, input_line));
                }
                _ => result.extend(open_output(
                    open,
                    self.width,
                    &self.text[open.start + open.consumed..],
                )),
            },
        }
        result
    }
}

/// The short path of `wrap_single_line` for a line that carries a prefix of
/// active codes.
fn line_fits(prefix: &str, line: &str, width: usize) -> bool {
    let visible_length = if prefix.is_empty() {
        visible_width(line)
    } else {
        visible_width(&format!("{prefix}{line}"))
    };
    visible_length <= width
}

/// `wrap_single_line` trims every line it emits at the end; the open line's
/// completed lines are trimmed as soon as they are complete.
fn trim_wrapped(wrapped: &mut [String]) {
    for line in wrapped.iter_mut() {
        *line = trim_end_js(line).to_string();
    }
}

/// Whether `text` is a char boundary at `at` and the character after it does
/// not merge with the grapheme in front of it (a combining mark, ZWJ or
/// variation selector there re-segments that grapheme, which the resumable
/// wrap has already classified).
///
/// `false` for an `at` that is not a char boundary: the caller then takes the
/// whole-text wrap, which is also what keeps a rewritten tail from indexing a
/// string at an offset taken from another one (KI-25).
fn merges_with_neighbour(text: &str, at: usize) -> bool {
    let (Some(prefix), Some(rest)) = (text.get(..at), text.get(at..)) else {
        return false;
    };
    let Some(next) = rest.chars().next() else {
        return true;
    };
    let Some(previous) = prefix.graphemes(true).next_back() else {
        return true;
    };
    let joined = format!("{previous}{next}");
    joined.graphemes(true).count() == 2
}

/// Whether `text` contains an ESC byte that does not start a complete,
/// self-delimiting code (see [`TextWrapResume::can_resume`]).
///
/// A code that swallows another ESC (a malformed CSI whose scan runs across
/// an OSC or the next sequence) is flagged too: the scan's result then
/// depends on bytes that a later append can change, and a suffix of the text
/// is no longer tokenized the way the whole text was (an unterminated OSC 8
/// link whose ESC was swallowed by a preceding CSI is parsed as text until a
/// BEL completes the link — KI-25). ST-terminated codes contain an ESC and
/// are flagged for the same reason; both fall back to the full wrap.
fn has_incomplete_escape(text: &str) -> bool {
    let mut i = 0;
    while let Some(offset) = text[i..].find('\x1b') {
        let position = i + offset;
        match extract_ansi_code(text, position) {
            Some(ansi) if !ansi.code[1..].contains('\x1b') => i = position + ansi.length,
            _ => return true,
        }
    }
    false
}

/// Split a token into its visible part and the ANSI codes after its last
/// visible grapheme. Codes at the end of a text are pending in
/// `splitIntoTokensWithAnsi` — a full wrap of a longer text attaches them to
/// the next visible character, whatever token that lands in — so the
/// resumable wrap never consumes them.
fn split_trailing_codes(token: &str) -> (&str, &str) {
    let mut visible_end = 0;
    let mut i = 0;
    while i < token.len() {
        if let Some(ansi) = extract_ansi_code(token, i) {
            i += ansi.length;
            continue;
        }
        i = next_ansi_start(token, i);
        visible_end = i;
    }
    (&token[..visible_end], &token[visible_end..])
}

/// `splitIntoTokensWithAnsi`'s kind of a visible grapheme: a CJK segment is
/// a token of its own, spaces and everything else group by kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TailKind {
    Space,
    Word,
    Cjk,
}

/// Whether `token` continues a paused long word: a token made of codes only
/// continues it; otherwise its first visible grapheme must not be a CJK
/// segment, the word must not have ended on one, and the two must be of the
/// same kind (`space` or `word`) — the ways `splitIntoTokensWithAnsi` ends
/// a token.
fn continues_word(token: &str, tail_kind: Option<TailKind>) -> bool {
    match first_visible_kind(token) {
        Some(kind) => continues_kind(kind, tail_kind),
        None => true,
    }
}

/// The kind of `token`'s first visible grapheme (`None` for a codes-only
/// token or an empty one).
fn first_visible_kind(token: &str) -> Option<TailKind> {
    let mut i = 0;
    while let Some(ansi) = extract_ansi_code(token, i) {
        i += ansi.length;
    }
    token[i..].graphemes(true).next().map(visible_kind)
}

/// `splitIntoTokensWithAnsi`'s two ways of ending a token: a CJK segment is a
/// token of its own, and a space/word run ends when the kind changes.
fn continues_kind(kind: TailKind, tail_kind: Option<TailKind>) -> bool {
    match (kind, tail_kind) {
        (TailKind::Cjk, _) | (_, Some(TailKind::Cjk)) | (_, None) => false,
        (kind, Some(tail)) => kind == tail,
    }
}

/// `splitIntoTokensWithAnsi`'s segment kind of a visible grapheme.
fn visible_kind(grapheme: &str) -> TailKind {
    if grapheme == " " {
        TailKind::Space
    } else if cjk_break_regex(grapheme) {
        TailKind::Cjk
    } else {
        TailKind::Word
    }
}

/// Kind of the last visible grapheme of `word` (None when it has none).
fn last_visible_kind(word: &str) -> Option<TailKind> {
    let mut i = 0;
    let mut last = None;
    while i < word.len() {
        if let Some(ansi) = extract_ansi_code(word, i) {
            i += ansi.length;
            continue;
        }
        let end = next_ansi_start(word, i);
        if let Some(grapheme) = word[i..end].graphemes(true).next_back() {
            last = Some(visible_kind(grapheme));
        }
        i = end;
    }
    last
}

/// The end of a long word: `break_long_word`'s final push followed by
/// `run_tokens` taking its last element as the open line — a word whose last
/// line is exactly full leaves that line open instead.
fn end_word(state: &mut LineLoop) {
    if state.current_line.is_empty()
        && let Some(last) = state.wrapped.pop()
    {
        state.current_line = last;
    }
    state.current_visible_length = visible_width(&state.current_line);
}

/// The lines of a tokenized open line: what `finish_line` would return for
/// the line's loop state right now, computed without consuming the pause
/// point (the paused token is applied on a copy of the small state).
fn open_output(open: &OpenLine, width: usize, rest: &str) -> Vec<String> {
    let mut state = LineLoop {
        wrapped: Vec::new(),
        current_line: open.state.current_line.clone(),
        current_visible_length: open.state.current_visible_length,
        tracker: open.state.tracker.clone(),
    };
    let mut result = open.state.wrapped.clone();
    match open.phase {
        Phase::Tokens => {
            if let Some(paused) = &open.paused {
                run_tokens(std::slice::from_ref(paused), width, &mut state);
            }
        }
        Phase::Word => {
            end_word(&mut state);
            // Codes after the word's last grapheme were left unconsumed;
            // `break_long_word` would have appended them to its open line.
            state.current_line.push_str(rest);
        }
        Phase::Unstarted => {}
    }
    for line in state.wrapped {
        result.push(trim_end_js(&line).to_string());
    }
    if !state.current_line.is_empty() {
        result.push(trim_end_js(&state.current_line).to_string());
    }
    if result.is_empty() {
        result.push(String::new());
    }
    result
}

/// Shared append-wrap state for a `Text` whose text grows by appends while
/// it streams (V110-07): owned by the renderer that rebuilds the component
/// on every update, attached with `Text::new_with_wrap_state`.
///
/// Every wrap goes through [`TextWrapResume`]: a text that continues the
/// previous one at the same width resumes from the pause point, anything
/// else is a full wrap that restarts the state.
#[derive(Debug, Default)]
pub struct TextWrapState {
    resume: std::sync::Mutex<Option<TextWrapResume>>,
}

/// Result of [`TextWrapState::wrap`].
pub struct WrappedText {
    pub lines: Vec<String>,
    /// `true` when the lines came from the resumable path.
    pub resumed: bool,
    /// Lines the continuation laid out again: the open line plus every line
    /// it completed (the preview's share of the `rewrapped_lines` probe).
    pub rewrapped_lines: u64,
}

impl TextWrapState {
    /// Wrap `text` (the input of [`wrap_text_with_ansi`]) at `width`.
    pub fn wrap(&self, text: &str, width: usize) -> WrappedText {
        let mut guard = self
            .resume
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // A CR payload falls back to the whole-line path (R4.1 R2): the
        // normalized-prefix check would be sound for it, but the resume is
        // opt-in for plain appends only.
        if let Some(resume) = guard.as_mut()
            && !text.contains('\r')
            && resume.can_resume(text, width)
        {
            let before = completed_lines(resume);
            let lines = resume.resume(text);
            let after = completed_lines(resume);
            return WrappedText {
                lines,
                resumed: true,
                rewrapped_lines: after.saturating_sub(before) + 1,
            };
        }
        let (lines, resume) = TextWrapResume::wrap(text, width);
        *guard = Some(resume);
        WrappedText {
            lines,
            resumed: false,
            rewrapped_lines: 0,
        }
    }
}

/// Completed output lines of a state (closed lines plus the open line's).
fn completed_lines(resume: &TextWrapResume) -> u64 {
    let open = resume.lines.len()
        + resume
            .open
            .as_ref()
            .map_or(0, |open| open.state.wrapped.len());
    open as u64
}

/// Apply background color to a line, padding to full width (utils.ts:914-923,
/// `applyBackgroundToLine`).
///
/// - `line` - Line of text (may contain ANSI codes)
/// - `width` - Total width to pad to
/// - `bg_fn` - Background color function
/// - Returns: Line with background applied and padded to width
pub fn apply_background_to_line<F>(line: &str, width: usize, bg_fn: F) -> String
where
    F: Fn(&str) -> String,
{
    // Calculate padding needed
    let visible_len = visible_width(line);
    let padding_needed = width.saturating_sub(visible_len);
    let padding = " ".repeat(padding_needed);

    // Apply background to content + padding
    let with_padding = format!("{line}{padding}");
    bg_fn(&with_padding)
}

/// Truncate text to fit within a maximum visible width, adding ellipsis if
/// needed; optionally pad with spaces to reach exactly maxWidth. Properly
/// handles ANSI escape codes (they don't count toward width).
/// (utils.ts:1053-1189, `truncateToWidth`)
///
/// - `text` - Text to truncate (may contain ANSI codes)
/// - `max_width` - Maximum visible width
/// - `ellipsis` - Ellipsis string to append when truncating (default: "...")
/// - `pad` - If true, pad result with spaces to exactly maxWidth (default: false)
/// - Returns: Truncated text, optionally padded to exactly maxWidth
pub fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str, pad: bool) -> String {
    if max_width == 0 {
        return String::new();
    }

    if text.is_empty() {
        return if pad {
            " ".repeat(max_width)
        } else {
            String::new()
        };
    }

    let ellipsis_width = visible_width(ellipsis);
    if ellipsis_width >= max_width {
        let text_width = visible_width(text);
        if text_width <= max_width {
            return if pad {
                text.to_string() + &" ".repeat(max_width - text_width)
            } else {
                text.to_string()
            };
        }

        let clipped_ellipsis = truncate_fragment_to_width(ellipsis, max_width);
        if clipped_ellipsis.1 == 0 {
            return if pad {
                " ".repeat(max_width)
            } else {
                String::new()
            };
        }
        return finalize_truncated_result(
            "",
            0,
            &clipped_ellipsis.0,
            clipped_ellipsis.1,
            max_width,
            pad,
        );
    }

    if is_printable_ascii(text) {
        if text.len() <= max_width {
            return if pad {
                text.to_string() + &" ".repeat(max_width - text.len())
            } else {
                text.to_string()
            };
        }
        let target_width = max_width - ellipsis_width;
        return finalize_truncated_result(
            &text[..target_width],
            target_width,
            ellipsis,
            ellipsis_width,
            max_width,
            pad,
        );
    }

    let target_width = max_width - ellipsis_width;
    let mut result = String::new();
    let mut pending_ansi = String::new();
    let mut visible_so_far = 0usize;
    let mut kept_width = 0usize;
    let mut keep_contiguous_prefix = true;
    let mut overflowed = false;
    let has_ansi = text.contains('\x1b');
    let has_tabs = text.contains('\t');

    let exhausted_input = if !has_ansi && !has_tabs {
        for segment in iter_graphemes(text) {
            let width = grapheme_width(segment);
            if keep_contiguous_prefix && kept_width + width <= target_width {
                result.push_str(segment);
                kept_width += width;
            } else {
                keep_contiguous_prefix = false;
            }
            visible_so_far += width;
            if visible_so_far > max_width {
                overflowed = true;
                break;
            }
        }
        !overflowed
    } else {
        let mut i = 0;
        while i < text.len() {
            if let Some(ansi) = extract_ansi_code(text, i) {
                pending_ansi.push_str(ansi.code);
                i += ansi.length;
                continue;
            }

            if text.as_bytes()[i] == b'\t' {
                if keep_contiguous_prefix && kept_width + 3 <= target_width {
                    if !pending_ansi.is_empty() {
                        result.push_str(&pending_ansi);
                        pending_ansi.clear();
                    }
                    result.push('\t');
                    kept_width += 3;
                } else {
                    keep_contiguous_prefix = false;
                    pending_ansi.clear();
                }
                visible_so_far += 3;
                if visible_so_far > max_width {
                    overflowed = true;
                    break;
                }
                i += 1;
                continue;
            }

            let mut end = i;
            while end < text.len() && text.as_bytes()[end] != b'\t' {
                if extract_ansi_code(text, end).is_some() {
                    break;
                }
                end += 1;
            }

            for segment in iter_graphemes(&text[i..end]) {
                let width = grapheme_width(segment);
                if keep_contiguous_prefix && kept_width + width <= target_width {
                    if !pending_ansi.is_empty() {
                        result.push_str(&pending_ansi);
                        pending_ansi.clear();
                    }
                    result.push_str(segment);
                    kept_width += width;
                } else {
                    keep_contiguous_prefix = false;
                    pending_ansi.clear();
                }

                visible_so_far += width;
                if visible_so_far > max_width {
                    overflowed = true;
                    break;
                }
            }
            if overflowed {
                break;
            }
            i = end;
        }
        i >= text.len()
    };

    if !overflowed && exhausted_input {
        return if pad {
            text.to_string() + &" ".repeat(max_width.saturating_sub(visible_so_far))
        } else {
            text.to_string()
        };
    }

    finalize_truncated_result(
        &result,
        kept_width,
        ellipsis,
        ellipsis_width,
        max_width,
        pad,
    )
}

/// Extract a range of visible columns from a line. Handles ANSI codes and wide
/// chars (utils.ts:1078-1080, `sliceByColumn`).
/// - `strict` - If true, exclude wide chars at boundary that would extend past the range
pub fn slice_by_column(line: &str, start_col: usize, length: usize, strict: bool) -> String {
    slice_with_width(line, start_col, length, strict).0
}

/// Like sliceByColumn but also returns the actual visible width of the result
/// (utils.ts:1083-1128, `sliceWithWidth`).
pub fn slice_with_width(
    line: &str,
    start_col: usize,
    length: usize,
    strict: bool,
) -> (String, usize) {
    if length == 0 {
        return (String::new(), 0);
    }
    let end_col = start_col + length;
    let mut result = String::new();
    let mut result_width = 0usize;
    let mut current_col = 0usize;
    let mut i = 0;
    let mut pending_ansi = String::new();

    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            if current_col >= start_col && current_col < end_col {
                // Keep original order: codes from before the range must
                // precede codes at the boundary (17f3dccbe #10169).
                result.push_str(&pending_ansi);
                result.push_str(ansi.code);
                pending_ansi.clear();
            } else if current_col < start_col {
                pending_ansi.push_str(ansi.code);
            }
            i += ansi.length;
            continue;
        }

        let text_end = next_ansi_start(line, i);

        for (segment, w) in run_graphemes(&line[i..text_end]) {
            let in_range = current_col >= start_col && current_col < end_col;
            let fits = !strict || current_col + w <= end_col;
            if in_range && fits {
                if !pending_ansi.is_empty() {
                    result.push_str(&pending_ansi);
                    pending_ansi.clear();
                }
                result.push_str(segment);
                result_width += w;
            }
            current_col += w;
            if current_col >= end_col {
                break;
            }
        }
        i = text_end;
        if current_col >= end_col {
            break;
        }
    }
    (result, result_width)
}

/// Graphemes of a text run (a stretch of a line that contains no ANSI code)
/// with their cell widths, for the column-slicing passes (V110-07; upstream
/// #11968 skipped `Intl.Segmenter` for the same runs: "This was 88% of a
/// scroll frame after the other fixes, because the scrollbar slices every
/// visible row"). A printable ASCII byte (0x20..=0x7e) is always its own
/// single-cell grapheme unless the character after it could join it (a
/// combining mark, ZWJ, variation selector, spacing mark, ...), so the byte
/// right before a non-ASCII character is left to the segmenter; every other
/// byte yields `(byte, 1)` directly. Yields exactly `graphemes(true)` +
/// [`grapheme_width`] (checked against the reference implementations on
/// random ANSI/CJK/emoji text by
/// `column_slicing_matches_the_reference_implementations` and
/// `printable_ascii_bytes_are_single_cell_graphemes`).
struct RunGraphemes<'a> {
    graphemes: GraphemeIter<'a>,
}

fn run_graphemes(run: &str) -> RunGraphemes<'_> {
    RunGraphemes {
        graphemes: iter_graphemes(run),
    }
}

impl<'a> Iterator for RunGraphemes<'a> {
    type Item = (&'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let segment = self.graphemes.next()?;
        let width = grapheme_width(segment);
        Some((segment, width))
    }
}

/// "before" and "after" segments of a line (`extractSegments`, utils.ts:1138-1209).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segments {
    pub before: String,
    pub before_width: usize,
    pub after: String,
    pub after_width: usize,
}

/// Extract "before" and "after" segments from a line in a single pass
/// (utils.ts:1138-1209, `extractSegments`).
/// Used for overlay compositing where we need content before and after the
/// overlay region. Preserves styling from before the overlay that should
/// affect content after it.
pub fn extract_segments(
    line: &str,
    before_end: usize,
    after_start: usize,
    after_len: usize,
    strict_after: bool,
) -> Segments {
    let mut before = String::new();
    let mut before_width = 0usize;
    let mut after = String::new();
    let mut after_width = 0usize;
    let mut current_col = 0usize;
    let mut i = 0;
    let mut pending_ansi_before = String::new();
    let mut after_started = false;
    let after_end = after_start + after_len;

    // Track styling state so "after" inherits styling from before the overlay.
    // (Upstream pools a module-level tracker; a fresh one is equivalent.)
    let mut style_tracker = AnsiCodeTracker::default();

    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            // Track all SGR codes to know styling state at afterStart
            style_tracker.process(ansi.code);
            // Include ANSI codes in their respective segments
            if current_col < before_end {
                pending_ansi_before.push_str(ansi.code);
            } else if current_col >= after_start && current_col < after_end && after_started {
                // Only include after we've started "after" (styling already prepended)
                after.push_str(ansi.code);
            }
            i += ansi.length;
            continue;
        }

        let text_end = next_ansi_start(line, i);

        for (segment, w) in run_graphemes(&line[i..text_end]) {
            if current_col < before_end && current_col + w <= before_end {
                if !pending_ansi_before.is_empty() {
                    before.push_str(&pending_ansi_before);
                    pending_ansi_before.clear();
                }
                before.push_str(segment);
                before_width += w;
            } else if current_col >= after_start && current_col < after_end {
                let fits = !strict_after || current_col + w <= after_end;
                if fits {
                    // On first "after" grapheme, prepend inherited styling from before overlay
                    if !after_started {
                        after.push_str(&style_tracker.get_active_codes());
                        after_started = true;
                    }
                    after.push_str(segment);
                    after_width += w;
                }
            }

            current_col += w;
            // Early exit: done with "before" only, or done with both segments
            let done_at = if after_len == 0 {
                before_end
            } else {
                after_end
            };
            if current_col >= done_at {
                break;
            }
        }
        i = text_end;
        let done_at = if after_len == 0 {
            before_end
        } else {
            after_end
        };
        if current_col >= done_at {
            break;
        }
    }

    Segments {
        before,
        before_width,
        after,
        after_width,
    }
}

/// Terminal-cell range occupied by a grapheme (upstream `GraphemeCellRange`,
/// utils.ts:314-317 @ 4181f66).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphemeCellRange {
    pub start: usize,
    pub end: usize,
}

/// Strip OSC 133 prompt markers at the start of a rendered line. OSC 7501
/// program status is deliberately preserved.
pub fn strip_osc133_zone_prefix(line: &str) -> String {
    let mut rest = line;
    while let Some(kind) = rest.strip_prefix("\x1b]133;") {
        let Some(first) = kind.chars().next() else {
            break;
        };
        if !matches!(first, 'A' | 'B' | 'C') {
            break;
        }
        let after_kind = &kind[first.len_utf8()..];
        if let Some(after) = after_kind.strip_prefix('\x07') {
            rest = after;
        } else if let Some(after) = after_kind.strip_prefix("\x1b\\") {
            rest = after;
        } else {
            break;
        }
    }
    rest.to_owned()
}

/// Remove ANSI, OSC, and APC control sequences while preserving visible text
/// (`stripTerminalSequences`, utils.ts:297-312 @ 4181f66). Unlike
/// `visible_width`, tabs are NOT expanded here.
pub fn strip_terminal_sequences(str: &str) -> String {
    if !str.contains('\x1b') {
        return str.to_string();
    }
    let mut result = String::with_capacity(str.len());
    let mut i = 0;
    while i < str.len() {
        if let Some(ansi) = extract_ansi_code(str, i) {
            i += ansi.length;
            continue;
        }
        // Whole characters instead of UTF-16 code units — see header notes.
        let ch = str[i..].chars().next().unwrap_or('\u{fffd}');
        result.push(ch);
        i += ch.len_utf8();
    }
    result
}

/// Return the terminal-cell range occupied by the grapheme at a visible column
/// (`getGraphemeCellRange`, utils.ts:319-341 @ 4181f66). ANSI sequences are
/// skipped; unlike `getOsc8LinkAtColumn` upstream does NOT special-case tabs
/// here, so neither do we.
pub fn get_grapheme_cell_range(line: &str, column: usize) -> Option<GraphemeCellRange> {
    let mut current_col = 0usize;
    let mut i = 0;
    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            i += ansi.length;
            continue;
        }
        let text_end = next_ansi_start(line, i);
        for (_segment, width) in run_graphemes(&line[i..text_end]) {
            if width > 0 && column >= current_col && column < current_col + width {
                return Some(GraphemeCellRange {
                    start: current_col,
                    end: current_col + width,
                });
            }
            current_col += width;
        }
        i = text_end;
    }
    None
}

/// OSC 8 URL match `^\x1b\]8;[^;]*;([^\x07\x1b]*)(?:\x07|\x1b\\)$`
/// (utils.ts:351 @ 4181f66): `Some(url)` when the code is an OSC 8 hyperlink
/// (an empty `url` is a close), `None` otherwise.
fn osc8_link_url(ansi_code: &str) -> Option<&str> {
    let rest = ansi_code.strip_prefix("\x1b]8;")?;
    // `[^;]*;` — the params part up to the first `;`.
    let url = rest.split_once(';')?.1;
    let url = url
        .strip_suffix('\x07')
        .or_else(|| url.strip_suffix("\x1b\\"))?;
    // `[^\x07\x1b]*` — the URL itself may not contain BEL or ESC.
    if url.contains('\x07') || url.contains('\x1b') {
        return None;
    }
    Some(url)
}

/// Return the OSC 8 hyperlink covering a visible terminal column
/// (`getOsc8LinkAtColumn`, utils.ts:343-366 @ 4181f66).
pub fn get_osc8_link_at_column(line: &str, column: usize) -> Option<String> {
    let mut active_url: Option<String> = None;
    let mut current_col = 0usize;
    let mut i = 0;
    while i < line.len() {
        if let Some(ansi) = extract_ansi_code(line, i) {
            if let Some(url) = osc8_link_url(ansi.code) {
                // `hyperlink[1] || undefined` (utils.ts:351-352): an empty
                // URL (close) clears the active link.
                active_url = if url.is_empty() {
                    None
                } else {
                    Some(url.to_string())
                };
            }
            i += ansi.length;
            continue;
        }
        let mut text_end = i;
        while text_end < line.len() && extract_ansi_code(line, text_end).is_none() {
            text_end += 1;
        }
        for segment in iter_graphemes(&line[i..text_end]) {
            // Upstream special-cases a lone "\t" as 3 cells (utils.ts:359);
            // `grapheme_width` already returns 3 for it (utils.rs:240-242).
            let width = grapheme_width(segment);
            if column >= current_col && column < current_col + width {
                return active_url;
            }
            current_col += width;
        }
        i = text_end;
    }
    None
}

// @generated — DO NOT EDIT BY HAND.
// Source: probes of the pinned upstream runtime (Node 24 / ICU 76) plus
// the Unicode 16.0 emoji sequence files; see utils.rs header notes and
// the T11 port report. Regenerated by scripts/gen-tui-unicode-data.py
// (probes via scripts/icu-probe*.mjs; inputs under scripts/probes/).
// Default_Ignorable_Code_Point as evaluated by the runtime (zeroWidthRegex / leadingNonPrintingRegex).
static DEFAULT_IGNORABLE_RANGES: &[(u32, u32)] = &[
    (0x00AD, 0x00AD),
    (0x034F, 0x034F),
    (0x061C, 0x061C),
    (0x115F, 0x1160),
    (0x17B4, 0x17B5),
    (0x180B, 0x180F),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x206F),
    (0x3164, 0x3164),
    (0xFE00, 0xFE0F),
    (0xFEFF, 0xFEFF),
    (0xFFA0, 0xFFA0),
    (0xFFF0, 0xFFF8),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0000, 0xE0FFF),
];
// General_Category=Mark (Mn/Mc/Me) as evaluated by the runtime (zeroWidthRegex / leadingNonPrintingRegex).
static MARK_RANGES: &[(u32, u32)] = &[
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07A6, 0x07B0),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0897, 0x089F),
    (0x08CA, 0x08E1),
    (0x08E3, 0x0903),
    (0x093A, 0x093C),
    (0x093E, 0x094F),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0981, 0x0983),
    (0x09BC, 0x09BC),
    (0x09BE, 0x09C4),
    (0x09C7, 0x09C8),
    (0x09CB, 0x09CD),
    (0x09D7, 0x09D7),
    (0x09E2, 0x09E3),
    (0x09FE, 0x09FE),
    (0x0A01, 0x0A03),
    (0x0A3C, 0x0A3C),
    (0x0A3E, 0x0A42),
    (0x0A47, 0x0A48),
    (0x0A4B, 0x0A4D),
    (0x0A51, 0x0A51),
    (0x0A70, 0x0A71),
    (0x0A75, 0x0A75),
    (0x0A81, 0x0A83),
    (0x0ABC, 0x0ABC),
    (0x0ABE, 0x0AC5),
    (0x0AC7, 0x0AC9),
    (0x0ACB, 0x0ACD),
    (0x0AE2, 0x0AE3),
    (0x0AFA, 0x0AFF),
    (0x0B01, 0x0B03),
    (0x0B3C, 0x0B3C),
    (0x0B3E, 0x0B44),
    (0x0B47, 0x0B48),
    (0x0B4B, 0x0B4D),
    (0x0B55, 0x0B57),
    (0x0B62, 0x0B63),
    (0x0B82, 0x0B82),
    (0x0BBE, 0x0BC2),
    (0x0BC6, 0x0BC8),
    (0x0BCA, 0x0BCD),
    (0x0BD7, 0x0BD7),
    (0x0C00, 0x0C04),
    (0x0C3C, 0x0C3C),
    (0x0C3E, 0x0C44),
    (0x0C46, 0x0C48),
    (0x0C4A, 0x0C4D),
    (0x0C55, 0x0C56),
    (0x0C62, 0x0C63),
    (0x0C81, 0x0C83),
    (0x0CBC, 0x0CBC),
    (0x0CBE, 0x0CC4),
    (0x0CC6, 0x0CC8),
    (0x0CCA, 0x0CCD),
    (0x0CD5, 0x0CD6),
    (0x0CE2, 0x0CE3),
    (0x0CF3, 0x0CF3),
    (0x0D00, 0x0D03),
    (0x0D3B, 0x0D3C),
    (0x0D3E, 0x0D44),
    (0x0D46, 0x0D48),
    (0x0D4A, 0x0D4D),
    (0x0D57, 0x0D57),
    (0x0D62, 0x0D63),
    (0x0D81, 0x0D83),
    (0x0DCA, 0x0DCA),
    (0x0DCF, 0x0DD4),
    (0x0DD6, 0x0DD6),
    (0x0DD8, 0x0DDF),
    (0x0DF2, 0x0DF3),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECE),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F3E, 0x0F3F),
    (0x0F71, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0F8D, 0x0F97),
    (0x0F99, 0x0FBC),
    (0x0FC6, 0x0FC6),
    (0x102B, 0x103E),
    (0x1056, 0x1059),
    (0x105E, 0x1060),
    (0x1062, 0x1064),
    (0x1067, 0x106D),
    (0x1071, 0x1074),
    (0x1082, 0x108D),
    (0x108F, 0x108F),
    (0x109A, 0x109D),
    (0x135D, 0x135F),
    (0x1712, 0x1715),
    (0x1732, 0x1734),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B4, 0x17D3),
    (0x17DD, 0x17DD),
    (0x180B, 0x180D),
    (0x180F, 0x180F),
    (0x1885, 0x1886),
    (0x18A9, 0x18A9),
    (0x1920, 0x192B),
    (0x1930, 0x193B),
    (0x1A17, 0x1A1B),
    (0x1A55, 0x1A5E),
    (0x1A60, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1ADD),
    (0x1AE0, 0x1AEB),
    (0x1B00, 0x1B04),
    (0x1B34, 0x1B44),
    (0x1B6B, 0x1B73),
    (0x1B80, 0x1B82),
    (0x1BA1, 0x1BAD),
    (0x1BE6, 0x1BF3),
    (0x1C24, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF7, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x20D0, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302F),
    (0x3099, 0x309A),
    (0xA66F, 0xA672),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA80B, 0xA80B),
    (0xA823, 0xA827),
    (0xA82C, 0xA82C),
    (0xA880, 0xA881),
    (0xA8B4, 0xA8C5),
    (0xA8E0, 0xA8F1),
    (0xA8FF, 0xA8FF),
    (0xA926, 0xA92D),
    (0xA947, 0xA953),
    (0xA980, 0xA983),
    (0xA9B3, 0xA9C0),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA36),
    (0xAA43, 0xAA43),
    (0xAA4C, 0xAA4D),
    (0xAA7B, 0xAA7D),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAEB, 0xAAEF),
    (0xAAF5, 0xAAF6),
    (0xABE3, 0xABEA),
    (0xABEC, 0xABED),
    (0xFB1E, 0xFB1E),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10D69, 0x10D6D),
    (0x10EAB, 0x10EAC),
    (0x10EFA, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11000, 0x11002),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107F, 0x11082),
    (0x110B0, 0x110BA),
    (0x110C2, 0x110C2),
    (0x11100, 0x11102),
    (0x11127, 0x11134),
    (0x11145, 0x11146),
    (0x11173, 0x11173),
    (0x11180, 0x11182),
    (0x111B3, 0x111C0),
    (0x111C9, 0x111CC),
    (0x111CE, 0x111CF),
    (0x1122C, 0x11237),
    (0x1123E, 0x1123E),
    (0x11241, 0x11241),
    (0x112DF, 0x112EA),
    (0x11300, 0x11303),
    (0x1133B, 0x1133C),
    (0x1133E, 0x11344),
    (0x11347, 0x11348),
    (0x1134B, 0x1134D),
    (0x11357, 0x11357),
    (0x11362, 0x11363),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x113B8, 0x113C0),
    (0x113C2, 0x113C2),
    (0x113C5, 0x113C5),
    (0x113C7, 0x113CA),
    (0x113CC, 0x113D0),
    (0x113D2, 0x113D2),
    (0x113E1, 0x113E2),
    (0x11435, 0x11446),
    (0x1145E, 0x1145E),
    (0x114B0, 0x114C3),
    (0x115AF, 0x115B5),
    (0x115B8, 0x115C0),
    (0x115DC, 0x115DD),
    (0x11630, 0x11640),
    (0x116AB, 0x116B7),
    (0x1171D, 0x1172B),
    (0x1182C, 0x1183A),
    (0x11930, 0x11935),
    (0x11937, 0x11938),
    (0x1193B, 0x1193E),
    (0x11940, 0x11940),
    (0x11942, 0x11943),
    (0x119D1, 0x119D7),
    (0x119DA, 0x119E0),
    (0x119E4, 0x119E4),
    (0x11A01, 0x11A0A),
    (0x11A33, 0x11A39),
    (0x11A3B, 0x11A3E),
    (0x11A47, 0x11A47),
    (0x11A51, 0x11A5B),
    (0x11A8A, 0x11A99),
    (0x11B60, 0x11B67),
    (0x11C2F, 0x11C36),
    (0x11C38, 0x11C3F),
    (0x11C92, 0x11CA7),
    (0x11CA9, 0x11CB6),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D45),
    (0x11D47, 0x11D47),
    (0x11D8A, 0x11D8E),
    (0x11D90, 0x11D91),
    (0x11D93, 0x11D97),
    (0x11EF3, 0x11EF6),
    (0x11F00, 0x11F01),
    (0x11F03, 0x11F03),
    (0x11F34, 0x11F3A),
    (0x11F3E, 0x11F42),
    (0x11F5A, 0x11F5A),
    (0x13440, 0x13440),
    (0x13447, 0x13455),
    (0x1611E, 0x1612F),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x16F4F, 0x16F4F),
    (0x16F51, 0x16F87),
    (0x16F8F, 0x16F92),
    (0x16FE4, 0x16FE4),
    (0x16FF0, 0x16FF1),
    (0x1BC9D, 0x1BC9E),
    (0x1CF00, 0x1CF2D),
    (0x1CF30, 0x1CF46),
    (0x1D165, 0x1D169),
    (0x1D16D, 0x1D172),
    (0x1D17B, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1DA00, 0x1DA36),
    (0x1DA3B, 0x1DA6C),
    (0x1DA75, 0x1DA75),
    (0x1DA84, 0x1DA84),
    (0x1DA9B, 0x1DA9F),
    (0x1DAA1, 0x1DAAF),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E5EE, 0x1E5EF),
    (0x1E6E3, 0x1E6E3),
    (0x1E6E6, 0x1E6E6),
    (0x1E6EE, 0x1E6EF),
    (0x1E6F5, 0x1E6F5),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
    (0xE0100, 0xE01EF),
];
// General_Category=Format (Cf) as evaluated by the runtime (leadingNonPrintingRegex only).
static FORMAT_RANGES: &[(u32, u32)] = &[
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
];
// cjkBreakRegex Script_Extensions union as evaluated by the runtime.
static CJK_BREAK_RANGES: &[(u32, u32)] = &[
    (0x00B7, 0x00B7),
    (0x02C7, 0x02C7),
    (0x02C9, 0x02CB),
    (0x02D9, 0x02D9),
    (0x02EA, 0x02EB),
    (0x0305, 0x0305),
    (0x0323, 0x0323),
    (0x1100, 0x11FF),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x2FFF),
    (0x3001, 0x3003),
    (0x3005, 0x3011),
    (0x3013, 0x301F),
    (0x3021, 0x3035),
    (0x3037, 0x303F),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x312F),
    (0x3131, 0x318E),
    (0x3190, 0x31E5),
    (0x31EF, 0x321E),
    (0x3220, 0x3247),
    (0x3260, 0x327E),
    (0x3280, 0x32B0),
    (0x32C0, 0x32CB),
    (0x32D0, 0x3370),
    (0x337B, 0x337F),
    (0x33E0, 0x33FE),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xA700, 0xA707),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xD7B0, 0xD7C6),
    (0xD7CB, 0xD7FB),
    (0xF900, 0xFA6D),
    (0xFA70, 0xFAD9),
    (0xFE45, 0xFE46),
    (0xFF61, 0xFFBE),
    (0xFFC2, 0xFFC7),
    (0xFFCA, 0xFFCF),
    (0xFFD2, 0xFFD7),
    (0xFFDA, 0xFFDC),
    (0x16FE2, 0x16FE3),
    (0x16FF0, 0x16FF6),
    (0x1AFF0, 0x1AFF3),
    (0x1AFF5, 0x1AFFB),
    (0x1AFFD, 0x1AFFE),
    (0x1B000, 0x1B122),
    (0x1B132, 0x1B132),
    (0x1B150, 0x1B152),
    (0x1B155, 0x1B155),
    (0x1B164, 0x1B167),
    (0x1D360, 0x1D371),
    (0x1F200, 0x1F200),
    (0x1F250, 0x1F251),
    (0x20000, 0x2A6DF),
    (0x2A700, 0x2B81D),
    (0x2B820, 0x2CEAD),
    (0x2CEB0, 0x2EBE0),
    (0x2EBF0, 0x2EE5D),
    (0x2F800, 0x2FA1D),
    (0x30000, 0x3134A),
    (0x31350, 0x33479),
];
// terminalSpacingMarkRegex (utils.ts:46-47, dfe47d3fb) as evaluated by the runtime:
// [\p{Spacing_Mark}--[\u1734\u302E\u302F]] plus the 14 non-spacing exceptions.
static TERMINAL_SPACING_MARK_RANGES: &[(u32, u32)] = &[
    (0x065F, 0x065F),
    (0x0903, 0x0903),
    (0x093B, 0x093B),
    (0x093E, 0x0940),
    (0x0949, 0x094C),
    (0x094E, 0x094F),
    (0x0982, 0x0983),
    (0x09BE, 0x09C0),
    (0x09C7, 0x09C8),
    (0x09CB, 0x09CC),
    (0x09D7, 0x09D7),
    (0x0A03, 0x0A03),
    (0x0A3E, 0x0A40),
    (0x0A83, 0x0A83),
    (0x0ABE, 0x0AC0),
    (0x0AC9, 0x0AC9),
    (0x0ACB, 0x0ACC),
    (0x0B02, 0x0B03),
    (0x0B3E, 0x0B3E),
    (0x0B40, 0x0B40),
    (0x0B47, 0x0B48),
    (0x0B4B, 0x0B4C),
    (0x0B57, 0x0B57),
    (0x0BBE, 0x0BBF),
    (0x0BC1, 0x0BC2),
    (0x0BC6, 0x0BC8),
    (0x0BCA, 0x0BCC),
    (0x0BD7, 0x0BD7),
    (0x0C01, 0x0C03),
    (0x0C41, 0x0C44),
    (0x0C82, 0x0C83),
    (0x0CBE, 0x0CBE),
    (0x0CC0, 0x0CC4),
    (0x0CC7, 0x0CC8),
    (0x0CCA, 0x0CCB),
    (0x0CD5, 0x0CD6),
    (0x0CF3, 0x0CF3),
    (0x0D02, 0x0D03),
    (0x0D3E, 0x0D40),
    (0x0D46, 0x0D48),
    (0x0D4A, 0x0D4C),
    (0x0D57, 0x0D57),
    (0x0D82, 0x0D83),
    (0x0DCF, 0x0DD1),
    (0x0DD8, 0x0DDF),
    (0x0DF2, 0x0DF3),
    (0x0F3E, 0x0F3F),
    (0x0F7F, 0x0F7F),
    (0x102B, 0x102C),
    (0x1031, 0x1031),
    (0x1033, 0x1035),
    (0x1038, 0x1038),
    (0x103A, 0x103E),
    (0x1056, 0x1057),
    (0x1062, 0x1064),
    (0x1067, 0x106D),
    (0x1083, 0x1084),
    (0x1087, 0x108C),
    (0x108F, 0x108F),
    (0x109A, 0x109C),
    (0x1715, 0x1715),
    (0x17B6, 0x17B6),
    (0x17BE, 0x17C5),
    (0x17C7, 0x17C8),
    (0x1923, 0x1926),
    (0x1929, 0x192B),
    (0x1930, 0x1931),
    (0x1933, 0x1938),
    (0x1A19, 0x1A1A),
    (0x1A55, 0x1A55),
    (0x1A57, 0x1A57),
    (0x1A61, 0x1A61),
    (0x1A63, 0x1A64),
    (0x1A6D, 0x1A72),
    (0x1B04, 0x1B04),
    (0x1B35, 0x1B35),
    (0x1B3B, 0x1B3B),
    (0x1B3D, 0x1B41),
    (0x1B43, 0x1B44),
    (0x1B82, 0x1B82),
    (0x1BA1, 0x1BA1),
    (0x1BA6, 0x1BA7),
    (0x1BAA, 0x1BAA),
    (0x1BE7, 0x1BE7),
    (0x1BEA, 0x1BEC),
    (0x1BEE, 0x1BEE),
    (0x1BF2, 0x1BF3),
    (0x1C24, 0x1C2B),
    (0x1C34, 0x1C35),
    (0x1CE1, 0x1CE1),
    (0x1CF7, 0x1CF7),
    (0xA823, 0xA824),
    (0xA827, 0xA827),
    (0xA880, 0xA881),
    (0xA8B4, 0xA8C3),
    (0xA952, 0xA953),
    (0xA983, 0xA983),
    (0xA9B4, 0xA9B5),
    (0xA9BA, 0xA9BB),
    (0xA9BE, 0xA9C0),
    (0xAA2F, 0xAA30),
    (0xAA33, 0xAA34),
    (0xAA4D, 0xAA4D),
    (0xAA7B, 0xAA7B),
    (0xAA7D, 0xAA7D),
    (0xAAEB, 0xAAEB),
    (0xAAEE, 0xAAEF),
    (0xAAF5, 0xAAF5),
    (0xABE3, 0xABE4),
    (0xABE6, 0xABE7),
    (0xABE9, 0xABEA),
    (0xABEC, 0xABEC),
    (0x11000, 0x11000),
    (0x11002, 0x11002),
    (0x11082, 0x11082),
    (0x110B0, 0x110B2),
    (0x110B7, 0x110B8),
    (0x1112C, 0x1112C),
    (0x11145, 0x11146),
    (0x11182, 0x11182),
    (0x111B3, 0x111B5),
    (0x111BF, 0x111C0),
    (0x111CE, 0x111CE),
    (0x1122C, 0x1122E),
    (0x11232, 0x11233),
    (0x11235, 0x11235),
    (0x112E0, 0x112E2),
    (0x11302, 0x11303),
    (0x1133E, 0x1133F),
    (0x11341, 0x11344),
    (0x11347, 0x11348),
    (0x1134B, 0x1134D),
    (0x11357, 0x11357),
    (0x11362, 0x11363),
    (0x113B8, 0x113BA),
    (0x113C2, 0x113C2),
    (0x113C5, 0x113C5),
    (0x113C7, 0x113CA),
    (0x113CC, 0x113CD),
    (0x113CF, 0x113CF),
    (0x11435, 0x11437),
    (0x11440, 0x11441),
    (0x11445, 0x11445),
    (0x114B0, 0x114B2),
    (0x114B9, 0x114B9),
    (0x114BB, 0x114BE),
    (0x114C1, 0x114C1),
    (0x115AF, 0x115B1),
    (0x115B8, 0x115BB),
    (0x115BE, 0x115BE),
    (0x11630, 0x11632),
    (0x1163B, 0x1163C),
    (0x1163E, 0x1163E),
    (0x116AC, 0x116AC),
    (0x116AE, 0x116AF),
    (0x116B6, 0x116B6),
    (0x1171E, 0x1171E),
    (0x11720, 0x11721),
    (0x11726, 0x11726),
    (0x1182C, 0x1182E),
    (0x11838, 0x11838),
    (0x11930, 0x11935),
    (0x11937, 0x11938),
    (0x1193D, 0x1193D),
    (0x11940, 0x11940),
    (0x11942, 0x11942),
    (0x119D1, 0x119D3),
    (0x119DC, 0x119DF),
    (0x119E4, 0x119E4),
    (0x11A39, 0x11A39),
    (0x11A57, 0x11A58),
    (0x11A97, 0x11A97),
    (0x11B61, 0x11B61),
    (0x11B65, 0x11B65),
    (0x11B67, 0x11B67),
    (0x11C2F, 0x11C2F),
    (0x11C3E, 0x11C3E),
    (0x11CA9, 0x11CA9),
    (0x11CB1, 0x11CB1),
    (0x11CB4, 0x11CB4),
    (0x11D8A, 0x11D8E),
    (0x11D93, 0x11D94),
    (0x11D96, 0x11D96),
    (0x11EF5, 0x11EF6),
    (0x11F03, 0x11F03),
    (0x11F34, 0x11F35),
    (0x11F3E, 0x11F3F),
    (0x11F41, 0x11F41),
    (0x1612A, 0x1612C),
    (0x16F51, 0x16F87),
    (0x16FF0, 0x16FF1),
    (0x1D165, 0x1D166),
    (0x1D16D, 0x1D172),
];
// Single-codepoint RGI_Emoji as evaluated by the runtime.
static EMOJI_PRESENTATION_RANGES: &[(u32, u32)] = &[
    (0x231A, 0x231B),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F201, 0x1F201),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F236),
    (0x1F238, 0x1F23A),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D8),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA8A),
    (0x1FA8E, 0x1FAC6),
    (0x1FAC8, 0x1FAC8),
    (0x1FACD, 0x1FADC),
    (0x1FADF, 0x1FAEA),
    (0x1FAEF, 0x1FAF8),
];
// Basic_Emoji bases (base + U+FE0F sequences) per the runtime probe.
static EMOJI_BASIC_BASES: &[(u32, u32)] = &[
    (0x00A9, 0x00A9),
    (0x00AE, 0x00AE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2604),
    (0x260E, 0x260E),
    (0x2611, 0x2611),
    (0x2614, 0x2615),
    (0x2618, 0x2618),
    (0x261D, 0x261D),
    (0x2620, 0x2620),
    (0x2622, 0x2623),
    (0x2626, 0x2626),
    (0x262A, 0x262A),
    (0x262E, 0x262F),
    (0x2638, 0x263A),
    (0x2640, 0x2640),
    (0x2642, 0x2642),
    (0x2648, 0x2653),
    (0x265F, 0x2660),
    (0x2663, 0x2663),
    (0x2665, 0x2666),
    (0x2668, 0x2668),
    (0x267B, 0x267B),
    (0x267E, 0x267F),
    (0x2692, 0x2697),
    (0x2699, 0x2699),
    (0x269B, 0x269C),
    (0x26A0, 0x26A1),
    (0x26A7, 0x26A7),
    (0x26AA, 0x26AB),
    (0x26B0, 0x26B1),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26C8, 0x26C8),
    (0x26CE, 0x26CF),
    (0x26D1, 0x26D1),
    (0x26D3, 0x26D4),
    (0x26E9, 0x26EA),
    (0x26F0, 0x26F5),
    (0x26F7, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2702, 0x2702),
    (0x2705, 0x2705),
    (0x2708, 0x270D),
    (0x270F, 0x270F),
    (0x2712, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2764),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F170, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F201, 0x1F202),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F321),
    (0x1F324, 0x1F393),
    (0x1F396, 0x1F397),
    (0x1F399, 0x1F39B),
    (0x1F39E, 0x1F3F0),
    (0x1F3F3, 0x1F3F5),
    (0x1F3F7, 0x1F4FD),
    (0x1F4FF, 0x1F53D),
    (0x1F549, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F56F, 0x1F570),
    (0x1F573, 0x1F57A),
    (0x1F587, 0x1F587),
    (0x1F58A, 0x1F58D),
    (0x1F590, 0x1F590),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A5),
    (0x1F5A8, 0x1F5A8),
    (0x1F5B1, 0x1F5B2),
    (0x1F5BC, 0x1F5BC),
    (0x1F5C2, 0x1F5C4),
    (0x1F5D1, 0x1F5D3),
    (0x1F5DC, 0x1F5DE),
    (0x1F5E1, 0x1F5E1),
    (0x1F5E3, 0x1F5E3),
    (0x1F5E8, 0x1F5E8),
    (0x1F5EF, 0x1F5EF),
    (0x1F5F3, 0x1F5F3),
    (0x1F5FA, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CB, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6E5),
    (0x1F6E9, 0x1F6E9),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F0, 0x1F6F0),
    (0x1F6F3, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA89),
    (0x1FA8F, 0x1FAC6),
    (0x1FACE, 0x1FADC),
    (0x1FADF, 0x1FAE9),
    (0x1FAF0, 0x1FAF8),
];
// Emoji modifier bases (base + U+1F3FB..U+1F3FF) per the runtime probe.
static EMOJI_MODIFIER_BASES: &[(u32, u32)] = &[
    (0x261D, 0x261D),
    (0x26F9, 0x26F9),
    (0x270A, 0x270D),
    (0x1F385, 0x1F385),
    (0x1F3C2, 0x1F3C4),
    (0x1F3C7, 0x1F3C7),
    (0x1F3CA, 0x1F3CC),
    (0x1F442, 0x1F443),
    (0x1F446, 0x1F450),
    (0x1F466, 0x1F469),
    (0x1F46B, 0x1F46E),
    (0x1F470, 0x1F478),
    (0x1F47C, 0x1F47C),
    (0x1F481, 0x1F483),
    (0x1F485, 0x1F487),
    (0x1F48F, 0x1F48F),
    (0x1F491, 0x1F491),
    (0x1F4AA, 0x1F4AA),
    (0x1F574, 0x1F575),
    (0x1F57A, 0x1F57A),
    (0x1F590, 0x1F590),
    (0x1F595, 0x1F596),
    (0x1F645, 0x1F647),
    (0x1F64B, 0x1F64F),
    (0x1F6A3, 0x1F6A3),
    (0x1F6B4, 0x1F6B6),
    (0x1F6C0, 0x1F6C0),
    (0x1F6CC, 0x1F6CC),
    (0x1F90C, 0x1F90C),
    (0x1F90F, 0x1F90F),
    (0x1F918, 0x1F91F),
    (0x1F926, 0x1F926),
    (0x1F930, 0x1F939),
    (0x1F93D, 0x1F93E),
    (0x1F977, 0x1F977),
    (0x1F9B5, 0x1F9B6),
    (0x1F9B8, 0x1F9B9),
    (0x1F9BB, 0x1F9BB),
    (0x1F9CD, 0x1F9CF),
    (0x1F9D1, 0x1F9DD),
    (0x1FAC3, 0x1FAC5),
    (0x1FAF0, 0x1FAF8),
];
// RGI flag sequences: RI pairs per the runtime probe.
static RGI_FLAG_PAIRS: &[(u32, u32)] = &[
    (0x1F1E6, 0x1F1E8),
    (0x1F1E6, 0x1F1E9),
    (0x1F1E6, 0x1F1EA),
    (0x1F1E6, 0x1F1EB),
    (0x1F1E6, 0x1F1EC),
    (0x1F1E6, 0x1F1EE),
    (0x1F1E6, 0x1F1F1),
    (0x1F1E6, 0x1F1F2),
    (0x1F1E6, 0x1F1F4),
    (0x1F1E6, 0x1F1F6),
    (0x1F1E6, 0x1F1F7),
    (0x1F1E6, 0x1F1F8),
    (0x1F1E6, 0x1F1F9),
    (0x1F1E6, 0x1F1FA),
    (0x1F1E6, 0x1F1FC),
    (0x1F1E6, 0x1F1FD),
    (0x1F1E6, 0x1F1FF),
    (0x1F1E7, 0x1F1E6),
    (0x1F1E7, 0x1F1E7),
    (0x1F1E7, 0x1F1E9),
    (0x1F1E7, 0x1F1EA),
    (0x1F1E7, 0x1F1EB),
    (0x1F1E7, 0x1F1EC),
    (0x1F1E7, 0x1F1ED),
    (0x1F1E7, 0x1F1EE),
    (0x1F1E7, 0x1F1EF),
    (0x1F1E7, 0x1F1F1),
    (0x1F1E7, 0x1F1F2),
    (0x1F1E7, 0x1F1F3),
    (0x1F1E7, 0x1F1F4),
    (0x1F1E7, 0x1F1F6),
    (0x1F1E7, 0x1F1F7),
    (0x1F1E7, 0x1F1F8),
    (0x1F1E7, 0x1F1F9),
    (0x1F1E7, 0x1F1FB),
    (0x1F1E7, 0x1F1FC),
    (0x1F1E7, 0x1F1FE),
    (0x1F1E7, 0x1F1FF),
    (0x1F1E8, 0x1F1E6),
    (0x1F1E8, 0x1F1E8),
    (0x1F1E8, 0x1F1E9),
    (0x1F1E8, 0x1F1EB),
    (0x1F1E8, 0x1F1EC),
    (0x1F1E8, 0x1F1ED),
    (0x1F1E8, 0x1F1EE),
    (0x1F1E8, 0x1F1F0),
    (0x1F1E8, 0x1F1F1),
    (0x1F1E8, 0x1F1F2),
    (0x1F1E8, 0x1F1F3),
    (0x1F1E8, 0x1F1F4),
    (0x1F1E8, 0x1F1F5),
    (0x1F1E8, 0x1F1F6),
    (0x1F1E8, 0x1F1F7),
    (0x1F1E8, 0x1F1FA),
    (0x1F1E8, 0x1F1FB),
    (0x1F1E8, 0x1F1FC),
    (0x1F1E8, 0x1F1FD),
    (0x1F1E8, 0x1F1FE),
    (0x1F1E8, 0x1F1FF),
    (0x1F1E9, 0x1F1EA),
    (0x1F1E9, 0x1F1EC),
    (0x1F1E9, 0x1F1EF),
    (0x1F1E9, 0x1F1F0),
    (0x1F1E9, 0x1F1F2),
    (0x1F1E9, 0x1F1F4),
    (0x1F1E9, 0x1F1FF),
    (0x1F1EA, 0x1F1E6),
    (0x1F1EA, 0x1F1E8),
    (0x1F1EA, 0x1F1EA),
    (0x1F1EA, 0x1F1EC),
    (0x1F1EA, 0x1F1ED),
    (0x1F1EA, 0x1F1F7),
    (0x1F1EA, 0x1F1F8),
    (0x1F1EA, 0x1F1F9),
    (0x1F1EA, 0x1F1FA),
    (0x1F1EB, 0x1F1EE),
    (0x1F1EB, 0x1F1EF),
    (0x1F1EB, 0x1F1F0),
    (0x1F1EB, 0x1F1F2),
    (0x1F1EB, 0x1F1F4),
    (0x1F1EB, 0x1F1F7),
    (0x1F1EC, 0x1F1E6),
    (0x1F1EC, 0x1F1E7),
    (0x1F1EC, 0x1F1E9),
    (0x1F1EC, 0x1F1EA),
    (0x1F1EC, 0x1F1EB),
    (0x1F1EC, 0x1F1EC),
    (0x1F1EC, 0x1F1ED),
    (0x1F1EC, 0x1F1EE),
    (0x1F1EC, 0x1F1F1),
    (0x1F1EC, 0x1F1F2),
    (0x1F1EC, 0x1F1F3),
    (0x1F1EC, 0x1F1F5),
    (0x1F1EC, 0x1F1F6),
    (0x1F1EC, 0x1F1F7),
    (0x1F1EC, 0x1F1F8),
    (0x1F1EC, 0x1F1F9),
    (0x1F1EC, 0x1F1FA),
    (0x1F1EC, 0x1F1FC),
    (0x1F1EC, 0x1F1FE),
    (0x1F1ED, 0x1F1F0),
    (0x1F1ED, 0x1F1F2),
    (0x1F1ED, 0x1F1F3),
    (0x1F1ED, 0x1F1F7),
    (0x1F1ED, 0x1F1F9),
    (0x1F1ED, 0x1F1FA),
    (0x1F1EE, 0x1F1E8),
    (0x1F1EE, 0x1F1E9),
    (0x1F1EE, 0x1F1EA),
    (0x1F1EE, 0x1F1F1),
    (0x1F1EE, 0x1F1F2),
    (0x1F1EE, 0x1F1F3),
    (0x1F1EE, 0x1F1F4),
    (0x1F1EE, 0x1F1F6),
    (0x1F1EE, 0x1F1F7),
    (0x1F1EE, 0x1F1F8),
    (0x1F1EE, 0x1F1F9),
    (0x1F1EF, 0x1F1EA),
    (0x1F1EF, 0x1F1F2),
    (0x1F1EF, 0x1F1F4),
    (0x1F1EF, 0x1F1F5),
    (0x1F1F0, 0x1F1EA),
    (0x1F1F0, 0x1F1EC),
    (0x1F1F0, 0x1F1ED),
    (0x1F1F0, 0x1F1EE),
    (0x1F1F0, 0x1F1F2),
    (0x1F1F0, 0x1F1F3),
    (0x1F1F0, 0x1F1F5),
    (0x1F1F0, 0x1F1F7),
    (0x1F1F0, 0x1F1FC),
    (0x1F1F0, 0x1F1FE),
    (0x1F1F0, 0x1F1FF),
    (0x1F1F1, 0x1F1E6),
    (0x1F1F1, 0x1F1E7),
    (0x1F1F1, 0x1F1E8),
    (0x1F1F1, 0x1F1EE),
    (0x1F1F1, 0x1F1F0),
    (0x1F1F1, 0x1F1F7),
    (0x1F1F1, 0x1F1F8),
    (0x1F1F1, 0x1F1F9),
    (0x1F1F1, 0x1F1FA),
    (0x1F1F1, 0x1F1FB),
    (0x1F1F1, 0x1F1FE),
    (0x1F1F2, 0x1F1E6),
    (0x1F1F2, 0x1F1E8),
    (0x1F1F2, 0x1F1E9),
    (0x1F1F2, 0x1F1EA),
    (0x1F1F2, 0x1F1EB),
    (0x1F1F2, 0x1F1EC),
    (0x1F1F2, 0x1F1ED),
    (0x1F1F2, 0x1F1F0),
    (0x1F1F2, 0x1F1F1),
    (0x1F1F2, 0x1F1F2),
    (0x1F1F2, 0x1F1F3),
    (0x1F1F2, 0x1F1F4),
    (0x1F1F2, 0x1F1F5),
    (0x1F1F2, 0x1F1F6),
    (0x1F1F2, 0x1F1F7),
    (0x1F1F2, 0x1F1F8),
    (0x1F1F2, 0x1F1F9),
    (0x1F1F2, 0x1F1FA),
    (0x1F1F2, 0x1F1FB),
    (0x1F1F2, 0x1F1FC),
    (0x1F1F2, 0x1F1FD),
    (0x1F1F2, 0x1F1FE),
    (0x1F1F2, 0x1F1FF),
    (0x1F1F3, 0x1F1E6),
    (0x1F1F3, 0x1F1E8),
    (0x1F1F3, 0x1F1EA),
    (0x1F1F3, 0x1F1EB),
    (0x1F1F3, 0x1F1EC),
    (0x1F1F3, 0x1F1EE),
    (0x1F1F3, 0x1F1F1),
    (0x1F1F3, 0x1F1F4),
    (0x1F1F3, 0x1F1F5),
    (0x1F1F3, 0x1F1F7),
    (0x1F1F3, 0x1F1FA),
    (0x1F1F3, 0x1F1FF),
    (0x1F1F4, 0x1F1F2),
    (0x1F1F5, 0x1F1E6),
    (0x1F1F5, 0x1F1EA),
    (0x1F1F5, 0x1F1EB),
    (0x1F1F5, 0x1F1EC),
    (0x1F1F5, 0x1F1ED),
    (0x1F1F5, 0x1F1F0),
    (0x1F1F5, 0x1F1F1),
    (0x1F1F5, 0x1F1F2),
    (0x1F1F5, 0x1F1F3),
    (0x1F1F5, 0x1F1F7),
    (0x1F1F5, 0x1F1F8),
    (0x1F1F5, 0x1F1F9),
    (0x1F1F5, 0x1F1FC),
    (0x1F1F5, 0x1F1FE),
    (0x1F1F6, 0x1F1E6),
    (0x1F1F7, 0x1F1EA),
    (0x1F1F7, 0x1F1F4),
    (0x1F1F7, 0x1F1F8),
    (0x1F1F7, 0x1F1FA),
    (0x1F1F7, 0x1F1FC),
    (0x1F1F8, 0x1F1E6),
    (0x1F1F8, 0x1F1E7),
    (0x1F1F8, 0x1F1E8),
    (0x1F1F8, 0x1F1E9),
    (0x1F1F8, 0x1F1EA),
    (0x1F1F8, 0x1F1EC),
    (0x1F1F8, 0x1F1ED),
    (0x1F1F8, 0x1F1EE),
    (0x1F1F8, 0x1F1EF),
    (0x1F1F8, 0x1F1F0),
    (0x1F1F8, 0x1F1F1),
    (0x1F1F8, 0x1F1F2),
    (0x1F1F8, 0x1F1F3),
    (0x1F1F8, 0x1F1F4),
    (0x1F1F8, 0x1F1F7),
    (0x1F1F8, 0x1F1F8),
    (0x1F1F8, 0x1F1F9),
    (0x1F1F8, 0x1F1FB),
    (0x1F1F8, 0x1F1FD),
    (0x1F1F8, 0x1F1FE),
    (0x1F1F8, 0x1F1FF),
    (0x1F1F9, 0x1F1E6),
    (0x1F1F9, 0x1F1E8),
    (0x1F1F9, 0x1F1E9),
    (0x1F1F9, 0x1F1EB),
    (0x1F1F9, 0x1F1EC),
    (0x1F1F9, 0x1F1ED),
    (0x1F1F9, 0x1F1EF),
    (0x1F1F9, 0x1F1F0),
    (0x1F1F9, 0x1F1F1),
    (0x1F1F9, 0x1F1F2),
    (0x1F1F9, 0x1F1F3),
    (0x1F1F9, 0x1F1F4),
    (0x1F1F9, 0x1F1F7),
    (0x1F1F9, 0x1F1F9),
    (0x1F1F9, 0x1F1FB),
    (0x1F1F9, 0x1F1FC),
    (0x1F1F9, 0x1F1FF),
    (0x1F1FA, 0x1F1E6),
    (0x1F1FA, 0x1F1EC),
    (0x1F1FA, 0x1F1F2),
    (0x1F1FA, 0x1F1F3),
    (0x1F1FA, 0x1F1F8),
    (0x1F1FA, 0x1F1FE),
    (0x1F1FA, 0x1F1FF),
    (0x1F1FB, 0x1F1E6),
    (0x1F1FB, 0x1F1E8),
    (0x1F1FB, 0x1F1EA),
    (0x1F1FB, 0x1F1EC),
    (0x1F1FB, 0x1F1EE),
    (0x1F1FB, 0x1F1F3),
    (0x1F1FB, 0x1F1FA),
    (0x1F1FC, 0x1F1EB),
    (0x1F1FC, 0x1F1F8),
    (0x1F1FD, 0x1F1F0),
    (0x1F1FE, 0x1F1EA),
    (0x1F1FE, 0x1F1F9),
    (0x1F1FF, 0x1F1E6),
    (0x1F1FF, 0x1F1F2),
    (0x1F1FF, 0x1F1FC),
];
// Keycap bases {# * 0-9}; keycap sequence = base + U+FE0F + U+20E3.
static KEYCAP_BASES: &[(u32, u32)] = &[
    (0x0023, 0x0023),
    (0x002A, 0x002A),
    (0x0030, 0x0030),
    (0x0031, 0x0031),
    (0x0032, 0x0032),
    (0x0033, 0x0033),
    (0x0034, 0x0034),
    (0x0035, 0x0035),
    (0x0036, 0x0036),
    (0x0037, 0x0037),
    (0x0038, 0x0038),
    (0x0039, 0x0039),
];
// RGI tag sequences (3 subdivision flags) per the runtime probe.
static RGI_TAG_SEQUENCES: &[&[u32]] = &[
    &[
        0x1F3F4, 0xE0067, 0xE0062, 0xE0065, 0xE006E, 0xE0067, 0xE007F,
    ],
    &[
        0x1F3F4, 0xE0067, 0xE0062, 0xE0073, 0xE0063, 0xE0074, 0xE007F,
    ],
    &[
        0x1F3F4, 0xE0067, 0xE0062, 0xE0077, 0xE006C, 0xE0073, 0xE007F,
    ],
];
// RGI ZWJ sequences per the runtime probe (sorted lexicographically;
// the source file is NOT in lexicographic order — binary search requires it).
static RGI_ZWJ_SEQUENCES: &[&[u32]] = &[
    &[0x26D3, 0xFE0F, 0x200D, 0x1F4A5],
    &[0x26F9, 0xFE0F, 0x200D, 0x2640, 0xFE0F],
    &[0x26F9, 0xFE0F, 0x200D, 0x2642, 0xFE0F],
    &[0x26F9, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x26F9, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x26F9, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x26F9, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x26F9, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x26F9, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x26F9, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x26F9, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x26F9, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x26F9, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x2764, 0xFE0F, 0x200D, 0x1F525],
    &[0x2764, 0xFE0F, 0x200D, 0x1FA79],
    &[0x1F344, 0x200D, 0x1F7EB],
    &[0x1F34B, 0x200D, 0x1F7E9],
    &[0x1F3C3, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C3, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3C3, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FB, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FB, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FB, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FC, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FC, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FD, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FD, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FE, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FE, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FE, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C3, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FF, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F3C3, 0x1F3FF, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F3C3, 0x1F3FF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F3C4, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C4, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3C4, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C4, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3C4, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C4, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3C4, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C4, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3C4, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C4, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3C4, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3C4, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CA, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CA, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CA, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CA, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CA, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CA, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CA, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CA, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CA, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CA, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CA, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CA, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CB, 0xFE0F, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CB, 0xFE0F, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CB, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CB, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CB, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CB, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CB, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CB, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CB, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CB, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CB, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CB, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CC, 0xFE0F, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CC, 0xFE0F, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CC, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CC, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CC, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CC, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CC, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CC, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CC, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CC, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3CC, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F3CC, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F3F3, 0xFE0F, 0x200D, 0x26A7, 0xFE0F],
    &[0x1F3F3, 0xFE0F, 0x200D, 0x1F308],
    &[0x1F3F4, 0x200D, 0x2620, 0xFE0F],
    &[0x1F408, 0x200D, 0x2B1B],
    &[0x1F415, 0x200D, 0x1F9BA],
    &[0x1F426, 0x200D, 0x2B1B],
    &[0x1F426, 0x200D, 0x1F525],
    &[0x1F43B, 0x200D, 0x2744, 0xFE0F],
    &[0x1F441, 0xFE0F, 0x200D, 0x1F5E8, 0xFE0F],
    &[0x1F468, 0x200D, 0x2695, 0xFE0F],
    &[0x1F468, 0x200D, 0x2696, 0xFE0F],
    &[0x1F468, 0x200D, 0x2708, 0xFE0F],
    &[0x1F468, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468],
    &[
        0x1F468, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468,
    ],
    &[0x1F468, 0x200D, 0x1F33E],
    &[0x1F468, 0x200D, 0x1F373],
    &[0x1F468, 0x200D, 0x1F37C],
    &[0x1F468, 0x200D, 0x1F393],
    &[0x1F468, 0x200D, 0x1F3A4],
    &[0x1F468, 0x200D, 0x1F3A8],
    &[0x1F468, 0x200D, 0x1F3EB],
    &[0x1F468, 0x200D, 0x1F3ED],
    &[0x1F468, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F466, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F467],
    &[0x1F468, 0x200D, 0x1F467, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F467, 0x200D, 0x1F467],
    &[0x1F468, 0x200D, 0x1F468, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F468, 0x200D, 0x1F466, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F468, 0x200D, 0x1F467],
    &[0x1F468, 0x200D, 0x1F468, 0x200D, 0x1F467, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F468, 0x200D, 0x1F467, 0x200D, 0x1F467],
    &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F466, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467],
    &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F466],
    &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F467],
    &[0x1F468, 0x200D, 0x1F4BB],
    &[0x1F468, 0x200D, 0x1F4BC],
    &[0x1F468, 0x200D, 0x1F527],
    &[0x1F468, 0x200D, 0x1F52C],
    &[0x1F468, 0x200D, 0x1F680],
    &[0x1F468, 0x200D, 0x1F692],
    &[0x1F468, 0x200D, 0x1F9AF],
    &[0x1F468, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x200D, 0x1F9B0],
    &[0x1F468, 0x200D, 0x1F9B1],
    &[0x1F468, 0x200D, 0x1F9B2],
    &[0x1F468, 0x200D, 0x1F9B3],
    &[0x1F468, 0x200D, 0x1F9BC],
    &[0x1F468, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x200D, 0x1F9BD],
    &[0x1F468, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FB, 0x200D, 0x2695, 0xFE0F],
    &[0x1F468, 0x1F3FB, 0x200D, 0x2696, 0xFE0F],
    &[0x1F468, 0x1F3FB, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F33E],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F373],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F37C],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F393],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F3A4],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F3A8],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F3EB],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F3ED],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F4BB],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F4BC],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F527],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F52C],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F680],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F692],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9AF],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9B0],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9B1],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9B2],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9B3],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9BC],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9BD],
    &[0x1F468, 0x1F3FB, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FC, 0x200D, 0x2695, 0xFE0F],
    &[0x1F468, 0x1F3FC, 0x200D, 0x2696, 0xFE0F],
    &[0x1F468, 0x1F3FC, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F33E],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F373],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F37C],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F393],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F3A4],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F3A8],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F3EB],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F3ED],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F4BB],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F4BC],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F527],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F52C],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F680],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F692],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9AF],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9B0],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9B1],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9B2],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9B3],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9BC],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9BD],
    &[0x1F468, 0x1F3FC, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FD, 0x200D, 0x2695, 0xFE0F],
    &[0x1F468, 0x1F3FD, 0x200D, 0x2696, 0xFE0F],
    &[0x1F468, 0x1F3FD, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F33E],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F373],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F37C],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F393],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F3A4],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F3A8],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F3EB],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F3ED],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F4BB],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F4BC],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F527],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F52C],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F680],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F692],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9AF],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9B0],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9B1],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9B2],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9B3],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9BC],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9BD],
    &[0x1F468, 0x1F3FD, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FE, 0x200D, 0x2695, 0xFE0F],
    &[0x1F468, 0x1F3FE, 0x200D, 0x2696, 0xFE0F],
    &[0x1F468, 0x1F3FE, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F33E],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F373],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F37C],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F393],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F3A4],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F3A8],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F3EB],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F3ED],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F4BB],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F4BC],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F527],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F52C],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F680],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F692],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9AF],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9B0],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9B1],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9B2],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9B3],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9BC],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9BD],
    &[0x1F468, 0x1F3FE, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FF, 0x200D, 0x2695, 0xFE0F],
    &[0x1F468, 0x1F3FF, 0x200D, 0x2696, 0xFE0F],
    &[0x1F468, 0x1F3FF, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F468, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F33E],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F373],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F37C],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F393],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F3A4],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F3A8],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F3EB],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F3ED],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F4BB],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F4BC],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F527],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F52C],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F680],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F692],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9AF],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9B0],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9B1],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9B2],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9B3],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9BC],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9BD],
    &[0x1F468, 0x1F3FF, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x200D, 0x2695, 0xFE0F],
    &[0x1F469, 0x200D, 0x2696, 0xFE0F],
    &[0x1F469, 0x200D, 0x2708, 0xFE0F],
    &[0x1F469, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468],
    &[0x1F469, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469],
    &[
        0x1F469, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468,
    ],
    &[
        0x1F469, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469,
    ],
    &[0x1F469, 0x200D, 0x1F33E],
    &[0x1F469, 0x200D, 0x1F373],
    &[0x1F469, 0x200D, 0x1F37C],
    &[0x1F469, 0x200D, 0x1F393],
    &[0x1F469, 0x200D, 0x1F3A4],
    &[0x1F469, 0x200D, 0x1F3A8],
    &[0x1F469, 0x200D, 0x1F3EB],
    &[0x1F469, 0x200D, 0x1F3ED],
    &[0x1F469, 0x200D, 0x1F466],
    &[0x1F469, 0x200D, 0x1F466, 0x200D, 0x1F466],
    &[0x1F469, 0x200D, 0x1F467],
    &[0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F466],
    &[0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F467],
    &[0x1F469, 0x200D, 0x1F469, 0x200D, 0x1F466],
    &[0x1F469, 0x200D, 0x1F469, 0x200D, 0x1F466, 0x200D, 0x1F466],
    &[0x1F469, 0x200D, 0x1F469, 0x200D, 0x1F467],
    &[0x1F469, 0x200D, 0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F466],
    &[0x1F469, 0x200D, 0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F467],
    &[0x1F469, 0x200D, 0x1F4BB],
    &[0x1F469, 0x200D, 0x1F4BC],
    &[0x1F469, 0x200D, 0x1F527],
    &[0x1F469, 0x200D, 0x1F52C],
    &[0x1F469, 0x200D, 0x1F680],
    &[0x1F469, 0x200D, 0x1F692],
    &[0x1F469, 0x200D, 0x1F9AF],
    &[0x1F469, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x200D, 0x1F9B0],
    &[0x1F469, 0x200D, 0x1F9B1],
    &[0x1F469, 0x200D, 0x1F9B2],
    &[0x1F469, 0x200D, 0x1F9B3],
    &[0x1F469, 0x200D, 0x1F9BC],
    &[0x1F469, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x200D, 0x1F9BD],
    &[0x1F469, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FB, 0x200D, 0x2695, 0xFE0F],
    &[0x1F469, 0x1F3FB, 0x200D, 0x2696, 0xFE0F],
    &[0x1F469, 0x1F3FB, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F33E],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F373],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F37C],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F393],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F3A4],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F3A8],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F3EB],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F3ED],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F4BB],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F4BC],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F527],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F52C],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F680],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F692],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FC],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FD],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FE],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FF],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9AF],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9B0],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9B1],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9B2],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9B3],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9BC],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9BD],
    &[0x1F469, 0x1F3FB, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FC, 0x200D, 0x2695, 0xFE0F],
    &[0x1F469, 0x1F3FC, 0x200D, 0x2696, 0xFE0F],
    &[0x1F469, 0x1F3FC, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F33E],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F373],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F37C],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F393],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F3A4],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F3A8],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F3EB],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F3ED],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F4BB],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F4BC],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F527],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F52C],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F680],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F692],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FB],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FD],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FE],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FF],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9AF],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9B0],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9B1],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9B2],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9B3],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9BC],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9BD],
    &[0x1F469, 0x1F3FC, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FD, 0x200D, 0x2695, 0xFE0F],
    &[0x1F469, 0x1F3FD, 0x200D, 0x2696, 0xFE0F],
    &[0x1F469, 0x1F3FD, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F33E],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F373],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F37C],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F393],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F3A4],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F3A8],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F3EB],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F3ED],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F4BB],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F4BC],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F527],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F52C],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F680],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F692],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FB],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FC],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FE],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FF],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9AF],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9B0],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9B1],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9B2],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9B3],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9BC],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9BD],
    &[0x1F469, 0x1F3FD, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FE, 0x200D, 0x2695, 0xFE0F],
    &[0x1F469, 0x1F3FE, 0x200D, 0x2696, 0xFE0F],
    &[0x1F469, 0x1F3FE, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F33E],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F373],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F37C],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F393],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F3A4],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F3A8],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F3EB],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F3ED],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F4BB],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F4BC],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F527],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F52C],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F680],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F692],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FF],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FB],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FC],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FD],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FF],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9AF],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9B0],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9B1],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9B2],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9B3],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9BC],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9BD],
    &[0x1F469, 0x1F3FE, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FF, 0x200D, 0x2695, 0xFE0F],
    &[0x1F469, 0x1F3FF, 0x200D, 0x2696, 0xFE0F],
    &[0x1F469, 0x1F3FF, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F468, 0x1F3FF,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FB,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FC,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FD,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FE,
    ],
    &[
        0x1F469, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F469, 0x1F3FF,
    ],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F33E],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F373],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F37C],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F393],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F3A4],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F3A8],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F3EB],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F3ED],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F4BB],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F4BC],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F527],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F52C],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F680],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F692],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FB],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FC],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FD],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F468, 0x1F3FE],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FB],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FC],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FD],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F469, 0x1F3FE],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9AF],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9B0],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9B1],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9B2],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9B3],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9BC],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9BD],
    &[0x1F469, 0x1F3FF, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F46E, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46E, 0x200D, 0x2642, 0xFE0F],
    &[0x1F46E, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46E, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F46E, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46E, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F46E, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46E, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F46E, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46E, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F46E, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46E, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F46F, 0x200D, 0x2640, 0xFE0F],
    &[0x1F46F, 0x200D, 0x2642, 0xFE0F],
    &[0x1F470, 0x200D, 0x2640, 0xFE0F],
    &[0x1F470, 0x200D, 0x2642, 0xFE0F],
    &[0x1F470, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F470, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F470, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F470, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F470, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F470, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F470, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F470, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F470, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F470, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F471, 0x200D, 0x2640, 0xFE0F],
    &[0x1F471, 0x200D, 0x2642, 0xFE0F],
    &[0x1F471, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F471, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F471, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F471, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F471, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F471, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F471, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F471, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F471, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F471, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F473, 0x200D, 0x2640, 0xFE0F],
    &[0x1F473, 0x200D, 0x2642, 0xFE0F],
    &[0x1F473, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F473, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F473, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F473, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F473, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F473, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F473, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F473, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F473, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F473, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F477, 0x200D, 0x2640, 0xFE0F],
    &[0x1F477, 0x200D, 0x2642, 0xFE0F],
    &[0x1F477, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F477, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F477, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F477, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F477, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F477, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F477, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F477, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F477, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F477, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F481, 0x200D, 0x2640, 0xFE0F],
    &[0x1F481, 0x200D, 0x2642, 0xFE0F],
    &[0x1F481, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F481, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F481, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F481, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F481, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F481, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F481, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F481, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F481, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F481, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F482, 0x200D, 0x2640, 0xFE0F],
    &[0x1F482, 0x200D, 0x2642, 0xFE0F],
    &[0x1F482, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F482, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F482, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F482, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F482, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F482, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F482, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F482, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F482, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F482, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F486, 0x200D, 0x2640, 0xFE0F],
    &[0x1F486, 0x200D, 0x2642, 0xFE0F],
    &[0x1F486, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F486, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F486, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F486, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F486, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F486, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F486, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F486, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F486, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F486, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F487, 0x200D, 0x2640, 0xFE0F],
    &[0x1F487, 0x200D, 0x2642, 0xFE0F],
    &[0x1F487, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F487, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F487, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F487, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F487, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F487, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F487, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F487, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F487, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F487, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F575, 0xFE0F, 0x200D, 0x2640, 0xFE0F],
    &[0x1F575, 0xFE0F, 0x200D, 0x2642, 0xFE0F],
    &[0x1F575, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F575, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F575, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F575, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F575, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F575, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F575, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F575, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F575, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F575, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F62E, 0x200D, 0x1F4A8],
    &[0x1F635, 0x200D, 0x1F4AB],
    &[0x1F636, 0x200D, 0x1F32B, 0xFE0F],
    &[0x1F642, 0x200D, 0x2194, 0xFE0F],
    &[0x1F642, 0x200D, 0x2195, 0xFE0F],
    &[0x1F645, 0x200D, 0x2640, 0xFE0F],
    &[0x1F645, 0x200D, 0x2642, 0xFE0F],
    &[0x1F645, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F645, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F645, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F645, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F645, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F645, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F645, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F645, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F645, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F645, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F646, 0x200D, 0x2640, 0xFE0F],
    &[0x1F646, 0x200D, 0x2642, 0xFE0F],
    &[0x1F646, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F646, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F646, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F646, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F646, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F646, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F646, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F646, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F646, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F646, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F647, 0x200D, 0x2640, 0xFE0F],
    &[0x1F647, 0x200D, 0x2642, 0xFE0F],
    &[0x1F647, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F647, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F647, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F647, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F647, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F647, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F647, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F647, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F647, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F647, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64B, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64B, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64B, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64B, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64B, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64B, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64B, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64B, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64B, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64B, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64B, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64B, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64D, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64D, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64D, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64D, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64D, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64D, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64D, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64D, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64D, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64D, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64D, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64D, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64E, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64E, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64E, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64E, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64E, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64E, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64E, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64E, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64E, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64E, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F64E, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F64E, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6A3, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6A3, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6A3, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6A3, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6A3, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6A3, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6A3, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6A3, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6A3, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6A3, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6A3, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6A3, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B4, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B4, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B4, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B4, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B4, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B4, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B4, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B4, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B4, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B4, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B4, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B4, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B5, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B5, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B5, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B5, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B5, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B5, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B5, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B5, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B5, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B5, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B5, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B5, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B6, 0x200D, 0x2640, 0xFE0F],
    &[0x1F6B6, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x200D, 0x2642, 0xFE0F],
    &[0x1F6B6, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FB, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FB, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FB, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FC, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FC, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FD, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FD, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FE, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FE, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FE, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F6B6, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FF, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F6B6, 0x1F3FF, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F6B6, 0x1F3FF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F926, 0x200D, 0x2640, 0xFE0F],
    &[0x1F926, 0x200D, 0x2642, 0xFE0F],
    &[0x1F926, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F926, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F926, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F926, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F926, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F926, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F926, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F926, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F926, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F926, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F935, 0x200D, 0x2640, 0xFE0F],
    &[0x1F935, 0x200D, 0x2642, 0xFE0F],
    &[0x1F935, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F935, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F935, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F935, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F935, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F935, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F935, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F935, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F935, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F935, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F937, 0x200D, 0x2640, 0xFE0F],
    &[0x1F937, 0x200D, 0x2642, 0xFE0F],
    &[0x1F937, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F937, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F937, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F937, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F937, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F937, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F937, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F937, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F937, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F937, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F938, 0x200D, 0x2640, 0xFE0F],
    &[0x1F938, 0x200D, 0x2642, 0xFE0F],
    &[0x1F938, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F938, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F938, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F938, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F938, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F938, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F938, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F938, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F938, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F938, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F939, 0x200D, 0x2640, 0xFE0F],
    &[0x1F939, 0x200D, 0x2642, 0xFE0F],
    &[0x1F939, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F939, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F939, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F939, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F939, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F939, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F939, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F939, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F939, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F939, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93C, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93C, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93D, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93D, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93D, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93D, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93D, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93D, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93D, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93D, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93D, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93D, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93D, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93D, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93E, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93E, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93E, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93E, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93E, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93E, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93E, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93E, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93E, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93E, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F93E, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F93E, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B8, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B8, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B8, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B8, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B8, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B8, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B8, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B8, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B8, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B8, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B8, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B8, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B9, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B9, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B9, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B9, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B9, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B9, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B9, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B9, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B9, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B9, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9B9, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9B9, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CD, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CD, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CD, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CD, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CD, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CD, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CD, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CD, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CD, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CD, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CE, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CE, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FB, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FB, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FB, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FC, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FC, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FD, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FD, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FE, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FE, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FE, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CE, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FF, 0x200D, 0x2640, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[
        0x1F9CE, 0x1F3FF, 0x200D, 0x2642, 0xFE0F, 0x200D, 0x27A1, 0xFE0F,
    ],
    &[0x1F9CE, 0x1F3FF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9CF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CF, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CF, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CF, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CF, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CF, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CF, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CF, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CF, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9CF, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9CF, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x2695, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x2696, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x2708, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x1F33E],
    &[0x1F9D1, 0x200D, 0x1F373],
    &[0x1F9D1, 0x200D, 0x1F37C],
    &[0x1F9D1, 0x200D, 0x1F384],
    &[0x1F9D1, 0x200D, 0x1F393],
    &[0x1F9D1, 0x200D, 0x1F3A4],
    &[0x1F9D1, 0x200D, 0x1F3A8],
    &[0x1F9D1, 0x200D, 0x1F3EB],
    &[0x1F9D1, 0x200D, 0x1F3ED],
    &[0x1F9D1, 0x200D, 0x1F4BB],
    &[0x1F9D1, 0x200D, 0x1F4BC],
    &[0x1F9D1, 0x200D, 0x1F527],
    &[0x1F9D1, 0x200D, 0x1F52C],
    &[0x1F9D1, 0x200D, 0x1F680],
    &[0x1F9D1, 0x200D, 0x1F692],
    &[0x1F9D1, 0x200D, 0x1F91D, 0x200D, 0x1F9D1],
    &[0x1F9D1, 0x200D, 0x1F9AF],
    &[0x1F9D1, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x1F9B0],
    &[0x1F9D1, 0x200D, 0x1F9B1],
    &[0x1F9D1, 0x200D, 0x1F9B2],
    &[0x1F9D1, 0x200D, 0x1F9B3],
    &[0x1F9D1, 0x200D, 0x1F9BC],
    &[0x1F9D1, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x1F9BD],
    &[0x1F9D1, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x200D, 0x1F9D1, 0x200D, 0x1F9D2],
    &[0x1F9D1, 0x200D, 0x1F9D1, 0x200D, 0x1F9D2, 0x200D, 0x1F9D2],
    &[0x1F9D1, 0x200D, 0x1F9D2],
    &[0x1F9D1, 0x200D, 0x1F9D2, 0x200D, 0x1F9D2],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x2695, 0xFE0F],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x2696, 0xFE0F],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FB, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F33E],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F373],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F37C],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F384],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F393],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F3A4],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F3A8],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F3EB],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F3ED],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F4BB],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F4BC],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F527],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F52C],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F680],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F692],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FB],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FC],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FD],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FE],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FF],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9AF],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9B0],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9B1],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9B2],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9B3],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9BC],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9BD],
    &[0x1F9D1, 0x1F3FB, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x2695, 0xFE0F],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x2696, 0xFE0F],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FC, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F33E],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F373],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F37C],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F384],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F393],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F3A4],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F3A8],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F3EB],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F3ED],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F4BB],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F4BC],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F527],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F52C],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F680],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F692],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FB],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FC],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FD],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FE],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FF],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9AF],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9B0],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9B1],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9B2],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9B3],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9BC],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9BD],
    &[0x1F9D1, 0x1F3FC, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x2695, 0xFE0F],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x2696, 0xFE0F],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FD, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F33E],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F373],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F37C],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F384],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F393],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F3A4],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F3A8],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F3EB],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F3ED],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F4BB],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F4BC],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F527],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F52C],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F680],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F692],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FB],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FC],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FD],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FE],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FF],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9AF],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9B0],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9B1],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9B2],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9B3],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9BC],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9BD],
    &[0x1F9D1, 0x1F3FD, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x2695, 0xFE0F],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x2696, 0xFE0F],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FE, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FF,
    ],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F33E],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F373],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F37C],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F384],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F393],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F3A4],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F3A8],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F3EB],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F3ED],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F4BB],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F4BC],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F527],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F52C],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F680],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F692],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FB],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FC],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FD],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FE],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FF],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9AF],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9B0],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9B1],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9B2],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9B3],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9BC],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9BD],
    &[0x1F9D1, 0x1F3FE, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x2695, 0xFE0F],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x2696, 0xFE0F],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x2708, 0xFE0F],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F48B, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FB,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FC,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FD,
    ],
    &[
        0x1F9D1, 0x1F3FF, 0x200D, 0x2764, 0xFE0F, 0x200D, 0x1F9D1, 0x1F3FE,
    ],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F33E],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F373],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F37C],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F384],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F393],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F3A4],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F3A8],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F3EB],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F3ED],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F4BB],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F4BC],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F527],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F52C],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F680],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F692],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FB],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FC],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FD],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FE],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FF],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9AF],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9AF, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9B0],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9B1],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9B2],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9B3],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9BC],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9BC, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9BD],
    &[0x1F9D1, 0x1F3FF, 0x200D, 0x1F9BD, 0x200D, 0x27A1, 0xFE0F],
    &[0x1F9D4, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D4, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D4, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D4, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D4, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D4, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D4, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D4, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D4, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D4, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D4, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D4, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D6, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D6, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D6, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D6, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D6, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D6, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D6, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D6, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D6, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D6, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D6, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D6, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D7, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D7, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D7, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D7, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D7, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D7, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D7, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D7, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D7, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D7, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D7, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D7, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D8, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D8, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D8, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D8, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D8, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D8, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D8, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D8, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D8, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D8, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D8, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D8, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D9, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D9, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D9, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D9, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D9, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D9, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D9, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D9, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D9, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D9, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9D9, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9D9, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DA, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DA, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DA, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DA, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DA, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DA, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DA, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DA, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DA, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DA, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DA, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DA, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DB, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DB, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DB, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DB, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DB, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DB, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DB, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DB, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DB, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DB, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DC, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DC, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DC, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DC, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DC, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DC, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DC, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DC, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DC, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DC, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DD, 0x1F3FB, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DD, 0x1F3FB, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DD, 0x1F3FC, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DD, 0x1F3FC, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DD, 0x1F3FD, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DD, 0x1F3FD, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DD, 0x1F3FE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DD, 0x1F3FE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DD, 0x1F3FF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DD, 0x1F3FF, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DE, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DE, 0x200D, 0x2642, 0xFE0F],
    &[0x1F9DF, 0x200D, 0x2640, 0xFE0F],
    &[0x1F9DF, 0x200D, 0x2642, 0xFE0F],
    &[0x1FAF1, 0x1F3FB, 0x200D, 0x1FAF2, 0x1F3FC],
    &[0x1FAF1, 0x1F3FB, 0x200D, 0x1FAF2, 0x1F3FD],
    &[0x1FAF1, 0x1F3FB, 0x200D, 0x1FAF2, 0x1F3FE],
    &[0x1FAF1, 0x1F3FB, 0x200D, 0x1FAF2, 0x1F3FF],
    &[0x1FAF1, 0x1F3FC, 0x200D, 0x1FAF2, 0x1F3FB],
    &[0x1FAF1, 0x1F3FC, 0x200D, 0x1FAF2, 0x1F3FD],
    &[0x1FAF1, 0x1F3FC, 0x200D, 0x1FAF2, 0x1F3FE],
    &[0x1FAF1, 0x1F3FC, 0x200D, 0x1FAF2, 0x1F3FF],
    &[0x1FAF1, 0x1F3FD, 0x200D, 0x1FAF2, 0x1F3FB],
    &[0x1FAF1, 0x1F3FD, 0x200D, 0x1FAF2, 0x1F3FC],
    &[0x1FAF1, 0x1F3FD, 0x200D, 0x1FAF2, 0x1F3FE],
    &[0x1FAF1, 0x1F3FD, 0x200D, 0x1FAF2, 0x1F3FF],
    &[0x1FAF1, 0x1F3FE, 0x200D, 0x1FAF2, 0x1F3FB],
    &[0x1FAF1, 0x1F3FE, 0x200D, 0x1FAF2, 0x1F3FC],
    &[0x1FAF1, 0x1F3FE, 0x200D, 0x1FAF2, 0x1F3FD],
    &[0x1FAF1, 0x1F3FE, 0x200D, 0x1FAF2, 0x1F3FF],
    &[0x1FAF1, 0x1F3FF, 0x200D, 0x1FAF2, 0x1F3FB],
    &[0x1FAF1, 0x1F3FF, 0x200D, 0x1FAF2, 0x1F3FC],
    &[0x1FAF1, 0x1F3FF, 0x200D, 0x1FAF2, 0x1F3FD],
    &[0x1FAF1, 0x1F3FF, 0x200D, 0x1FAF2, 0x1F3FE],
];

#[cfg(test)]
mod tests {
    //! Ports of the upstream test files (intent, not line-by-line):
    //! `packages/tui/test/wrap-ansi.test.ts`, `truncate-to-width.test.ts`,
    //! `tab-width.test.ts` (utils-level cases; the TUI integration case
    //! "keeps tab-containing overlays on one physical terminal row" needs the
    //! `TUI` class and lands with the T11 engine), and
    //! `regression-regional-indicator-width.test.ts`.

    use super::*;

    /// #9746 (`bfa686240`): the precomputed CJK punctuation table must equal
    /// the runtime derivation — exactly the `CJK_BREAK_RANGES` characters
    /// the `regex` crate classifies as `\p{P}` (the tables the editor
    /// patterns compile against).
    #[test]
    fn cjk_punctuation_table_matches_unicode_derivation() {
        let punct = regex::Regex::new(r"^\p{P}$").expect("static punctuation regex");
        for &(lo, hi) in CJK_BREAK_RANGES {
            for cp in lo..=hi {
                let Some(c) = char::from_u32(cp) else {
                    continue;
                };
                let derived = punct.is_match(&c.to_string());
                let in_table = in_ranges(cp, CJK_PUNCTUATION_RANGES);
                assert_eq!(in_table, derived, "U+{cp:04X} table drift");
            }
        }
    }

    /// #9746: separators are whitespace or CJK punctuation — CJK letters
    /// are NOT separators (they stay part of words and paths).
    #[test]
    fn autocomplete_separators_cover_cjk_punctuation_only() {
        for separator in [
            '，', '．', '：', '；', '！', '？', '（', '）', '［', '］', '｛', '｝', '\u{201c}',
            '\u{201d}', '\u{2018}', '\u{2019}', '\u{2026}', '\u{2014}', '\u{3001}', '\u{3002}',
            '\u{300c}', '\u{300d}', '\u{300a}', '\u{300b}', '\u{3010}', '\u{3011}',
        ] {
            assert!(
                is_cjk_punctuation_char(separator),
                "U+{:04X}",
                separator as u32
            );
            assert!(
                is_autocomplete_separator(separator),
                "U+{:04X}",
                separator as u32
            );
        }
        for letter in [
            '文',
            '说',
            '明',
            'あ',
            'カ',
            '한',
            'ㄅ',
            '\u{3099}',
            '\u{e0100}',
            '々',
            'Ａ',
        ] {
            assert!(
                !is_autocomplete_separator(letter),
                "U+{:04X}",
                letter as u32
            );
        }
        assert!(
            is_autocomplete_separator('\u{3000}'),
            "ideographic space is whitespace"
        );
    }

    // ---- wrapTextWithAnsi: underline styling (wrap-ansi.test.ts) ----

    #[test]
    fn should_not_apply_underline_style_before_the_styled_text() {
        let underline_on = "\x1b[4m";
        let underline_off = "\x1b[24m";
        let url = "https://example.com/very/long/path/that/will/wrap";
        let text = format!("read this thread {underline_on}{url}{underline_off}");

        let wrapped = wrap_text_with_ansi(&text, 40);

        // First line should NOT contain underline code - it's just "read this thread"
        assert_eq!(wrapped[0], "read this thread");

        // Second line should start with underline, have URL content
        assert!(wrapped[1].starts_with(underline_on));
        assert!(wrapped[1].contains("https://"));
    }

    #[test]
    fn should_not_have_whitespace_before_underline_reset_code() {
        let underline_on = "\x1b[4m";
        let underline_off = "\x1b[24m";
        let text_with_underlined_trailing_space =
            format!("{underline_on}underlined text here {underline_off}more");

        let wrapped = wrap_text_with_ansi(&text_with_underlined_trailing_space, 18);

        assert!(!wrapped[0].contains(&format!(" {underline_off}")));
    }

    #[test]
    fn should_not_bleed_underline_to_padding_each_line_should_end_with_reset_for_underline_only() {
        let underline_on = "\x1b[4m";
        let underline_off = "\x1b[24m";
        let url = "https://example.com/very/long/path/that/will/definitely/wrap";
        let text = format!("prefix {underline_on}{url}{underline_off} suffix");

        let wrapped = wrap_text_with_ansi(&text, 30);

        // Middle lines (with underlined content) should end with underline-off,
        // not full reset.
        for line in &wrapped[1..wrapped.len() - 1] {
            if line.contains(underline_on) {
                assert!(line.ends_with(underline_off));
                assert!(!line.ends_with("\x1b[0m"));
            }
        }
    }

    // ---- wrapTextWithAnsi: background color preservation ----

    #[test]
    fn should_preserve_background_color_across_wrapped_lines_without_full_reset() {
        let bg_blue = "\x1b[44m";
        let reset = "\x1b[0m";
        let text = format!("{bg_blue}hello world this is blue background text{reset}");

        let wrapped = wrap_text_with_ansi(&text, 15);

        // Each line should have background color
        for line in &wrapped {
            assert!(line.contains(bg_blue));
        }

        // Middle lines should NOT end with full reset (kills background for padding)
        for line in &wrapped[..wrapped.len() - 1] {
            assert!(!line.ends_with("\x1b[0m"));
        }
    }

    #[test]
    fn should_reset_underline_but_preserve_background_when_wrapping_underlined_text_inside_background()
     {
        let underline_on = "\x1b[4m";
        let underline_off = "\x1b[24m";
        let reset = "\x1b[0m";

        let text = format!(
            "\x1b[41mprefix {underline_on}UNDERLINED_CONTENT_THAT_WRAPS{underline_off} suffix{reset}"
        );

        let wrapped = wrap_text_with_ansi(&text, 20);

        // All lines should have background color 41 (either as \x1b[41m or
        // combined like \x1b[4;41m)
        for line in &wrapped {
            let has_bg_color =
                line.contains("[41m") || line.contains(";41m") || line.contains("[41;");
            assert!(has_bg_color, "line lacks bg color: {line:?}");
        }

        // Lines with underlined content should use underline-off at end, not full reset
        for line in &wrapped[..wrapped.len() - 1] {
            if (line.contains("[4m") || line.contains("[4;") || line.contains(";4m"))
                && !line.contains(underline_off)
            {
                assert!(line.ends_with(underline_off));
                assert!(!line.ends_with("\x1b[0m"));
            }
        }
    }

    // ---- wrapTextWithAnsi: basic wrapping ----

    #[test]
    fn should_handle_lf_crlf_and_cr_line_endings() {
        assert_eq!(
            wrap_text_with_ansi("first\nsecond\r\nthird\rfourth", 80),
            vec!["first", "second", "third", "fourth"]
        );
    }

    #[test]
    fn should_preserve_ansi_state_across_crlf_and_cr_line_endings() {
        let red = "\x1b[31m";
        let reset = "\x1b[0m";

        assert_eq!(
            wrap_text_with_ansi(&format!("{red}first\r\nsecond\rthird{reset}"), 80),
            vec![
                format!("{red}first"),
                format!("{red}second"),
                format!("{red}third{reset}"),
            ]
        );
    }

    #[test]
    fn should_wrap_plain_text_correctly() {
        let text = "hello world this is a test";
        let wrapped = wrap_text_with_ansi(text, 10);

        assert!(wrapped.len() > 1);
        for line in &wrapped {
            assert!(visible_width(line) <= 10);
        }
    }

    #[test]
    fn should_break_cjk_runs_at_grapheme_boundaries_after_latin_text() {
        let text = "This is an example 中文汉字测试段落内容中文汉字测试段落内容.";
        let wrapped = wrap_text_with_ansi(text, 40);

        assert_eq!(
            wrapped,
            vec![
                "This is an example 中文汉字测试段落内容",
                "中文汉字测试段落内容."
            ]
        );
        for line in &wrapped {
            assert!(visible_width(line) <= 40);
        }
    }

    #[test]
    fn should_preserve_color_codes_when_wrapping_cjk_runs() {
        let red = "\x1b[31m";
        let reset = "\x1b[0m";
        let text =
            format!("{red}This is an example 中文汉字测试段落内容中文汉字测试段落内容.{reset}");
        let wrapped = wrap_text_with_ansi(&text, 40);

        assert_eq!(wrapped.len(), 2);
        assert_eq!(
            wrapped[0],
            format!("{red}This is an example 中文汉字测试段落内容")
        );
        assert_eq!(wrapped[1], format!("{red}中文汉字测试段落内容.{reset}"));
        for line in &wrapped {
            assert!(visible_width(line) <= 40);
        }
    }

    #[test]
    fn should_ignore_osc_133_semantic_markers_in_visible_width() {
        let text = "\x1b]133;A\x07hello\x1b]133;B\x07";
        assert_eq!(visible_width(text), 5);
    }

    #[test]
    fn should_ignore_osc_sequences_terminated_with_st_in_visible_width() {
        let text = "\x1b]133;A\x1b\\hello\x1b]133;B\x1b\\";
        assert_eq!(visible_width(text), 5);
    }

    #[test]
    fn should_treat_isolated_regional_indicators_as_width_2() {
        assert_eq!(visible_width("🇨"), 2);
        assert_eq!(visible_width("🇨🇳"), 2);
    }

    // ---- styled-ASCII fast path (utils.ts @ b485fa312) ----
    //
    // Ports of `test/visible-width.test.ts`: styled ASCII measures without
    // per-line grapheme segmentation or allocation.

    #[test]
    fn should_measure_styled_ascii_without_counting_escape_sequences() {
        assert_eq!(visible_width("\x1b[38;5;4mhello\x1b[39m world"), 11);
        assert_eq!(
            visible_width("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
            4
        );
        assert_eq!(visible_width("\x1b]133;A\x1b\\prompt"), 6);
        assert_eq!(visible_width("\x1b_pi:c\x07cursor"), 6);
    }

    #[test]
    fn should_count_tabs_as_three_columns_in_styled_text() {
        assert_eq!(visible_width("\x1b[1ma\tb\x1b[22m"), 5);
    }

    #[test]
    fn should_measure_styled_non_ascii_text() {
        assert_eq!(visible_width("\x1b[31m日本\x1b[39m ok"), 7);
        assert_eq!(visible_width("\x1b[31m─→\x1b[39m"), 2);
    }

    #[test]
    fn should_treat_unterminated_escape_sequences_as_zero_width_control_characters() {
        assert_eq!(visible_width("\x1b[31"), 3);
        assert_eq!(visible_width("a\x1b"), 1);
    }

    // ---- V111-05 R2-C01: non-ASCII width and standalone grapheme fast path ----

    fn reference_visible_width(text: &str) -> usize {
        let mut clean = text.to_string();
        if text.contains('\t') {
            clean = clean.replace('\t', "   ");
        }
        if clean.contains('\x1b') {
            let mut stripped = String::with_capacity(clean.len());
            let mut i = 0;
            while i < clean.len() {
                if let Some(ansi) = extract_ansi_code(&clean, i) {
                    i += ansi.length;
                    continue;
                }
                let ch = clean[i..].chars().next().unwrap_or('\u{fffd}');
                stripped.push(ch);
                i += ch.len_utf8();
            }
            clean = stripped;
        }
        clean.graphemes(true).map(grapheme_width).sum()
    }

    fn truncate_fragment_to_width_reference(text: &str, max_width: usize) -> (String, usize) {
        if max_width == 0 || text.is_empty() {
            return (String::new(), 0);
        }
        if is_printable_ascii(text) {
            let clipped = &text[..max_width.min(text.len())];
            return (clipped.to_string(), clipped.len());
        }
        let has_ansi = text.contains('\x1b');
        let has_tabs = text.contains('\t');
        if !has_ansi && !has_tabs {
            let mut result = String::new();
            let mut width = 0;
            for segment in text.graphemes(true) {
                let w = grapheme_width(segment);
                if width + w > max_width {
                    break;
                }
                result.push_str(segment);
                width += w;
            }
            return (result, width);
        }
        let mut result = String::new();
        let mut width = 0;
        let mut i = 0;
        let mut pending_ansi = String::new();
        while i < text.len() {
            if let Some(ansi) = extract_ansi_code(text, i) {
                pending_ansi.push_str(ansi.code);
                i += ansi.length;
                continue;
            }
            if text.as_bytes()[i] == b'\t' {
                if width + 3 > max_width {
                    break;
                }
                if !pending_ansi.is_empty() {
                    result.push_str(&pending_ansi);
                    pending_ansi.clear();
                }
                result.push('\t');
                width += 3;
                i += 1;
                continue;
            }
            let mut end = i;
            while end < text.len() && text.as_bytes()[end] != b'\t' {
                if extract_ansi_code(text, end).is_some() {
                    break;
                }
                end += 1;
            }
            for segment in text[i..end].graphemes(true) {
                let w = grapheme_width(segment);
                if width + w > max_width {
                    return (result, width);
                }
                if !pending_ansi.is_empty() {
                    result.push_str(&pending_ansi);
                    pending_ansi.clear();
                }
                result.push_str(segment);
                width += w;
            }
            i = end;
        }
        (result, width)
    }

    fn v111_grapheme_corpus() -> Vec<String> {
        let mut corpus = Vec::new();
        let mut blocks = String::new();
        for code in 0x2500u32..=0x259f {
            blocks.push(char::from_u32(code).unwrap());
        }
        corpus.push(blocks.clone());
        corpus.push("\x1b[31m│ row 0001 │\x1b[0m".to_string());
        corpus.push("\x1b]8;;https://example.com\x07│link│\x1b]8;;\x07".to_string());
        corpus.push("╭─╮\t█░".to_string());
        corpus.push("Ελληνικά κείμενο αβγδεζηθικλμνξοπρστυφχψω".to_string());
        corpus.push("привет мир ивет α".to_string());
        corpus.push("ае\u{301}бвгд".to_string());
        for mark in 0x0483u32..=0x0489 {
            let mark = char::from_u32(mark).unwrap();
            corpus.push(format!("ж{mark}→"));
            corpus.push(format!("│{mark}│"));
        }
        corpus.push("ж\u{0483}ж\u{0483}ж\u{0483}".to_string());
        corpus.push("日本語中文汉字测试 한국어".to_string());
        corpus.push("ひらがなカタカナ".to_string());
        corpus.push("ＡＢＣ１２３".to_string());
        corpus.push("café e\u{301} → ± × ÷".to_string());
        corpus.push("र्क नेटवर्क".to_string());
        corpus.push("│👩‍💻│ ❤️ 🇨🇳 👍🏽 🏳️‍🌈 👨‍👩‍👧‍👦".to_string());
        corpus.push("│\u{301}│ ─\u{093e} │日本│".to_string());
        corpus.push("\x1b[38;5;4mпривет\x1b[39m αβγ".to_string());
        corpus.push("│ row 0001 │".to_string());
        // Deterministic combinations of standalone, complex and ANSI pieces.
        let pieces = [
            "a",
            "word",
            " ",
            "\t",
            "é",
            "e\u{301}",
            "→",
            "±",
            "─",
            "█",
            "│",
            "αβγ",
            "привет",
            "ж\u{0483}",
            "ж\u{0484}",
            "中",
            "日本語",
            "한국어",
            "Ａ",
            "👍",
            "👍🏽",
            "🇨🇳",
            "👩‍💻",
            "❤️",
            "\u{200d}",
            "\u{fe0f}",
            "\u{0301}",
            "र्क",
            "\x1b[31m",
            "\x1b[0m",
            "\x1b]8;;https://e.invalid\x07",
            "\x1b]8;;\x07",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..400 {
            let count = 1 + (next() % 12) as usize;
            let mut text = String::new();
            for _ in 0..count {
                text.push_str(pieces[(next() % pieces.len() as u64) as usize]);
            }
            corpus.push(text);
        }
        corpus
    }

    #[test]
    fn grapheme_fast_path_matches_unicode_segmentation_and_widths() {
        for text in v111_grapheme_corpus() {
            let expected: Vec<&str> = text.graphemes(true).collect();
            let actual: Vec<&str> = iter_graphemes(&text).collect();
            assert_eq!(actual, expected, "grapheme split mismatch for {text:?}");
            let expected_width = reference_visible_width(&text);
            assert_eq!(
                visible_width(&text),
                expected_width,
                "visible_width mismatch for {text:?}"
            );
            if let Some(width) = simple_visible_width(&text) {
                assert_eq!(width, expected_width, "simple width mismatch for {text:?}");
            }
            let visible = expected_width;
            for max_width in [0usize, 1, 2, 3, 5, 8, 13, 21, visible, visible + 1] {
                assert_eq!(
                    truncate_fragment_to_width(&text, max_width),
                    truncate_fragment_to_width_reference(&text, max_width),
                    "truncate_fragment mismatch for {text:?} width {max_width}"
                );
            }
        }
    }

    #[test]
    fn simple_visible_width_counts_box_drawing_and_block_elements() {
        let mut blocks = String::new();
        for code in 0x2500u32..=0x259f {
            blocks.push(char::from_u32(code).unwrap());
            assert_eq!(
                simple_visible_width(&char::from_u32(code).unwrap().to_string()),
                Some(1),
                "U+{code:04X}"
            );
        }
        assert_eq!(simple_visible_width(&blocks), Some(160));
        assert_eq!(visible_width(&blocks), 160);
        assert_eq!(visible_width("╭─╮\t█░"), 8);
        assert_eq!(
            visible_width("\x1b]8;;https://example.com\x07│link│\x1b]8;;\x07"),
            6
        );
        // 1024 distinct framed rows exceed the 512-entry width cache; every
        // row stays on the no-allocation box-drawing fast path.
        for i in 0..1024 {
            let line = format!("\x1b[31m│ row {i:04} │\x1b[0m");
            assert_eq!(simple_visible_width(&line), Some(12));
            assert_eq!(visible_width(&line), 12);
        }
        assert_eq!(simple_visible_width("café"), None);
    }

    #[test]
    fn complex_graphemes_stay_on_the_unicode_width_path() {
        assert_eq!(visible_width("│\u{0301}│"), 2);
        assert_eq!(visible_width("─\u{093e}"), 2);
        assert_eq!(visible_width("│日本│"), 6);
        assert_eq!(visible_width("│👩‍💻│"), 4);
        assert_eq!(visible_width("│❤️│"), 4);
        assert_eq!(visible_width("café e\u{301} →"), 8);
    }

    #[test]
    fn standalone_character_table_covers_greek_and_cyrillic_without_combining_marks() {
        for c in [
            'a', ' ', '~', 'é', '÷', 'α', 'Ω', 'Ж', 'я', '─', '█', '→', '日', 'Ａ',
        ] {
            assert!(is_standalone_grapheme_char(c), "U+{:04X}", c as u32);
        }
        for c in [
            '\u{ad}', '\u{0301}', '\u{0483}', '\u{0489}', '\u{200d}', '\u{fe0f}', '\u{2028}',
            '\u{2060}', '\u{20d0}', '👍',
        ] {
            assert!(!is_standalone_grapheme_char(c), "U+{:04X}", c as u32);
        }
        // Ports of test/slice-graphemes.test.ts (#6665).
        assert_eq!(
            slice_with_width("привет αβγ", 2, 6, true),
            ("ивет α".to_string(), 6)
        );
        let titlo = "→ж\u{0483}→";
        assert_eq!(
            slice_with_width(titlo, 1, 1, true),
            ("ж\u{0483}".to_string(), 1)
        );
        assert_eq!(
            get_grapheme_cell_range(titlo, 2),
            Some(GraphemeCellRange { start: 2, end: 3 })
        );
        assert_eq!(wrap_text_with_ansi("привет мир", 6), vec!["привет", "мир"]);
        assert_eq!(
            wrap_text_with_ansi("ае\u{301}бвгд", 3),
            vec!["ае\u{301}б", "вгд"]
        );
        assert_eq!(
            truncate_to_width("Ελληνικά κείμενο", 8, "…", false),
            "Ελληνικ\x1b[0m…\x1b[0m"
        );
        assert_eq!(
            truncate_to_width("ж\u{0483}ж\u{0483}ж\u{0483}", 2, "", false),
            "ж\u{0483}ж\u{0483}\x1b[0m"
        );
        assert_eq!(
            extract_segments("абв\u{0301}гдежз", 2, 5, 3, true),
            Segments {
                before: "аб".to_string(),
                before_width: 2,
                after: "ежз".to_string(),
                after_width: 3,
            }
        );
        assert_eq!(
            extract_segments("абв\u{0301}гд", 3, 4, 2, true).before,
            "абв\u{0301}"
        );
        // split_into_tokens_with_ansi and break_long_word_into consume the
        // same grapheme boundaries.
        assert_eq!(
            split_into_tokens_with_ansi("привет αβγ"),
            vec!["привет", " ", "αβγ"]
        );
        assert_eq!(
            wrap_text_with_ansi("Ελληνικά κείμενο", 8),
            vec!["Ελληνικά", "κείμενο"]
        );
        // OSC 8 link column lookup over Greek/Cyrillic text.
        let linked = "\x1b]8;;https://example.com\x07привет αβγ\x1b]8;;\x07";
        assert_eq!(
            get_osc8_link_at_column(linked, 0).as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            get_osc8_link_at_column(linked, 9).as_deref(),
            Some("https://example.com")
        );
        assert_eq!(get_osc8_link_at_column(linked, 10), None);
    }

    // ---- R5.3.2 grapheme-width exception table guards (dfe47d3fb) ----
    //
    // The full-code-point parity guard lives in
    // scripts/verify-tui-unicode-data.mjs (diffs TERMINAL_SPACING_MARK_RANGES
    // against the pinned runtime's regex evaluation). These unit tests pin
    // the v0.11 delta itself so `cargo test` alone catches table edits.

    /// The 14 non-spacing exceptions (upstream regex utils.ts:46-47 expanded:
    /// 065F 0F7F 102B 102C 1031 1033-1035 1038 103A-103E) are terminal
    /// spacing marks: each allocates one cell, including with no base char.
    #[test]
    fn non_spacing_exceptions_are_terminal_spacing_marks() {
        let exceptions = [
            0x065Fu32, 0x0F7F, 0x102B, 0x102C, 0x1031, 0x1033, 0x1034, 0x1035, 0x1038, 0x103A,
            0x103B, 0x103C, 0x103D, 0x103E,
        ];
        assert_eq!(exceptions.len(), 14);
        for cp in exceptions {
            let c = char::from_u32(cp).unwrap();
            assert!(
                is_terminal_spacing_mark_char(c),
                "U+{cp:04X} must be a terminal spacing mark"
            );
            assert_eq!(
                visible_width(&c.to_string()),
                1,
                "U+{cp:04X} without a base character must occupy one cell"
            );
        }
    }

    /// U+1734/U+302E/U+302F are subtracted from Spacing_Mark by the upstream
    /// regex — they must NOT be terminal spacing marks and stay zero-width.
    #[test]
    fn spacing_mark_exclusions_stay_zero_width() {
        for cp in [0x1734u32, 0x302E, 0x302F] {
            let c = char::from_u32(cp).unwrap();
            assert!(
                !is_terminal_spacing_mark_char(c),
                "U+{cp:04X} must be excluded from terminal spacing marks"
            );
            assert_eq!(
                visible_width(&c.to_string()),
                0,
                "U+{cp:04X} must stay zero-width"
            );
        }
    }

    #[test]
    fn should_truncate_trailing_whitespace_that_exceeds_width() {
        let two_spaces_wrapped_to_width1 = wrap_text_with_ansi("  ", 1);
        assert!(visible_width(&two_spaces_wrapped_to_width1[0]) <= 1);
    }

    #[test]
    fn should_preserve_color_codes_across_wraps() {
        let red = "\x1b[31m";
        let reset = "\x1b[0m";
        let text = format!("{red}hello world this is red{reset}");

        let wrapped = wrap_text_with_ansi(&text, 10);

        // Each continuation line should start with red code
        for line in &wrapped[1..] {
            assert!(line.starts_with(red));
        }

        // Middle lines should not end with full reset
        for line in &wrapped[..wrapped.len() - 1] {
            assert!(!line.ends_with("\x1b[0m"));
        }
    }

    // ---- wrapTextWithAnsi with OSC 8 hyperlinks ----

    #[test]
    fn re_emits_osc8_open_at_the_start_of_continuation_lines() {
        // A hyperlink whose text is long enough to wrap
        let url = "https://example.com";
        // OSC 8 open + text that is 10 visible chars + OSC 8 close
        let input = format!("\x1b]8;;{url}\x1b\\0123456789\x1b]8;;\x1b\\");
        let lines = wrap_text_with_ansi(&input, 6);
        let open = format!("\x1b]8;;{url}\x1b\\");

        // Every line that contains visible text from inside the hyperlink
        // should start with the OSC 8 open sequence (or be preceded by it).
        for line in &lines {
            let stripped = line.replace(&open, "").replace("\x1b[", "");
            if !stripped.trim().is_empty() {
                assert!(
                    line.starts_with(&open) || line.contains(&open),
                    "Line {line:?} has visible text but no OSC 8 re-open"
                );
            }
        }
    }

    #[test]
    fn closes_osc8_before_each_line_break() {
        let url = "https://example.com";
        let input = format!("\x1b]8;;{url}\x1b\\0123456789\x1b]8;;\x1b\\");
        let lines = wrap_text_with_ansi(&input, 6);
        let open = format!("\x1b]8;;{url}\x1b\\");

        for line in &lines[..lines.len() - 1] {
            // Every non-final line that is inside a hyperlink should end with the close
            if line.contains(&open) {
                assert!(
                    line.ends_with("\x1b]8;;\x1b\\"),
                    "Non-final line {line:?} is inside a hyperlink but does not close it"
                );
            }
        }
    }

    #[test]
    fn preserves_bel_terminators_when_wrapping_oauth_style_hyperlinks() {
        let url = format!("https://example.com/oauth/{}", "a".repeat(32));
        let input = format!("\x1b]8;;{url}\x07{url}\x1b]8;;\x07");
        let lines = wrap_text_with_ansi(&input, 20);

        assert!(lines.len() > 1);
        for line in &lines {
            let bel_open = format!("\x1b]8;;{url}\x07");
            let st_open = format!("\x1b]8;;{url}\x1b\\");
            assert!(
                line.contains(&bel_open),
                "Line {line:?} does not reopen the hyperlink with BEL"
            );
            assert!(
                !line.contains(&st_open),
                "Line {line:?} reopens the hyperlink with ST"
            );
        }
        for line in &lines[..lines.len() - 1] {
            assert!(
                line.ends_with("\x1b]8;;\x07"),
                "Line {line:?} does not close the hyperlink with BEL"
            );
        }
    }

    #[test]
    fn does_not_emit_osc8_sequences_on_lines_that_are_outside_the_hyperlink() {
        let url = "https://example.com";
        let input = format!("before \x1b]8;;{url}\x1b\\link\x1b]8;;\x1b\\ after");
        let lines = wrap_text_with_ansi(&input, 80);

        // With width 80 everything fits on one line; there should be exactly one
        // OSC 8 open and one OSC 8 close.
        assert_eq!(lines.len(), 1);
        let open = format!("\x1b]8;;{url}\x1b\\");
        assert_eq!(lines[0].matches(&open).count(), 1);
        assert_eq!(lines[0].matches("\x1b]8;;\x1b\\").count(), 1);
    }

    // ---- truncateToWidth (truncate-to-width.test.ts) ----

    #[test]
    fn keeps_output_within_width_for_very_large_unicode_input() {
        let text = "🙂界".repeat(100_000);
        let truncated = truncate_to_width(&text, 40, "…", false);

        assert!(visible_width(&truncated) <= 40);
        assert!(truncated.ends_with("…\x1b[0m"));
    }

    #[test]
    fn preserves_ansi_styling_for_kept_text_and_resets_before_and_after_ellipsis() {
        let text = format!("\x1b[31m{}", "hello ".repeat(1000) + "\x1b[0m");
        let truncated = truncate_to_width(&text, 20, "…", false);

        assert!(visible_width(&truncated) <= 20);
        assert!(truncated.contains("\x1b[31m"));
        assert!(truncated.ends_with("\x1b[0m…\x1b[0m"));
    }

    #[test]
    fn handles_malformed_ansi_escape_prefixes_without_hanging() {
        let text = format!("abc\x1bnot-ansi {}", "🙂".repeat(1000));
        let truncated = truncate_to_width(&text, 20, "…", false);

        assert!(visible_width(&truncated) <= 20);
    }

    #[test]
    fn clips_wide_ellipsis_safely_and_brackets_it_with_resets() {
        assert_eq!(truncate_to_width("abcdef", 1, "🙂", false), "");
        assert_eq!(
            truncate_to_width("abcdef", 2, "🙂", false),
            "\x1b[0m🙂\x1b[0m"
        );
        assert!(visible_width(&truncate_to_width("abcdef", 2, "🙂", false)) <= 2);
    }

    #[test]
    fn returns_the_original_text_when_it_already_fits_even_if_ellipsis_is_too_wide() {
        assert_eq!(truncate_to_width("a", 2, "🙂", false), "a");
        assert_eq!(truncate_to_width("界", 2, "🙂", false), "界");
    }

    #[test]
    fn pads_truncated_output_to_requested_width() {
        let truncated = truncate_to_width("🙂界🙂界🙂界", 8, "…", true);
        assert_eq!(visible_width(&truncated), 8);
    }

    #[test]
    fn adds_a_trailing_reset_when_truncating_without_an_ellipsis() {
        let truncated =
            truncate_to_width(&format!("\x1b[31m{}", "hello".repeat(100)), 10, "", false);
        assert!(visible_width(&truncated) <= 10);
        assert!(truncated.ends_with("\x1b[0m"));
    }

    #[test]
    fn keeps_a_contiguous_prefix_instead_of_skipping_a_wide_grapheme_and_resuming_later() {
        let truncated = truncate_to_width("🙂\t界 \x1b_abc\x07", 7, "…", true);
        assert_eq!(truncated, "🙂\t\x1b[0m…\x1b[0m ");
    }

    // `closes a BEL-terminated OSC 8 link when truncating its label`
    // (truncate-to-width.test.ts, b780d20aa + 229afb825), plus the
    // ST-terminated variant.
    #[test]
    fn closes_a_bel_terminated_osc8_link_when_truncating_its_label() {
        let open = "\x1b]8;;https://example.com\x07";
        let close = "\x1b]8;;\x07";
        let text = format!("{open}some-longer-label-here{close}");
        assert_eq!(
            truncate_to_width(&text, 15, "...", false),
            format!("{open}some-longer-{close}\x1b[0m...\x1b[0m")
        );
    }

    #[test]
    fn closes_an_st_terminated_osc8_link_when_truncating_its_label() {
        let open = "\x1b]8;;https://example.com\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        let text = format!("{open}some-longer-label-here{close}");
        assert_eq!(
            truncate_to_width(&text, 15, "...", false),
            format!("{open}some-longer-{close}\x1b[0m...\x1b[0m")
        );
    }

    #[test]
    fn does_not_emit_osc8_close_when_the_kept_prefix_has_no_open_hyperlink() {
        // Fast path: no OSC 8 at all.
        assert_eq!(
            truncate_to_width("some-longer-label-here", 15, "...", false),
            "some-longer-\x1b[0m...\x1b[0m"
        );
        // Hyperlink closed before the cut point.
        let open = "\x1b]8;;https://example.com\x07";
        let close = "\x1b]8;;\x07";
        let text = format!("{open}ab{close}some-longer-label-here");
        assert_eq!(
            truncate_to_width(&text, 15, "...", false),
            format!("{open}ab{close}some-longe\x1b[0m...\x1b[0m")
        );
    }

    // ---- visibleWidth (truncate-to-width.test.ts) ----

    #[test]
    fn counts_tabs_inline_and_skips_ansi_inline() {
        assert_eq!(visible_width("\t\x1b[31m界\x1b[0m"), 5);
    }

    // ---- grapheme width anchors (truncate-to-width.test.ts, dfe47d3fb) ----

    #[test]
    fn counts_indic_conjunct_spacing_code_points_within_grapheme_clusters() {
        assert_eq!(visible_width("र्क"), 2);
        assert_eq!(visible_width("नेटवर्क"), 5);
        assert_eq!(visible_width("सर्वाधिकार सुरक्षित। ऑर्डर पर क्लिक करें"), 33);
        assert_eq!(visible_width("র্ক"), 2);
        assert_eq!(visible_width("ર્ક"), 2);
        assert_eq!(visible_width("ର୍କ"), 2);
        assert_eq!(visible_width("ర్క"), 2);
        assert_eq!(visible_width("ര്‍ക"), 2);
    }

    #[test]
    fn keeps_ordinary_combining_marks_zero_width() {
        assert_eq!(visible_width("e\u{0301}"), 1);
        assert_eq!(visible_width("čřžůú"), 5);
        assert_eq!(visible_width("שָׁ"), 1);
        assert_eq!(visible_width("بّ"), 1);
        assert_eq!(visible_width("རྐ"), 1);
        assert_eq!(visible_width("ᜠ᜴"), 1);
        assert_eq!(visible_width("가〮"), 2);
        assert_eq!(visible_width("가〯"), 2);
    }

    #[test]
    fn keeps_cjk_and_japanese_width_accounting_unchanged() {
        assert_eq!(visible_width("网络"), 4);
        assert_eq!(visible_width("ネットワーク"), 12);
        assert_eq!(visible_width("が"), 2);
        assert_eq!(visible_width("か\u{3099}"), 2);
    }

    #[test]
    fn counts_myanmar_marks_that_terminals_allocate_cells_for() {
        assert_eq!(visible_width("ကာ"), 2);
        assert_eq!(visible_width("ကေ"), 2);
        assert_eq!(visible_width("က်"), 2);
        assert_eq!(visible_width("ကျ"), 2);
        assert_eq!(visible_width("ကြ"), 2);
        assert_eq!(visible_width("ကဳ"), 2);
        assert_eq!(visible_width("ကဴ"), 2);
        assert_eq!(visible_width("ကဵ"), 2);
        assert_eq!(visible_width("ကး"), 2);
        assert_eq!(visible_width("ကို"), 1);
        assert_eq!(visible_width("က္"), 1);
    }

    #[test]
    fn keeps_thai_and_lao_am_clusters_at_their_normal_cell_width() {
        assert_eq!(visible_width("ำ"), 1);
        assert_eq!(visible_width("ຳ"), 1);
        assert_eq!(visible_width("กำ"), 2);
        assert_eq!(visible_width("ກຳ"), 2);
    }

    #[test]
    fn normalizes_thai_and_lao_am_vowels_only_for_terminal_output() {
        assert_eq!(normalize_terminal_output("ำ"), "ํา");
        assert_eq!(normalize_terminal_output("ຳ"), "ໍາ");
        assert_eq!(
            visible_width(&normalize_terminal_output("ำabc")),
            visible_width("ำabc")
        );
        assert_eq!(
            visible_width(&normalize_terminal_output("ຳabc")),
            visible_width("ຳabc")
        );
    }

    // ---- tab width accounting (tab-width.test.ts, utils-level cases) ----

    // ---- sliceByColumn ANSI order regression (17f3dccbe, #10169) ----

    /// `regression-slice-by-column-ansi-order.test.ts`: a reset inside the
    /// kept range must stay after the style code that opened before it.
    #[test]
    fn keeps_a_reset_at_the_slice_start_after_earlier_style_codes() {
        let line = "\x1b[32mfoo\x1b[39m bar";
        assert_eq!(slice_by_column(line, 3, 4, true), "\x1b[32m\x1b[39m bar");
    }

    /// `regression-slice-by-column-ansi-order.test.ts`: color must not leak
    /// into text after a highlighted token.
    #[test]
    fn does_not_leak_color_into_text_after_a_highlighted_token() {
        let line = "Another \x1b[35malpha\x1b[39m line with \x1b[35mbeta\x1b[39m later.";
        let after = slice_by_column(line, 13, 100, true);
        assert_eq!(
            after,
            "\x1b[35m\x1b[39m line with \x1b[35mbeta\x1b[39m later."
        );
    }

    #[test]
    fn keeps_slice_helper_widths_consistent_with_visible_width() {
        let text = "out 192M\t.rpi/skill-tests/results-ha";
        let (slice_text, width) = slice_with_width(text, 0, 10, true);

        assert_eq!(slice_text, "out 192M");
        assert_eq!(width, 8);
        assert_eq!(visible_width(&slice_text), width);
    }

    #[test]
    fn keeps_overlay_segment_widths_consistent_with_visible_width() {
        let text = "out 192M\t.rpi/skill-tests/results-ha";
        let segments = extract_segments(text, 10, 13, 10, true);

        assert_eq!(segments.before, "out 192M");
        assert_eq!(segments.before_width, 8);
        assert_eq!(visible_width(&segments.before), segments.before_width);

        let tab_fits = extract_segments(text, 11, 13, 10, true);
        assert_eq!(tab_fits.before, "out 192M\t");
        assert_eq!(tab_fits.before_width, 11);
        assert_eq!(visible_width(&tab_fits.before), tab_fits.before_width);
    }

    #[test]
    fn keeps_tabs_inside_terminal_control_sequences_byte_identical() {
        let control_sequences = [
            "\x1b]8;;https://example.test/a\tb\x07",
            "\x1b]0;window\ttitle\x1b\\",
            "\x1b_payload\tdata\x1b\\",
        ];

        for control_sequence in control_sequences {
            let input = format!("{control_sequence}label\ttext");
            let expected = format!("{control_sequence}label   text");
            assert_eq!(normalize_terminal_output(&input), expected);
        }
    }

    // The upstream TUI-level case "keeps tab-containing overlays on one
    // physical terminal row" exercises the TUI class and will land with the
    // T11 engine port (crates/rpi-tui/src/tui.rs).

    // ---- regional indicator width regression (regression-regional-indicator-width.test.ts) ----

    #[test]
    fn treats_partial_flag_grapheme_as_full_width_to_avoid_streaming_render_drift() {
        // During streaming, "🇨🇳" often appears as an intermediate "🇨" first.
        // If "🇨" is measured as width 1 while the terminal renders it as width
        // 2, differential rendering can drift and leave stale characters.
        let partial_flag = "🇨";
        let list_line = "      - 🇨";

        assert_eq!(visible_width(partial_flag), 2);
        assert_eq!(visible_width(list_line), 10);
    }

    #[test]
    fn wraps_intermediate_partial_flag_list_line_before_overflow() {
        // Width 9 cannot fit "      - 🇨" if 🇨 is width 2 (8 + 2 = 10).
        // This must wrap to avoid terminal auto-wrap mismatch.
        let wrapped = wrap_text_with_ansi("      - 🇨", 9);

        assert_eq!(wrapped.len(), 2);
        assert_eq!(visible_width(&wrapped[0]), 7);
        assert_eq!(visible_width(&wrapped[1]), 2);
    }

    #[test]
    fn treats_all_regional_indicator_singleton_graphemes_as_width_2() {
        for cp in 0x1f1e6..=0x1f1ff {
            let regional_indicator = char::from_u32(cp).unwrap();
            assert_eq!(
                visible_width(&regional_indicator.to_string()),
                2,
                "Expected {regional_indicator} (U+{cp:04X}) to be width 2"
            );
        }
    }

    #[test]
    fn keeps_full_flag_pairs_at_width_2() {
        let samples = ["🇯🇵", "🇺🇸", "🇬🇧", "🇨🇳", "🇩🇪", "🇫🇷"];
        for flag in samples {
            assert_eq!(visible_width(flag), 2, "Expected {flag} to be width 2");
        }
    }

    #[test]
    fn keeps_common_streaming_emoji_intermediates_at_stable_width() {
        let samples = ["👍", "👍🏻", "✅", "⚡", "⚡️", "👨", "👨‍💻", "🏳️‍🌈"];
        for sample in samples {
            assert_eq!(visible_width(sample), 2, "Expected {sample} to be width 2");
        }
    }

    // ---- widthDivergenceExtra (ADR-0020; rpi addition, no upstream equivalent) ----

    #[test]
    fn divergence_extra_is_zero_for_ascii_and_wide_only_lines() {
        assert_eq!(width_divergence_extra(""), 0);
        assert_eq!(width_divergence_extra("plain ascii"), 0);
        // Wide chars measure 2 already — no divergence possible.
        assert_eq!(width_divergence_extra("界界界"), 0);
        assert_eq!(width_divergence_extra("✅ emoji measured wide"), 0);
    }

    #[test]
    fn divergence_extra_ignores_chars_no_terminal_renders_wide() {
        // Regression (editor borders vanished): box-drawing chars are never
        // rendered wide — never counted, so full-width border/separator lines
        // survive.
        assert_eq!(width_divergence_extra(&"─".repeat(40)), 0);
        assert_eq!(width_divergence_extra("│─┌┐└┘├┤"), 0);
        // Braille spinner cells likewise stay narrow everywhere.
        assert_eq!(width_divergence_extra("⠋ Working..."), 0);
        // East Asian Ambiguous is a documented residual (CJK-locale-only
        // divergence; see the function doc): not counted.
        assert_eq!(width_divergence_extra("a → b ± c — ×"), 0);
    }

    #[test]
    fn divergence_extra_counts_emoji_capable_narrow_chars() {
        // U+2713 CHECK MARK: measured 1, may render 2 via emoji font fallback.
        assert_eq!(width_divergence_extra("done ✓"), 1);
        // One per emoji-capable block (misc symbols / dingbats / stars).
        assert_eq!(width_divergence_extra("✓ ✔ ★"), 3);
        // Combining/zero-width chars never contribute.
        assert_eq!(width_divergence_extra("e\u{0301}"), 0);
    }

    #[test]
    fn divergence_extra_ignores_ansi_sequences() {
        assert_eq!(width_divergence_extra("\x1b[31m✓\x1b[0m"), 1);
        assert_eq!(
            width_divergence_extra("\x1b]8;;http://x\x07✓\x1b]8;;\x07"),
            1
        );
    }

    // ---- getGraphemeCellRange (utils.ts:319-341 @ 4181f66) ----

    #[test]
    fn grapheme_cell_range_reports_narrow_graphemes() {
        let range = get_grapheme_cell_range("hello", 2);
        assert_eq!(range, Some(GraphemeCellRange { start: 2, end: 3 }));
    }

    #[test]
    fn grapheme_cell_range_spans_wide_grapheme_cells() {
        // "a界b": 界 occupies columns 1..3; both columns 1 and 2 map to it.
        let line = "a界b";
        assert_eq!(
            get_grapheme_cell_range(line, 0),
            Some(GraphemeCellRange { start: 0, end: 1 })
        );
        assert_eq!(
            get_grapheme_cell_range(line, 1),
            Some(GraphemeCellRange { start: 1, end: 3 })
        );
        assert_eq!(
            get_grapheme_cell_range(line, 2),
            Some(GraphemeCellRange { start: 1, end: 3 })
        );
        assert_eq!(
            get_grapheme_cell_range(line, 3),
            Some(GraphemeCellRange { start: 3, end: 4 })
        );
    }

    #[test]
    fn grapheme_cell_range_skips_ansi_sequences() {
        // ANSI styling takes no cells; "ab" occupies columns 0..2.
        let line = "\x1b[31ma\x1b[0mb";
        assert_eq!(
            get_grapheme_cell_range(line, 0),
            Some(GraphemeCellRange { start: 0, end: 1 })
        );
        assert_eq!(
            get_grapheme_cell_range(line, 1),
            Some(GraphemeCellRange { start: 1, end: 2 })
        );
        assert_eq!(get_grapheme_cell_range(line, 2), None);
    }

    #[test]
    fn grapheme_cell_range_returns_none_out_of_bounds() {
        assert_eq!(get_grapheme_cell_range("abc", 3), None);
        assert_eq!(get_grapheme_cell_range("abc", 100), None);
        assert_eq!(get_grapheme_cell_range("", 0), None);
    }

    // ---- stripTerminalSequences (utils.ts:297-312 @ 4181f66) ----

    #[test]
    fn strip_terminal_sequences_returns_plain_text_unchanged() {
        assert_eq!(strip_terminal_sequences("hello world"), "hello world");
        assert_eq!(strip_terminal_sequences(""), "");
    }

    #[test]
    fn strip_terminal_sequences_removes_csi_osc_and_apc_codes() {
        // CSI styling, OSC 8 hyperlink open/close, and an APC cursor marker.
        let line = "\x1b[31mred\x1b[0m \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ \x1b_cursor\x1b\\tail";
        assert_eq!(strip_terminal_sequences(line), "red link tail");
    }

    #[test]
    fn strip_terminal_sequences_preserves_tabs_and_wide_chars() {
        // Unlike `visibleWidth`, tabs are NOT expanded (utils.ts:298-312).
        assert_eq!(strip_terminal_sequences("a\tb"), "a\tb");
        assert_eq!(strip_terminal_sequences("\x1b[1m界\x1b[0m"), "界");
    }

    // ---- getOsc8LinkAtColumn (utils.ts:343-366 @ 4181f66) ----

    #[test]
    fn osc8_link_at_column_returns_the_active_url_inside_a_link() {
        let line = "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\";
        assert_eq!(
            get_osc8_link_at_column(line, 0),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            get_osc8_link_at_column(line, 4),
            Some("https://example.com".to_string())
        );
        // Past the linked text: no active URL.
        assert_eq!(get_osc8_link_at_column(line, 5), None);
    }

    #[test]
    fn osc8_link_at_column_ignores_ansi_and_handles_the_close() {
        let line = "\x1b]8;;https://a.example\x1b\\\x1b[31mab\x1b[0m\x1b]8;;\x1b\\cd";
        // ANSI codes take no cells; columns 0..2 ("ab") stay inside the link.
        assert_eq!(
            get_osc8_link_at_column(line, 0),
            Some("https://a.example".to_string())
        );
        assert_eq!(
            get_osc8_link_at_column(line, 1),
            Some("https://a.example".to_string())
        );
        // After the close, columns 2.. map to no link.
        assert_eq!(get_osc8_link_at_column(line, 2), None);
        assert_eq!(get_osc8_link_at_column(line, 3), None);
    }

    #[test]
    fn osc8_link_at_column_counts_tabs_as_three_cells() {
        // The tab covers columns 0..3, "ab" 3..5, then the link closes.
        let line = "\x1b]8;;https://t.example\x1b\\\tab\x1b]8;;\x1b\\c";
        assert_eq!(
            get_osc8_link_at_column(line, 0),
            Some("https://t.example".to_string())
        );
        assert_eq!(
            get_osc8_link_at_column(line, 2),
            Some("https://t.example".to_string())
        );
        assert_eq!(
            get_osc8_link_at_column(line, 4),
            Some("https://t.example".to_string())
        );
        assert_eq!(get_osc8_link_at_column(line, 5), None);
    }

    #[test]
    fn osc8_link_at_column_spans_wide_graphemes() {
        // "界" occupies columns 1..3 of "a界b", inside an active link.
        let line = "\x1b]8;;https://w.example\x1b\\a界b\x1b]8;;\x1b\\";
        assert_eq!(
            get_osc8_link_at_column(line, 0),
            Some("https://w.example".to_string())
        );
        assert_eq!(
            get_osc8_link_at_column(line, 2),
            Some("https://w.example".to_string())
        );
        assert_eq!(get_osc8_link_at_column(line, 4), None);
    }

    #[test]
    fn osc8_link_at_column_reports_none_without_a_link() {
        assert_eq!(get_osc8_link_at_column("plain", 0), None);
        assert_eq!(get_osc8_link_at_column("", 0), None);
        // Non-OSC-8 sequences do not start a link.
        assert_eq!(get_osc8_link_at_column("\x1b[31mtext\x1b[0m", 0), None);
    }

    // ------------------------------------------------------------------
    // V14-14 D-093 calibration: UAX #29 word segmentation + the isWordLike
    // approximation vs the upstream Intl.Segmenter (utils.ts:17 @ 9841914).
    // Expected segment lists and isWordLike flags are pinned from
    // Node 24 / ICU 78 `new Intl.Segmenter(undefined, { granularity:
    // "word" })` over this corpus; the joiner expansion consumed by
    // `getWordSelection` (tui-alt-screen.ts:1150-1185) agrees row for row.
    // ------------------------------------------------------------------

    #[test]
    fn word_segmentation_and_is_word_like_match_intl_segmenter_corpus() {
        // (input, expected [(segment, isWordLike)])
        let corpus: &[(&str, &[(&str, bool)])] = &[
            (
                "foo/bar-baz",
                &[
                    ("foo", true),
                    ("/", false),
                    ("bar", true),
                    ("-", false),
                    ("baz", true),
                ],
            ),
            (
                "hello world",
                &[("hello", true), (" ", false), ("world", true)],
            ),
            // ExtendNumLet keeps identifiers whole; digits + letters are
            // word-like.
            (
                "a1_b2 snake_case_token",
                &[("a1_b2", true), (" ", false), ("snake_case_token", true)],
            ),
            // Numbers: MidNum keeps decimals whole; leading signs split.
            (
                "3.14 -7",
                &[("3.14", true), (" ", false), ("-", false), ("7", true)],
            ),
            // Punctuation runs are their own non-word segments.
            ("foo,bar", &[("foo", true), (",", false), ("bar", true)]),
            // CJK: each Han character is its own word-like segment (the
            // plain segmenter applies no dictionary at undefined locale).
            ("你好", &[("你", true), ("好", true)]),
            // Emoji are not word-like.
            ("👍 x", &[("👍", false), (" ", false), ("x", true)]),
            // KNOWN D-093 divergence (calibrated against Node 24 / ICU 78):
            // `Intl.Segmenter` keeps Hiragana runs as ONE word-like segment
            // ("かわいい"); plain UAX #29 breaks between every Hiragana
            // character. The word-selection path compensates by merging
            // adjacent all-Hiragana segments (see `merge_hiragana_runs` in
            // `tui_alt_screen.rs`); the raw segmenter output is pinned here
            // per-character to make the delta explicit.
            (
                "かわいい",
                &[("か", true), ("わ", true), ("い", true), ("い", true)],
            ),
            // Katakana runs stay whole in plain UAX #29 already (WB13), like
            // ICU.
            ("レポート", &[("レポート", true)]),
            // Mixed alphanumeric + punctuation: MidNumLet joins inside
            // the token, so "v1.2rc1" is one word-like segment.
            (
                "v1.2rc1 (final)",
                &[
                    ("v1.2rc1", true),
                    (" ", false),
                    ("(", false),
                    ("final", true),
                    (")", false),
                ],
            ),
            // Hiragana kept whole by UAX #29 (letter run without
            // dictionary boundaries at undefined locale) is one segment in
            // ICU; the Rust UAX #29 tables agree on this run.
            ("レポート", &[("レポート", true)]),
        ];

        let segmenter = crate::utils::get_word_segmenter();
        for (input, expected) in corpus {
            let actual: Vec<(&str, bool)> = segmenter
                .segment(input)
                .map(|segment| (segment, segmenter.is_word_like(segment)))
                .collect();
            assert_eq!(&actual, expected, "segmentation mismatch for {input:?}");
        }
    }

    #[test]
    fn is_word_like_approximation_matches_intl_flags() {
        let segmenter = crate::utils::get_word_segmenter();
        // Word-like: letters, digits, mixed with ExtendNumLet.
        for segment in ["a", "Z9", "件", "a_1", "über"] {
            assert!(segmenter.is_word_like(segment), "{segment:?}");
        }
        // Not word-like: punctuation, whitespace, emoji, symbols.
        for segment in ["", "/", "-", ",", " ", "。", "👍", "→", "()"] {
            assert!(!segmenter.is_word_like(segment), "{segment:?}");
        }
    }

    /// The pre-optimization `breakLongWord` (utils.ts:821-885), kept verbatim as the
    /// oracle of `wrap_single_line_matches_the_reference_implementation`: it collects
    /// one segment per grapheme before processing them.
    #[allow(dead_code)]
    fn break_long_word_reference(
        word: &str,
        width: usize,
        tracker: &mut AnsiCodeTracker,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut current_line = tracker.get_active_codes();
        let mut current_width = 0usize;

        // First, separate ANSI codes from visible content
        // We need to handle ANSI codes specially since they're not graphemes
        let mut i = 0;
        let mut segments: Vec<ReferenceWordSegment> = Vec::new();

        while i < word.len() {
            if let Some(ansi_result) = extract_ansi_code(word, i) {
                segments.push(ReferenceWordSegment::Ansi(ansi_result.code));
                i += ansi_result.length;
            } else {
                // Find the next ANSI code or end of string
                let mut end = i;
                while end < word.len() && extract_ansi_code(word, end).is_none() {
                    end += 1;
                }
                // Segment this non-ANSI portion into graphemes
                for seg in word[i..end].graphemes(true) {
                    segments.push(ReferenceWordSegment::Grapheme(seg));
                }
                i = end;
            }
        }

        // Now process segments
        for seg in segments {
            match seg {
                ReferenceWordSegment::Ansi(value) => {
                    current_line.push_str(value);
                    tracker.process(value);
                    continue;
                }
                ReferenceWordSegment::Grapheme(grapheme) => {
                    let grapheme_width = visible_width(grapheme);

                    if current_width + grapheme_width > width {
                        // Add specific reset for underline only (preserves background)
                        let line_end_reset = tracker.get_line_end_reset();
                        if !line_end_reset.is_empty() {
                            current_line.push_str(&line_end_reset);
                        }
                        lines.push(std::mem::take(&mut current_line));
                        current_line = tracker.get_active_codes();
                        current_width = 0;
                    }

                    current_line.push_str(grapheme);
                    current_width += grapheme_width;
                }
            }
        }

        if !current_line.is_empty() {
            // No reset at end of final segment - caller handles continuation
            lines.push(current_line);
        }

        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }
    #[derive(Clone, Copy)]
    enum ReferenceWordSegment<'a> {
        Ansi(&'a str),
        Grapheme(&'a str),
    }

    /// The pre-optimization `splitIntoTokensWithAnsi`, kept verbatim as the oracle of
    /// `wrap_single_line_matches_the_reference_implementation` (one `extract_ansi_code`
    /// call per byte).
    #[allow(dead_code)]
    fn split_into_tokens_with_ansi_reference(text: &str) -> Vec<String> {
        let mut tokens: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut pending_ansi = String::new(); // ANSI codes waiting to be attached to next visible content
        let mut current_kind: Option<SegmentKind> = None;
        let mut i = 0;

        while i < text.len() {
            if let Some(ansi_result) = extract_ansi_code(text, i) {
                // Hold ANSI codes separately - they'll be attached to the next visible char
                pending_ansi.push_str(ansi_result.code);
                i += ansi_result.length;
                continue;
            }

            let mut end = i;
            while end < text.len() && extract_ansi_code(text, end).is_none() {
                end += 1;
            }

            for segment in text[i..end].graphemes(true) {
                let segment_is_space = segment == " ";
                if !segment_is_space && cjk_break_regex(segment) {
                    flush_current(&mut current, &mut current_kind, &mut tokens);
                    let token = pending_ansi.clone() + segment;
                    pending_ansi.clear();
                    tokens.push(token);
                    continue;
                }

                let segment_kind = if segment_is_space {
                    SegmentKind::Space
                } else {
                    SegmentKind::Word
                };
                if !current.is_empty() && current_kind != Some(segment_kind) {
                    flush_current(&mut current, &mut current_kind, &mut tokens);
                }

                // Attach any pending ANSI codes to this visible character
                if !pending_ansi.is_empty() {
                    current.push_str(&pending_ansi);
                    pending_ansi.clear();
                }

                current_kind = Some(segment_kind);
                current.push_str(segment);
            }

            i = end;
        }

        // Handle any remaining pending ANSI codes (attach to last token)
        if !pending_ansi.is_empty() {
            if !current.is_empty() {
                current.push_str(&pending_ansi);
            } else if let Some(last) = tokens.last_mut() {
                last.push_str(&pending_ansi);
            } else {
                current = pending_ansi;
            }
        }

        if !current.is_empty() {
            tokens.push(current);
        }

        tokens
    }

    /// `wrapSingleLine` over the reference helpers.
    #[allow(dead_code)]
    fn wrap_single_line_reference(line: &str, width: usize) -> Vec<String> {
        if line.is_empty() {
            return vec![String::new()];
        }

        let visible_length = visible_width(line);
        if visible_length <= width {
            return vec![line.to_string()];
        }

        let mut wrapped: Vec<String> = Vec::new();
        let mut tracker = AnsiCodeTracker::default();
        let tokens = split_into_tokens_with_ansi_reference(line);

        let mut current_line = String::new();
        let mut current_visible_length = 0usize;

        for token in tokens {
            let token_visible_length = visible_width(&token);
            let is_whitespace = is_all_js_whitespace(&token);

            // Token itself is too long - break it character by character
            if token_visible_length > width && !is_whitespace {
                if !current_line.is_empty() {
                    // Add specific reset for underline only (preserves background)
                    let line_end_reset = tracker.get_line_end_reset();
                    if !line_end_reset.is_empty() {
                        current_line.push_str(&line_end_reset);
                    }
                    wrapped.push(std::mem::take(&mut current_line));
                    // (upstream also assigns currentVisibleLength = 0 here; the
                    // value is overwritten below before being read, so it is dropped)
                }

                // Break long token - breakLongWord handles its own resets
                let broken = break_long_word_reference(&token, width, &mut tracker);
                for broken_line in &broken[..broken.len() - 1] {
                    wrapped.push(broken_line.clone());
                }
                current_line = broken.last().cloned().unwrap_or_default();
                current_visible_length = visible_width(&current_line);
                continue;
            }

            // Check if adding this token would exceed width
            let total_needed = current_visible_length + token_visible_length;

            if total_needed > width && current_visible_length > 0 {
                // Trim trailing whitespace, then add underline reset (not full
                // reset, to preserve background)
                let mut line_to_wrap = trim_end_js(&current_line).to_string();
                let line_end_reset = tracker.get_line_end_reset();
                if !line_end_reset.is_empty() {
                    line_to_wrap.push_str(&line_end_reset);
                }
                wrapped.push(line_to_wrap);
                if is_whitespace {
                    // Don't start new line with whitespace
                    current_line = tracker.get_active_codes();
                    current_visible_length = 0;
                } else {
                    current_line = tracker.get_active_codes() + &token;
                    current_visible_length = token_visible_length;
                }
            } else {
                // Add to current line
                current_line.push_str(&token);
                current_visible_length += token_visible_length;
            }

            update_tracker_from_text(&token, &mut tracker);
        }

        if !current_line.is_empty() {
            // No reset at end of final line - let caller handle it
            wrapped.push(current_line);
        }

        // Trailing whitespace can cause lines to exceed the requested width
        if wrapped.is_empty() {
            wrapped.push(String::new());
        }
        wrapped
            .into_iter()
            .map(|line| trim_end_js(&line).to_string())
            .collect()
    }

    /// The single-pass `wrapSingleLine` (byte search for the next ANSI code,
    /// no per-grapheme segment vector) produces the same lines as the
    /// pre-optimization implementation on random ANSI/CJK/emoji/tab text at
    /// every width, including long single-word lines with codes in the middle.
    #[test]
    fn wrap_single_line_matches_the_reference_implementation() {
        let pieces: [&str; 25] = [
            "a",
            "bc",
            "word",
            "longerword",
            " ",
            "  ",
            "   ",
            "\t",
            "é",
            "e\u{301}",
            "中",
            "日本語",
            "한국어",
            "ｶ",
            "Ａ",
            "👍",
            "👍🏽",
            "🇯🇵",
            "\u{200b}",
            "。",
            "\x1b[31m",
            "\x1b[1;4m",
            "\x1b[0m",
            "\x1b[38;2;1;2;3m",
            "\x1b[31",
        ];
        let hyperlinks: [&str; 5] = [
            "\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07",
            "\x1b_apc\x07",
            "\x1b[?25l",
            "\x1b[K",
            "\x07",
        ];
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let widths = [1usize, 2, 3, 5, 8, 13, 21, 40, 80];
        for case in 0..6000 {
            let count = 1 + (next() % 28) as usize;
            let mut text = String::new();
            for _ in 0..count {
                let pool: &[&str] = if next() % 4 == 0 {
                    &hyperlinks
                } else {
                    &pieces
                };
                text.push_str(pool[(next() % pool.len() as u64) as usize]);
            }
            for &width in &widths {
                assert_eq!(
                    wrap_single_line(&text, width),
                    wrap_single_line_reference(&text, width),
                    "case {case} width {width} text {text:?}"
                );
            }
        }
        // The shape that used to allocate one segment per grapheme.
        for injected in [
            "",
            "\x1b[31m",
            "\x1b[31",
            "\x1b]8;;https://example.invalid\x07",
            "\x1b[0m\t\x1b[1m中\x1b[4m",
        ] {
            let text = format!("{}{injected}{}", "x".repeat(20_000), "y".repeat(20_000));
            for &width in &widths[..7] {
                assert_eq!(
                    wrap_single_line(&text, width),
                    wrap_single_line_reference(&text, width),
                    "long line width {width} injected {injected:?}"
                );
            }
        }
    }

    /// Random append sequences: the resumable wrap (resume whenever the
    /// state accepts the append, full wrap otherwise) yields the same lines
    /// as `wrap_text_with_ansi` on the whole text at every step, for text
    /// with words, spaces, CJK, emoji clusters, combining marks, codes,
    /// newlines and long single words at every width.
    #[test]
    fn resumed_wrap_matches_the_full_wrap() {
        let pieces: [&str; 38] = [
            "a",
            "bc",
            "word",
            "longerword",
            " ",
            "  ",
            "   ",
            "\n",
            "\n\n",
            " \n",
            "é",
            "e\u{301}",
            "中",
            "日本語",
            "ｶ",
            "Ａ",
            "👍",
            "👍🏽",
            "🇯🇵",
            "\u{200d}👍",
            "\u{fe0f}",
            "。",
            "\x1b[31m",
            "\x1b[1;4m",
            "\x1b[0m",
            "\x1b[38;2;1;2;3m",
            "\x1b[31",
            "\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07",
            "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "                                  ",
            // Appends that complete a code, control characters and clusters
            // whose segmentation depends on their neighbours (the shapes the
            // resumable wrap must refuse or re-read).
            "\u{7}",
            "\u{0}",
            "\x1b[24m",
            "\x1b]8;;https://example.invalid\x1b\\link\x1b]8;;\x1b\\",
            "👨‍👩‍👧‍👦",
            "🏳️‍🌈",
            "a中b",
            "。、",
        ];
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let widths = [0usize, 1, 2, 3, 5, 8, 13, 21, 40, 80];
        for case in 0..12_000 {
            let width = widths[(next() as usize) % widths.len()];
            let steps = 1 + (next() % 12) as usize;
            let mut text = String::new();
            let wrap_state = TextWrapState::default();
            let mut resumes = 0usize;
            let mut fulls = 0usize;
            for _ in 0..steps {
                let pool: &[&str] = if next() % 3 == 0 {
                    &pieces[21..29]
                } else {
                    &pieces
                };
                let piece = pool[(next() % pool.len() as u64) as usize];
                text.push_str(piece);
                let expected = wrap_text_with_ansi(&text, width);
                let wrapped = wrap_state.wrap(&text, width);
                assert!(
                    wrapped.lines == expected,
                    "case {case} width {width} resumed {} text {text:?}\n  expected {expected:?}\n  actual   {:?}",
                    wrapped.resumed,
                    wrapped.lines
                );
                if wrapped.resumed {
                    resumes += 1;
                } else {
                    fulls += 1;
                }
                assert!(wrapped.rewrapped_lines <= expected.len() as u64);
            }
            let _ = (resumes, fulls);
            // A different width is a full wrap that still matches; so is a
            // rewrite, and so is a shortened text that still covers the pause
            // point (a strict prefix of the old text is not an append).
            let other = widths[(next() as usize) % widths.len()];
            assert_eq!(
                wrap_state.wrap(&text, other).lines,
                wrap_text_with_ansi(&text, other),
                "case {case} width {other} text {text:?}"
            );
            for drops in [1usize, 2, text.len() / 2] {
                let mut shortened = text.clone();
                for _ in 0..drops.min(text.len().saturating_sub(1)) {
                    shortened.pop();
                }
                if shortened.len() == text.len() {
                    continue;
                }
                // Each shortened text starts from a state that describes the
                // full text (a fresh state seeded at the same width).
                let fresh = TextWrapState::default();
                fresh.wrap(&text, width);
                let wrapped = fresh.wrap(&shortened, width);
                // (`TextWrapState::wrap` already takes the whole-text path
                // for any CR payload; this corpus has no CR, so the guard
                // only spells out `can_resume`'s normalization contract: a
                // CR-normalized text of equal length is not a shortening.)
                if !shortened.contains('\r') {
                    assert!(
                        !wrapped.resumed,
                        "a shortened prefix must not resume: text {text:?} shortened {shortened:?} width {width}"
                    );
                }
                assert_eq!(
                    wrapped.lines,
                    wrap_text_with_ansi(&shortened, width),
                    "case {case} shortened {shortened:?}"
                );
            }
        }
    }

    /// The `long-arguments` shape: one word that grows by appends resumes
    /// every step, re-wraps only the open line, and matches the full wrap.
    #[test]
    fn growing_single_word_resumes_every_step() {
        let width = 80usize;
        let wrap_state = TextWrapState::default();
        let mut text = String::new();
        let mut resumed_steps = 0usize;
        for step in 0..200 {
            text.push_str(&"x".repeat(257));
            let expected = wrap_text_with_ansi(&text, width);
            let wrapped = wrap_state.wrap(&text, width);
            assert_eq!(wrapped.lines, expected, "step {step}");
            if step > 0 {
                assert!(wrapped.resumed, "step {step} resumes");
                // The open line plus the lines the 257 appended bytes
                // completed (about three): never proportional to the text.
                assert!(
                    wrapped.rewrapped_lines <= 257 / width as u64 + 2,
                    "step {step}: {}",
                    wrapped.rewrapped_lines
                );
                resumed_steps += 1;
            }
        }
        assert_eq!(resumed_steps, 199);
        assert_eq!(
            wrap_state.wrap(&format!("{text}\nnext"), width).lines,
            wrap_text_with_ansi(&format!("{text}\nnext"), width)
        );
        // A non-append rewrite restarts the state.
        let rewritten = format!("y{}", &text[1..]);
        assert!(!wrap_state.wrap(&rewritten, width).resumed);
        assert_eq!(
            wrap_state.wrap(&rewritten, width).lines,
            wrap_text_with_ansi(&rewritten, width)
        );
        // A combining mark that merges with the last grapheme falls back.
        let merged = format!("{rewritten}\u{301}");
        assert!(!wrap_state.wrap(&merged, width).resumed);
        assert_eq!(
            wrap_state.wrap(&merged, width).lines,
            wrap_text_with_ansi(&merged, width)
        );
    }

    /// The reported panic (`start byte index N is not a char boundary`, on
    /// the `rpi-tui-driver` thread): a streaming preview rewrites its tail
    /// (a counter line, a re-highlighted open line, a partial `args` value),
    /// and the old text's length is then not a char boundary of the new text.
    /// A rewritten tail is not an extension, so it takes the whole-text wrap.
    #[test]
    fn rewritten_tail_with_a_multibyte_character_does_not_panic() {
        let width = 10usize;
        let state = TextWrapState::default();
        // A long word pauses after its last visible grapheme, before the
        // trailing codes: length 18, pause point 14.
        let text = format!("{}\x1b[0m", "a".repeat(14));
        let _ = state.wrap(&text, width);
        // The rewritten tail puts byte 18 inside a three-byte character.
        let rewritten = format!("{}件件件件件", "a".repeat(14));
        let wrapped = state.wrap(&rewritten, width);
        assert!(
            !wrapped.resumed,
            "a rewritten tail must not resume from the old state"
        );
        assert_eq!(wrapped.lines, wrap_text_with_ansi(&rewritten, width));
    }

    /// A pure append whose first character merges with the last grapheme of
    /// the old text is a rewrite of that grapheme: whole-text wrap.
    #[test]
    fn appended_merging_character_falls_back() {
        let width = 10usize;
        let state = TextWrapState::default();
        let text = "a".repeat(14);
        let _ = state.wrap(&text, width);
        for appended in ["\u{301}", "\u{200d}👍", "\u{fe0f}"] {
            let extended = format!("{text}{appended}");
            let wrapped = state.wrap(&extended, width);
            assert!(
                !wrapped.resumed,
                "a merging character must not resume: {appended:?}"
            );
            assert_eq!(wrapped.lines, wrap_text_with_ansi(&extended, width));
        }
    }

    /// Random rewrites of the tail: the wrap always equals the whole-text
    /// wrap, whether the tail was re-read by a resume or the whole text was
    /// wrapped again — the state may not index the new text with an offset it
    /// took from the old one (the char-boundary panic, KI-25) and a rewritten
    /// tail must not change the lines before the pause point. Streaming
    /// previews rewrite their tail on every frame (the closing codes move to
    /// the new end), so the corpus must exercise resumed rewrites.
    #[test]
    fn rewritten_tails_match_the_full_wrap() {
        let pieces: [&str; 16] = [
            "a",
            "bc",
            "word",
            " ",
            "\n",
            "中",
            "日本語",
            "ｶ",
            "👍",
            "🇯🇵",
            "\u{301}",
            "\x1b[31m",
            "\x1b[0m",
            "xxxxxxxxxxxxxxxxxxxx",
            "。",
            "\u{200d}",
        ];
        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let widths = [1usize, 2, 3, 5, 8, 13, 21];
        let mut rewrites = 0usize;
        let mut rewritten_resumes = 0usize;
        for case in 0..4_000 {
            let width = widths[(next() as usize) % widths.len()];
            let mut base = String::new();
            for _ in 0..1 + next() % 8 {
                base.push_str(pieces[(next() % pieces.len() as u64) as usize]);
            }
            let wrap_state = TextWrapState::default();
            let _ = wrap_state.wrap(&base, width);
            let mut text = base;
            let mut history: Vec<String> = vec![format!("seed {text:?}")];
            for _ in 0..1 + next() % 6 {
                // Rewrite the tail from a random char boundary.
                let boundaries: Vec<usize> = text
                    .char_indices()
                    .map(|(index, _)| index)
                    .chain(std::iter::once(text.len()))
                    .collect();
                let cut = boundaries[(next() % boundaries.len() as u64) as usize];
                let mut rewritten = text[..cut].to_owned();
                for _ in 0..next() % 5 {
                    rewritten.push_str(pieces[(next() % pieces.len() as u64) as usize]);
                }
                let wrapped = wrap_state.wrap(&rewritten, width);
                assert_eq!(
                    wrapped.lines,
                    wrap_text_with_ansi(&rewritten, width),
                    "case {case} width {width} previous {text:?} rewritten {rewritten:?} resumed {} history {history:?}",
                    wrapped.resumed
                );
                history.push(format!("{} {rewritten:?}", wrapped.resumed));
                if !rewritten.starts_with(text.as_str()) {
                    rewrites += 1;
                    if wrapped.resumed {
                        rewritten_resumes += 1;
                    }
                }
                text = rewritten;
            }
        }
        assert!(rewrites > 0, "the corpus must exercise rewrites");
        assert!(
            rewritten_resumes > 0,
            "the corpus must exercise a resumed rewrite of the tail"
        );
    }

    /// The escape guard of [`TextWrapResume::can_resume`]: an ESC that does
    /// not start a complete, self-delimiting code — including a malformed CSI
    /// that swallows the next sequence's ESC — refuses the resume, because an
    /// append can change how the bytes the state already read are parsed.
    #[test]
    fn incomplete_escape_detection() {
        for complete in [
            "\x1b[31m",
            "\x1b[1;4m",
            "\x1b]8;;https://example.invalid\x07",
            "a\x1b[0mb",
            "",
        ] {
            assert!(!has_incomplete_escape(complete), "{complete:?}");
        }
        for incomplete in [
            "\x1b",
            "\x1b[",
            "\x1b[31",
            "\x1b]8;;https://example.invalid",
            // A CSI whose scan runs across the next code's ESC: a BEL that
            // later completes the OSC 8 link would re-parse the bytes before
            // it (the reported shape of KI-25).
            "\x1b[24\u{301}\n\n日本語\x1b]8;;https://example.inv\u{fe0f}",
            // ST-terminated codes contain an ESC and are refused as well.
            "\x1b]8;;https://example.invalid\x1b\\",
        ] {
            assert!(has_incomplete_escape(incomplete), "{incomplete:?}");
        }
    }

    /// The pre-V110-07 `sliceWithWidth` (per-byte ANSI scan + one
    /// `graphemes(true)` pass): the reference for the ASCII fast path.
    fn slice_with_width_reference(
        line: &str,
        start_col: usize,
        length: usize,
        strict: bool,
    ) -> (String, usize) {
        if length == 0 {
            return (String::new(), 0);
        }
        let end_col = start_col + length;
        let mut result = String::new();
        let mut result_width = 0usize;
        let mut current_col = 0usize;
        let mut i = 0;
        let mut pending_ansi = String::new();

        while i < line.len() {
            if let Some(ansi) = extract_ansi_code(line, i) {
                if current_col >= start_col && current_col < end_col {
                    result.push_str(&pending_ansi);
                    result.push_str(ansi.code);
                    pending_ansi.clear();
                } else if current_col < start_col {
                    pending_ansi.push_str(ansi.code);
                }
                i += ansi.length;
                continue;
            }

            let mut text_end = i;
            while text_end < line.len() && extract_ansi_code(line, text_end).is_none() {
                text_end += 1;
            }

            for segment in line[i..text_end].graphemes(true) {
                let w = grapheme_width(segment);
                let in_range = current_col >= start_col && current_col < end_col;
                let fits = !strict || current_col + w <= end_col;
                if in_range && fits {
                    if !pending_ansi.is_empty() {
                        result.push_str(&pending_ansi);
                        pending_ansi.clear();
                    }
                    result.push_str(segment);
                    result_width += w;
                }
                current_col += w;
                if current_col >= end_col {
                    break;
                }
            }
            i = text_end;
            if current_col >= end_col {
                break;
            }
        }
        (result, result_width)
    }

    /// The pre-V110-07 `extractSegments`.
    #[allow(clippy::too_many_arguments)]
    fn extract_segments_reference(
        line: &str,
        before_end: usize,
        after_start: usize,
        after_len: usize,
        strict_after: bool,
    ) -> Segments {
        let mut before = String::new();
        let mut before_width = 0usize;
        let mut after = String::new();
        let mut after_width = 0usize;
        let mut current_col = 0usize;
        let mut i = 0;
        let mut pending_ansi_before = String::new();
        let mut after_started = false;
        let after_end = after_start + after_len;
        let mut style_tracker = AnsiCodeTracker::default();

        while i < line.len() {
            if let Some(ansi) = extract_ansi_code(line, i) {
                style_tracker.process(ansi.code);
                if current_col < before_end {
                    pending_ansi_before.push_str(ansi.code);
                } else if current_col >= after_start && current_col < after_end && after_started {
                    after.push_str(ansi.code);
                }
                i += ansi.length;
                continue;
            }

            let mut text_end = i;
            while text_end < line.len() && extract_ansi_code(line, text_end).is_none() {
                text_end += 1;
            }

            for segment in line[i..text_end].graphemes(true) {
                let w = grapheme_width(segment);

                if current_col < before_end && current_col + w <= before_end {
                    if !pending_ansi_before.is_empty() {
                        before.push_str(&pending_ansi_before);
                        pending_ansi_before.clear();
                    }
                    before.push_str(segment);
                    before_width += w;
                } else if current_col >= after_start && current_col < after_end {
                    let fits = !strict_after || current_col + w <= after_end;
                    if fits {
                        if !after_started {
                            after.push_str(&style_tracker.get_active_codes());
                            after_started = true;
                        }
                        after.push_str(segment);
                        after_width += w;
                    }
                }

                current_col += w;
                let done_at = if after_len == 0 {
                    before_end
                } else {
                    after_end
                };
                if current_col >= done_at {
                    break;
                }
            }
            i = text_end;
            let done_at = if after_len == 0 {
                before_end
            } else {
                after_end
            };
            if current_col >= done_at {
                break;
            }
        }

        Segments {
            before,
            before_width,
            after,
            after_width,
        }
    }

    /// The pre-V110-07 `getGraphemeCellRange`.
    fn get_grapheme_cell_range_reference(line: &str, column: usize) -> Option<GraphemeCellRange> {
        let mut current_col = 0usize;
        let mut i = 0;
        while i < line.len() {
            if let Some(ansi) = extract_ansi_code(line, i) {
                i += ansi.length;
                continue;
            }
            let mut text_end = i;
            while text_end < line.len() && extract_ansi_code(line, text_end).is_none() {
                text_end += 1;
            }
            for segment in line[i..text_end].graphemes(true) {
                let width = grapheme_width(segment);
                if width > 0 && column >= current_col && column < current_col + width {
                    return Some(GraphemeCellRange {
                        start: current_col,
                        end: current_col + width,
                    });
                }
                current_col += width;
            }
            i = text_end;
        }
        None
    }

    fn random_piece_text(cases: usize, seed: u64) -> Vec<String> {
        let pieces: [&str; 25] = [
            "a",
            "bc",
            "word",
            "longerword",
            " ",
            "  ",
            "   ",
            "\t",
            "é",
            "e\u{301}",
            "中",
            "日本語",
            "한국어",
            "ｶ",
            "Ａ",
            "👍",
            "👍🏽",
            "🇯🇵",
            "\u{200b}",
            "。",
            "\x1b[31m",
            "\x1b[1;4m",
            "\x1b[0m",
            "\x1b[38;2;1;2;3m",
            "\x1b[31",
        ];
        let hyperlinks: [&str; 5] = [
            "\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07",
            "\x1b_apc\x07",
            "\x1b[?25l",
            "\x1b[K",
            "\x07",
        ];
        let mut state = seed;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        (0..cases)
            .map(|_| {
                let count = 1 + (next() % 28) as usize;
                let mut text = String::new();
                for _ in 0..count {
                    let pool: &[&str] = if next() % 4 == 0 {
                        &hyperlinks
                    } else {
                        &pieces
                    };
                    text.push_str(pool[(next() % pool.len() as u64) as usize]);
                }
                text
            })
            .collect()
    }

    /// Every printable ASCII byte is its own single-cell grapheme, the
    /// property the [`run_graphemes`] fast path relies on.
    #[test]
    fn printable_ascii_bytes_are_single_cell_graphemes() {
        for byte in 0x20u8..=0x7e {
            let text = (byte as char).to_string();
            assert_eq!(grapheme_width(&text), 1, "U+{byte:04X}");
            let mut segmented = text.graphemes(true);
            assert_eq!(segmented.next(), Some(text.as_str()), "U+{byte:04X}");
            assert_eq!(segmented.next(), None, "U+{byte:04X}");
        }
        for byte in 0x20u8..=0x7e {
            for tail in [
                "\u{301}",
                "\u{200d}👍",
                "\u{fe0f}",
                "中",
                "\u{0e33}",
                "🇯",
                "\u{0600}",
            ] {
                let text = format!("{}{tail}", byte as char);
                let mut split = text.graphemes(true);
                let first = split.next().expect("a grapheme");
                // Either the ASCII byte stands alone or the joiner merged with
                // it; the fast path must never split a merged cluster.
                let first_byte_alone = first.len() == 1;
                let mut fast = run_graphemes(&text);
                let (got, width) = fast.next().expect("a grapheme");
                if first_byte_alone {
                    assert_eq!(got, first, "U+{byte:04X} + {tail:?}");
                    assert_eq!(width, 1);
                } else {
                    assert_eq!(got, first, "U+{byte:04X} + {tail:?} merged");
                    assert_eq!(width, grapheme_width(first));
                }
                let expected: Vec<(&str, usize)> = text
                    .graphemes(true)
                    .map(|g| (g, grapheme_width(g)))
                    .collect();
                let actual: Vec<(&str, usize)> = run_graphemes(&text).collect();
                assert_eq!(actual, expected, "U+{byte:04X} + {tail:?}");
            }
        }
    }

    /// The ASCII fast path of the three column-slicing passes produces the
    /// same bytes, widths and cell ranges as the pre-V110-07 implementations
    /// on random ANSI/CJK/emoji/tab text for every column range.
    #[test]
    fn column_slicing_matches_the_reference_implementations() {
        for (case, text) in random_piece_text(6000, 0x9e37_79b9_7f4a_7c15)
            .into_iter()
            .enumerate()
        {
            let visible = visible_width(&text);
            for &start in &[
                0usize,
                1,
                2,
                3,
                5,
                8,
                13,
                visible / 2,
                visible.saturating_sub(1),
                visible,
            ] {
                for &length in &[0usize, 1, 2, 3, 5, 8, 13, 21, visible + 3] {
                    for &strict in &[true, false] {
                        assert_eq!(
                            slice_with_width(&text, start, length, strict),
                            slice_with_width_reference(&text, start, length, strict),
                            "case {case} text {text:?} start {start} len {length} strict {strict}"
                        );
                    }
                }
                for &after_len in &[0usize, 1, 3, 8, visible + 2] {
                    for &strict in &[true, false] {
                        assert_eq!(
                            extract_segments(&text, start, start + 2, after_len, strict),
                            extract_segments_reference(&text, start, start + 2, after_len, strict),
                            "case {case} text {text:?} before {start} after {after_len} strict {strict}"
                        );
                    }
                }
                assert_eq!(
                    get_grapheme_cell_range(&text, start),
                    get_grapheme_cell_range_reference(&text, start),
                    "case {case} text {text:?} column {start}"
                );
            }
        }
        // The shapes the scrollbar paints every visible row of: styled
        // ASCII lines padded to the width, with the cut at the last column.
        for width in [20usize, 40, 80, 200] {
            let styled = format!("{}{}", "\x1b[38;2;1;2;3mfn main() {}", "x".repeat(width));
            for line in [
                format!(
                    "{styled}{}",
                    " ".repeat(width.saturating_sub(visible_width(&styled)))
                ),
                format!(
                    "\x1b[33m{styled}{}",
                    " ".repeat(width.saturating_sub(visible_width(&styled)))
                ),
                format!("\x1b[31m中\u{301}{}", " ".repeat(width - 2)),
            ] {
                for column in 0..width + 2 {
                    assert_eq!(
                        get_grapheme_cell_range(&line, column),
                        get_grapheme_cell_range_reference(&line, column),
                        "width {width} column {column} line {line:?}"
                    );
                    for &(start, length) in &[(0, column), (column, 1), (column + 1, width)] {
                        assert_eq!(
                            slice_with_width(&line, start, length, true),
                            slice_with_width_reference(&line, start, length, true),
                            "width {width} start {start} len {length} line {line:?}"
                        );
                    }
                    assert_eq!(
                        extract_segments(
                            &line,
                            column,
                            column + 1,
                            width.saturating_sub(column + 1),
                            true
                        ),
                        extract_segments_reference(
                            &line,
                            column,
                            column + 1,
                            width.saturating_sub(column + 1),
                            true
                        ),
                        "width {width} column {column} line {line:?}"
                    );
                }
            }
        }
    }

    /// `next_ansi_start` skips escape bytes that do not start a recognized code,
    /// like the byte-by-byte scan it replaced.
    #[test]
    fn next_ansi_start_skips_unrecognized_escape_bytes() {
        // ESC plus an unsupported introducer and an unterminated CSI are plain
        // bytes of the surrounding run; the first recognized code wins.
        let text = "ab\x1bZc\x1b[31";
        assert_eq!(next_ansi_start(text, 0), text.len());
        assert_eq!(next_ansi_start("ab\x1bZc\x1b[1md", 0), "ab\x1bZc".len());
        assert_eq!(next_ansi_start(text, text.len()), text.len());
        assert_eq!(next_ansi_start("plain", 2), 5);
        assert_eq!(next_ansi_start("\x1b]8;;u\x07", 0), 0);
        assert_eq!(next_ansi_start("x\x1b[31\x1b[1my", 0), 1);
    }
}
