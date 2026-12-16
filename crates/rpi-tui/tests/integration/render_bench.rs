//! V15-13 FR-Bench (rpi#53): render-efficiency benchmark harness.
//!
//! Reproduces the issue #53 measurement scenarios so the O(lines²) fix
//! cannot silently regress. These are `#[ignore]`d benchmarks, not
//! assertions on wall time (CI machines vary); run with:
//!
//! ```text
//! cargo test -p rpi-tui --test render_bench --release -- --ignored --nocapture
//! ```
//!
//! Scenarios (issue #53, 100-col width, CJK content):
//! - `fresh_render_lines_scaling`: fresh `Markdown::render` (per-delta
//!   cache-miss shape) on 3500 short lines vs 35 long lines of the same
//!   volume — the quadratic factor must track source line count, and after
//!   V15-13 L1 the short-line case must be in the same ballpark as the
//!   long-line case (linear in lines).
//! - `fresh_render_size_scaling`: 10/50/100/200 KB accumulated CJK
//!   documents — per-size fresh render for the folded-delta cost table.

use std::sync::Arc;
use std::time::Instant;

use rpi_tui::components::markdown::{Markdown, MarkdownTheme};
use rpi_tui::tui::Component;

/// CJK line filler ("行{i} " + CJK padding) — worst-case short-line thinking
/// content per issue #53.
fn cjk_doc(lines: usize, chars_per_line: usize) -> String {
    let mut text = String::new();
    for i in 0..lines {
        let mut line = format!("行{i} ");
        while line.chars().count() < chars_per_line {
            line.push('中');
        }
        text.push_str(&line);
        text.push('\n');
    }
    text
}

fn fresh_render(text: &str) -> (std::time::Duration, usize) {
    let markdown = Markdown::new(
        text.to_string(),
        1,
        0,
        Arc::new(MarkdownTheme::identity()),
        None,
        None,
    );
    let start = Instant::now();
    let lines = markdown.render(100);
    (start.elapsed(), lines.len())
}

#[test]
#[ignore = "V15-13 FR-Bench: run explicitly with --release --ignored --nocapture"]
fn fresh_render_lines_scaling() {
    // Issue #53 variable isolation: 3500 short lines (~94 KB at 12 CJK
    // chars/line) vs 35 long lines (~4.8 MB, same identity theme). Before
    // L1: ~127 ms vs ~200 ms (line-count quadratic). After L1 both must be
    // line-linear.
    let (short, short_out) = {
        let doc = cjk_doc(3500, 12);
        let (elapsed, out) = fresh_render(&doc);
        println!(
            "fresh Markdown::render 3500 short lines (~{} KB): {:?} ({} out)",
            doc.len() / 1024,
            elapsed,
            out
        );
        (elapsed, out)
    };
    let (long, long_out) = {
        // ~5.1 MB total (issue #53: 35 lines x ~146 KB) — CJK chars are
        // 3 bytes, so ~48_600 chars/line.
        let doc = cjk_doc(35, 48_600);
        let (elapsed, out) = fresh_render(&doc);
        println!(
            "fresh Markdown::render 35 long lines (~{}.{} MB): {:?} ({} out)",
            doc.len() / 1024 / 1024,
            (doc.len() / 1024 % 1024) * 10 / 1024,
            elapsed,
            out
        );
        (elapsed, out)
    };
    // Line-linear sanity: the 3500-line case must not be slower than the
    // 5.1 MB case (it renders ~3% of the bytes). Soft assertion — the
    // printed table above is the recorded evidence.
    assert!(
        short <= long,
        "short-line case ({short:?}) must not exceed the 5.1 MB case ({long:?}); \
         {short_out}/{long_out} output lines"
    );
}

#[test]
#[ignore = "V15-13 FR-Bench: run explicitly with --release --ignored --nocapture"]
fn fresh_render_size_scaling() {
    // Issue #53 table: 10/50/100/200 KB accumulated CJK thinking, measured
    // at byte-exact checkpoints (line byte length varies with the line
    // number's digit count, so the document grows line by line until each
    // target size is reached — printed sizes are actual bytes).
    let mut doc = String::new();
    let mut line_no = 0usize;
    let targets_kb = [10usize, 50, 100, 200];
    let mut next = 0usize;
    loop {
        let mut line = format!("行{line_no} ");
        while line.chars().count() < 12 {
            line.push('中');
        }
        doc.push_str(&line);
        doc.push('\n');
        line_no += 1;
        if next < targets_kb.len() && doc.len() >= targets_kb[next] * 1024 {
            let (elapsed, out) = fresh_render(&doc);
            println!(
                "fresh Markdown::render ~{} KB ({} lines): {:?} ({} out)",
                doc.len() / 1024,
                line_no,
                elapsed,
                out
            );
            next += 1;
        }
        if next >= targets_kb.len() {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// V111-05 R2-C01 microbenchmarks: non-ASCII width and standalone graphemes.
// Run with:
//   cargo test -p rpi-tui --test integration render_bench --release -- --ignored --nocapture
// ---------------------------------------------------------------------------

use rpi_tui::utils::{extract_segments, visible_width, wrap_text_with_ansi};
use unicode_segmentation::UnicodeSegmentation;

#[test]
#[ignore = "V111-05 R2-C01 microbench: run explicitly with --release --ignored --nocapture"]
fn v111_box_drawing_width_bench() {
    // Distinct framed rows exceed the 512-entry whole-line width cache.
    let lines: Vec<String> = (0..2000)
        .map(|i| format!("\x1b[31m│ row {i:04} │\x1b[0m"))
        .collect();
    let iterations = 50usize;
    let start = Instant::now();
    let mut total = 0usize;
    for _ in 0..iterations {
        for line in &lines {
            total += visible_width(line);
        }
    }
    let fast = start.elapsed();

    let start = Instant::now();
    let mut slow_total = 0usize;
    for _ in 0..iterations {
        for line in &lines {
            let clean = line.replace("\x1b[31m", "").replace("\x1b[0m", "");
            slow_total += clean.graphemes(true).count();
        }
    }
    let slow = start.elapsed();
    assert_eq!(total, slow_total);
    let calls = iterations * lines.len();
    println!(
        "v111 box-drawing visible_width: {calls} rows, fast {fast:?} ({:.1} ns/row), \
         graphemes(true) reference {slow:?} ({:.1} ns/row), speedup {:.1}x",
        fast.as_nanos() as f64 / calls as f64,
        slow.as_nanos() as f64 / calls as f64,
        slow.as_secs_f64() / fast.as_secs_f64().max(f64::EPSILON),
    );
}

#[test]
#[ignore = "V111-05 R2-C01 microbench: run explicitly with --release --ignored --nocapture"]
fn v111_cyrillic_wrap_and_overlay_bench() {
    let paragraph = "привет мир ивет αβγ ".repeat(200);
    let iterations = 100usize;
    let start = Instant::now();
    let mut line_count = 0usize;
    for _ in 0..iterations {
        line_count += wrap_text_with_ansi(&paragraph, 80).len();
    }
    let wrap = start.elapsed();

    let line = format!("│ {} │", "привет мир αβγ ".repeat(100));
    let visible = visible_width(&line);
    let start = Instant::now();
    let mut before_width = 0usize;
    for _ in 0..iterations {
        let segments = extract_segments(&line, 20, visible / 2, 40, true);
        before_width += segments.before_width + segments.after_width;
    }
    let overlay = start.elapsed();
    assert!(line_count > 0 && before_width > 0);
    println!(
        "v111 Cyrillic wrap ({} chars, width 80): {iterations} runs, {wrap:?} ({:.1} us/run), \
         overlay extract_segments: {iterations} runs, {overlay:?} ({:.1} us/run)",
        paragraph.chars().count(),
        wrap.as_nanos() as f64 / iterations as f64 / 1000.0,
        overlay.as_nanos() as f64 / iterations as f64 / 1000.0,
    );
}
