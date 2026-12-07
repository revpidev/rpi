//! Every upstream `it` in `packages/tui/test/tui-alt-screen.test.ts`
//! (4181f66) has one same-named (snake_case) Rust test here, in upstream
//! order. Upstream `waitForRender` (nextTick + 20ms settle) is the
//! `settle` helper; real-time waits (`setTimeout` 70/100/130ms) become
//! explicit `tick(now)` drives at the relevant deadline (flash expiry,
//! scrollbar hide, auto-scroll interval), per coding-standards §12.5.

use super::*;
use crate::components::h_stack::HStack;
use crate::components::image::{Image, ImageOptions, ImageTheme};
use crate::components::scroll_view::{Follow, ScrollView, ScrollViewOptions, ScrollbarMode};
use crate::components::stack::{StackChild, StackEntryOptions, StackOptions};
use crate::components::text::Text;
use crate::components::v_stack::VStack;
use crate::layout_node::Basis;
use crate::terminal_image::{
    ImageDimensions, KittyEncodeOptions, KittyImageMetadata, encode_kitty, hyperlink,
    register_kitty_image_metadata, reset_capabilities_cache,
};
use crate::test_vt::{
    EnvGuard, RecordingTerminal, TestTui, VirtualTerminal, VtEvent, osc52_sequence, send_input,
    settle, settle_until_written_after, state_lock,
};
use crate::transcript::TranscriptDocument;
use crate::tui::Container;
use crate::tui::{
    CURSOR_MARKER, FAKE_CURSOR_START, Focusable, SizeValue, TuiMouseEventResult,
    render_fake_cursor, shared_component,
};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, AtomicUsize};

/// `TestTui` drive impl backing the shared settle/render helpers.
impl TestTui for TuiAltScreen {
    fn tick(&self, now: Instant) {
        TuiAltScreen::tick(self, now);
    }

    fn has_pending_work(&self) -> bool {
        TuiAltScreen::has_pending_work(self)
    }
}

// ---------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------

/// `TestText`: upstream `Text` without padding, with a shared line list
/// the test can replace (upstream calls `text.setText(...)`; real `Text`
/// needs `&mut self`, unreachable through `SharedComponent`).
struct TestText {
    lines: Arc<Mutex<Vec<String>>>,
}

impl Component for TestText {
    fn render(&self, _width: usize) -> Vec<String> {
        lock_shared(&self.lines).clone()
    }
}

fn test_text(lines: &[String]) -> (SharedComponent, Arc<Mutex<Vec<String>>>) {
    let shared = Arc::new(Mutex::new(lines.to_vec()));
    (
        shared_component(TestText {
            lines: Arc::clone(&shared),
        }),
        shared,
    )
}

fn set_lines(handle: &Arc<Mutex<Vec<String>>>, lines: &[String]) {
    *lock_shared(handle) = lines.to_vec();
}

/// Upstream `new Text(text, 0, 0)`.
fn text(text: &str) -> SharedComponent {
    shared_component(Text::new(text, 0, 0, None))
}

/// `Array.from({ length: n }, (_, i) => `line ${i + 1}`).join("\n")`.
fn numbered_lines(n: usize) -> Vec<String> {
    (1..=n).map(|index| format!("line {index}")).collect()
}

fn numbered_text(n: usize) -> (SharedComponent, Arc<Mutex<Vec<String>>>) {
    test_text(&numbered_lines(n))
}

/// `terminal.getViewport().map((line) => line.trimEnd())`.
fn trimmed_viewport(terminal: &VirtualTerminal) -> Vec<String> {
    terminal
        .get_viewport()
        .iter()
        .map(|line| line.trim_end().to_string())
        .collect()
}

/// Lock a shared scroll view for assertions (upstream reads the live
/// `ScrollView` object: `scrollView.scrollTop`, `isScrollbarVisible`).
fn with_sv<R>(shared: &SharedComponent, f: impl FnOnce(&ScrollView) -> R) -> R {
    let guard = lock_component(shared);
    let scroll_view = guard
        .as_scroll_view()
        .unwrap_or_else(|| unreachable!("test component is a ScrollView"));
    f(scroll_view)
}

fn stop(tui: &TuiAltScreen) {
    tui.stop(TuiStopOptions::default());
}

// ---------------------------------------------------------------------
// it("renders a terminal-height viewport and preserves manual scroll position")
// ---------------------------------------------------------------------

// ---------------------------------------------------------------------
// ---------------------------------------------------------------------
// it("scrolls without re-rendering components until content changes")
// (tui-alt-screen.test.ts:352, #9549)
//
// [VARIANT] (ADR-0051 decision 4, R2-B20 / R4.3.3): upstream's view-only
// frames reuse the previous frame's component output wholesale (the
// layout keeps a per-component render cache across frames and skips
// `render()` for every component while only the scroll position moves).
// rpi keeps the frozen `Component::render` signature and reaches the
// same observable — zero `render()` calls on a scroll frame — through
// the V19-06 identity protocol: a block that returns a revision is
// served from the cross-frame cache while its revision stands still,
// and the transcript height index only examines children whose revision
// was announced (V110-07). A component without a revision still renders
// per frame by design, so the counted block here carries the protocol
// exactly as the transcript blocks (`Text`, `Markdown`, the assistant
// message) do.
// ---------------------------------------------------------------------

/// A transcript block that counts its `render()` calls and forwards the
/// identity protocol to an inner `Text`.
struct CountedBlock {
    text: Arc<Mutex<Text>>,
    renders: Arc<AtomicUsize>,
}

impl Component for CountedBlock {
    fn render(&self, width: usize) -> Vec<String> {
        self.renders.fetch_add(1, Ordering::SeqCst);
        lock_shared(&self.text).render(width)
    }
    fn cache_revision(&self) -> Option<u64> {
        lock_shared(&self.text).cache_revision()
    }
    fn cache_instance_id(&self) -> Option<u64> {
        lock_shared(&self.text).cache_instance_id()
    }
    fn cache_revision_marks_dirty(&self) -> bool {
        true
    }
}

/// The transcript shape of the interactive mode: a `Container` (a
/// transcript document) holding the counted block.
fn counted_text(lines: &[String]) -> (SharedComponent, Arc<Mutex<Text>>, Arc<AtomicUsize>) {
    let text = Arc::new(Mutex::new(Text::new(lines.join("\n"), 0, 0, None)));
    let renders = Arc::new(AtomicUsize::new(0));
    let mut container = Container::new();
    container.add_child(Box::new(CountedBlock {
        text: Arc::clone(&text),
        renders: Arc::clone(&renders),
    }));
    (
        crate::tui::shared_component_from_boxed(Box::new(container)),
        text,
        renders,
    )
}

#[test]
fn scrolls_without_re_rendering_components_until_content_changes() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (block, text, renders) = counted_text(&numbered_lines(10));
    let scroll_view = shared_component(ScrollView::new(
        block,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);
    let initial_renders = renders.load(Ordering::SeqCst);

    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    tui.scroll_by(-1);
    settle(&tui);
    assert_eq!(renders.load(Ordering::SeqCst), initial_renders);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 5", "line 6", "line 7", "line 8"]
    );
    // Several more scroll frames (wheel, keys, prompt-free scroll):
    // still no render, and the frame probe reports no examined child.
    let _ = crate::benchmark::take_sync_traversals();
    for _ in 0..5 {
        send_input(&terminal, &tui, "\x1b[<64;1;1M");
        settle(&tui);
    }
    assert_eq!(renders.load(Ordering::SeqCst), initial_renders);
    assert_eq!(crate::benchmark::take_sync_traversals(), 0);

    lock_shared(&text).set_text("changed");
    tui.request_render(false);
    settle(&tui);
    assert!(renders.load(Ordering::SeqCst) > initial_renders);
    assert_eq!(terminal.get_viewport()[0].trim_end(), "changed");
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("keeps search matches current across view-only scroll frames and
// content changes") (tui-alt-screen.test.ts:848, #9549)
// ---------------------------------------------------------------------

#[test]
fn keeps_search_matches_current_across_view_only_scroll_frames_and_content_changes() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(60, 8);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let lines: Vec<String> = (0..12)
        .map(|index| {
            if index == 4 {
                "line 5 needle one".to_string()
            } else {
                format!("line {}", index + 1)
            }
        })
        .collect();
    let (block, text, _renders) = counted_text(&lines);
    let scroll_view = shared_component(ScrollView::new(
        block,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);

    // ctrl+shift+f (kitty CSI-u) opens the search; typing fills it.
    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "needle");
    settle(&tui);
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("1/1"))
    );

    // Three view-only scroll frames.
    for _ in 0..3 {
        send_input(&terminal, &tui, "\x1b[<65;1;4M");
    }
    settle(&tui);
    assert!(with_sv(&scroll_view, ScrollView::scroll_top) > 0);

    // The content changes underneath: a second match appears.
    let mut changed = lines.clone();
    changed[10] = "line 11 needle two".to_string();
    lock_shared(&text).set_text(changed.join("\n"));
    tui.request_render(false);
    settle(&tui);
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("1/2"))
    );

    // ctrl+g → the new match, revealed. (rpi's search binds ctrl+g to
    // `\x07` and ctrl+shift+g to the kitty CSI-u `\x1b[103;6u`, the
    // key the upstream test sends for "previous"; both navigate, this
    // anchor takes the next match.)
    send_input(&terminal, &tui, "\x07");
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("2/2")));
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("line 11 needle two"))
    );
    stop(&tui);
}

/// V110-07 R4.3.1 (review round 1, O-3): the full-text consumers keep
/// reading the transcript while the height index skips unchanged frames.
/// A selection made across view-only scroll frames on a transcript
/// document copies the rows it covers, the copy does not render, and a
/// content change after a scroll still reaches the selection source.
#[test]
fn selection_and_copy_across_view_only_scroll_frames_read_the_document() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(40, 4);
    let copied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let copied_handle = Arc::clone(&copied);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_selection: Some(Arc::new(move |text: &str| {
                lock_shared(&copied_handle).push(text.to_string());
                CopySelectionOutcome::Copied
            })),
            // Copies happen only through the explicit call below.
            copy_on_select: Some(false),
            ..TuiAltScreenOptions::default()
        },
    );
    let (block, text, renders) = counted_text(&numbered_lines(12));
    let scroll_view = shared_component(ScrollView::new(
        block,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);
    // View-only scroll frames: follow-end shows lines 9–12.
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 9", "line 10", "line 11", "line 12"]
    );
    for _ in 0..6 {
        send_input(&terminal, &tui, "\x1b[<64;1;4M");
    }
    settle(&tui);
    let top = with_sv(&scroll_view, ScrollView::scroll_top);
    let renders_before = renders.load(Ordering::SeqCst);
    // Select two visible rows (release at row 3) and copy.
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;3M");
    send_input(&terminal, &tui, "\x1b[<0;4;3m");
    settle(&tui);
    assert!(tui.has_active_selection());
    assert!(tui.copy_active_selection_to_clipboard());
    settle(&tui);
    let copied_rows = lock_shared(&copied).clone();
    assert_eq!(copied_rows.len(), 1, "{copied_rows:?}");
    let first_line = copied_rows[0].lines().next().unwrap_or_default().to_owned();
    assert!(
        first_line.starts_with("line "),
        "the copied rows come from the scrolled transcript: {copied_rows:?}"
    );
    let number: usize = first_line
        .trim_start_matches("line ")
        .trim_end()
        .parse()
        .unwrap_or(0);
    assert!(
        (1..=12).contains(&number),
        "row {number} is a transcript line: {copied_rows:?}"
    );
    // Rows 1–3 of the viewport (the release row included); the third
    // row is cut at the release column.
    assert_eq!(
        copied_rows[0].lines().count(),
        3,
        "the three selected rows: {copied_rows:?}"
    );
    let viewport_first = trimmed_viewport(&terminal)[0].clone();
    let copied_first = copied_rows[0].lines().next().unwrap_or_default();
    assert!(
        viewport_first.starts_with(copied_first),
        "the copied rows are the scrolled viewport's rows: {copied_rows:?} vs {viewport_first:?}"
    );
    // Selection, copy and the scroll frames rendered nothing.
    assert_eq!(renders.load(Ordering::SeqCst), renders_before);
    assert!(top > 0);
    // A content change after the scroll reaches the selection source:
    // the same screen rows now copy the changed lines.
    let mut changed = numbered_lines(12);
    for (index, line) in changed.iter_mut().enumerate() {
        *line = format!("row {} changed", index + 1);
    }
    lock_shared(&text).set_text(changed.join("\n"));
    tui.request_render(false);
    settle(&tui);
    assert!(renders.load(Ordering::SeqCst) > renders_before);
    lock_shared(&copied).clear();
    assert!(tui.copy_active_selection_to_clipboard());
    settle(&tui);
    let copied = lock_shared(&copied).clone();
    assert!(copied[0].contains("changed"), "{copied:?}");
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("scrolls faster while Alt is held during wheel input") (#9166)
// ---------------------------------------------------------------------

#[test]
fn scrolls_faster_while_alt_is_held_during_wheel_input() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (text, _) = numbered_text(12);
    tui.add_child(text);
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 8, "follows output at the tail");

    // Alt modifier sets bit 8 on the wheel button (72 = 64 + 8);
    // default wheel_scroll_lines is 1, so the accelerated event scrolls
    // 5 lines: viewportTop 8 → 3.
    send_input(&terminal, &tui, "\x1b[<72;1;1M");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 3, "Alt wheel scrolls 5 lines");
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("flashes a specific error returned by the injected copySelection
// handler") (#9618, `60e7e76bd`)
// ---------------------------------------------------------------------

#[test]
fn flashes_a_specific_error_returned_by_the_injected_copy_selection_handler() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(80, 4);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_on_select: Some(false),
            copy_selection: Some(Arc::new(|_text: &str| {
                CopySelectionOutcome::Error(
                    "Clipboard unavailable: install wl-clipboard".to_string(),
                )
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);
    assert!(!tui.copy_active_selection_to_clipboard());
    settle(&tui);

    let visible = |terminal: &RecordingTerminal| {
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Clipboard unavailable: install wl-clipboard"))
    };
    let no_generic_failure = |terminal: &RecordingTerminal| {
        terminal
            .get_viewport()
            .iter()
            .all(|line| !line.contains("Copy failed"))
    };
    assert!(visible(&terminal), "chain error message shown");
    assert!(no_generic_failure(&terminal), "no generic Copy failed");

    // The 5s error flash outlives the 1s default window (the deadline
    // model replaces upstream's captured `durationMs` assertion).
    let mut now = settle(&tui) + Duration::from_millis(1100);
    loop {
        tui.tick(now);
        if !tui.has_pending_work() {
            break;
        }
        now += Duration::from_millis(20);
    }
    assert!(
        visible(&terminal),
        "error flash persists past the default 1s flash window"
    );
    stop(&tui);
}

#[test]
fn renders_a_terminal_height_viewport_and_preserves_manual_scroll_position() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (text, handle) = numbered_text(10);
    tui.add_child(text);
    tui.start();
    settle(&tui);

    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 7", "line 8", "line 9", "line 10"]
    );
    assert!(tui.is_following_output());

    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 6", "line 7", "line 8", "line 9"]
    );
    assert_eq!(tui.viewport_top(), 5);
    assert!(!tui.is_following_output());

    set_lines(&handle, &numbered_lines(12));
    tui.request_render(false);
    settle(&tui);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 6", "line 7", "line 8", "line 9"]
    );

    stop(&tui);
}

/// rc.1 实测回归（用户报告二）：已有会话（transcript 超视口）从主屏
/// 渲染器**热切换**到全屏后，屏幕必须干净——滚动条只出现在最后一列、
/// 内容与 dock（编辑器/页脚）不被轨道覆写、无撕裂；切换后的鼠标事件
/// 风暴不改变任何屏幕字节。钉死 rpi `switch_tui_mode` 的渲染面
/// （stop[preserve_screen] → 同终端 AltScreen → 同组件重挂载）。
#[test]
fn hot_switch_from_main_screen_with_tall_content_paints_a_clean_screen() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(40, 10);

    // 1. Regular renderer with the "existing session" content
    //    (switch_tui_mode step 5: stop with preserve_screen).
    let main = crate::tui_main_screen::TuiMainScreen::new(Box::new(terminal.clone()));
    let (transcript_text, _transcript_handle) = numbered_text(50);
    main.add_child(transcript_text.clone());
    main.start();
    settle(&main);
    main.stop(crate::tui::TuiStopOptions {
        preserve_screen: true,
    });

    // 2. Fullscreen renderer over the same terminal, same content
    //    (steps 6/9: new AltScreen + remount; layout root mirrors the
    //    rpi chat viewport: transcript ScrollView + fixed dock).
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let transcript = shared_component(ScrollView::new(
        transcript_text,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            scrollbar: ScrollbarMode::Always,
            ..ScrollViewOptions::default()
        },
    ));
    let dock = shared_component(VStack::new(
        vec![
            StackChild::Component(text("editor")),
            StackChild::Component(text("footer")),
        ],
        StackOptions::default(),
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                dock,
                StackEntryOptions {
                    basis: Some(Basis::Auto),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);

    // 3. Screen shape: follow-end shows the last content lines; the
    //    track lives ONLY in the last column of transcript rows.
    let screen = terminal.get_viewport();
    assert_eq!(screen.len(), 10, "viewport rows");
    for (row, line) in screen.iter().take(8).enumerate() {
        let chars: Vec<char> = line.chars().collect();
        assert_eq!(chars.len(), 40, "row {row} width: {line:?}");
        let last = chars[39];
        assert!(
            last == '\u{2502}' || last == '\u{2503}' || last == '\u{2588}',
            "row {row} last cell must be a track/thumb glyph, got {last:?}: {line:?}"
        );
        let body: String = chars[..39].iter().collect();
        let body = body.trim_end();
        assert!(
            !body.contains(['\u{2502}', '\u{2503}', '\u{2588}']),
            "track glyphs leaked into the content area at row {row}: {line:?}"
        );
        assert!(
            body.starts_with("line "),
            "content intact at row {row}: {line:?}"
        );
    }
    // Dock rows: editor + footer, no track.
    assert!(screen[8].starts_with("editor"), "dock row: {:?}", screen[8]);
    assert!(screen[9].starts_with("footer"), "dock row: {:?}", screen[9]);
    assert!(
        !screen[8].contains(['\u{2502}', '\u{2503}', '\u{2588}']),
        "no track over the dock: {:?}",
        screen[8]
    );

    // 4. Mouse storm over the switched screen: every row/col move (the
    //    rc.1 DBG trigger sequence) must leave the screen unchanged.
    let before = terminal.get_viewport();
    for y in 1..=10 {
        for x in [1, 20, 40] {
            send_input(&terminal, &tui, &format!("\x1b[<35;{x};{y}M"));
        }
    }
    settle(&tui);
    let after = terminal.get_viewport();
    assert_eq!(before, after, "mouse storm must not change the screen");
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("keeps an explicit dock fixed while the transcript scrolls")
// ---------------------------------------------------------------------

#[test]
fn keeps_an_explicit_dock_fixed_while_the_transcript_scrolls() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 6);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (transcript_text, transcript_handle) = numbered_text(8);
    let transcript = shared_component(ScrollView::new(
        transcript_text,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    let dock = shared_component(VStack::new(
        vec![
            StackChild::Component(text("editor")),
            StackChild::Component(text("footer")),
        ],
        StackOptions::default(),
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                dock,
                StackEntryOptions {
                    basis: Some(Basis::Auto),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);

    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 5", "line 6", "line 7", "line 8", "editor", "footer"]
    );

    // Wheel over the dock falls back to the primary transcript scroll view.
    send_input(&terminal, &tui, "\x1b[<64;1;6M");
    settle(&tui);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 4", "line 5", "line 6", "line 7", "editor", "footer"]
    );
    assert!(!with_sv(&transcript, ScrollView::is_following_end));

    set_lines(&transcript_handle, &numbered_lines(10));
    tui.request_render(false);
    settle(&tui);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 4", "line 5", "line 6", "line 7", "editor", "footer"]
    );

    tui.scroll_to_bottom();
    settle(&tui);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 7", "line 8", "line 9", "line 10", "editor", "footer"]
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("restores keyboard state before leaving alt mode and prints the full document")
// ---------------------------------------------------------------------

#[test]
fn restores_keyboard_state_before_leaving_alt_mode_and_prints_the_full_document() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 3);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = test_text(&[
        "first".to_string(),
        "second".to_string(),
        "third".to_string(),
        "fourth".to_string(),
        "fifth".to_string(),
        "sixth".to_string(),
    ]);
    tui.add_child(content);
    tui.start();
    settle(&tui);
    stop(&tui);

    let events = terminal.events();
    let write_index = |needle: &str| {
        events
            .iter()
            .position(|event| matches!(event, VtEvent::Write(data) if data.contains(needle)))
    };
    let start_index = events
        .iter()
        .position(|event| matches!(event, VtEvent::Start));
    let alt_screen_enter_index = write_index("\x1b[?1049h");
    let stop_index = events
        .iter()
        .position(|event| matches!(event, VtEvent::Stop));
    let mouse_disable_index = write_index("\x1b[?1006l");
    let main_screen_restore_index = write_index("\x1b[?1049l");

    assert!(
        alt_screen_enter_index.is_some() && alt_screen_enter_index < start_index,
        "1049h must be written before terminal start"
    );
    assert!(
        mouse_disable_index.is_some() && mouse_disable_index < stop_index,
        "1006l must be written before terminal stop"
    );
    assert!(
        main_screen_restore_index.is_some() && main_screen_restore_index > stop_index,
        "1049l must be written after terminal stop"
    );

    let restore_index = main_screen_restore_index.unwrap_or_else(|| unreachable!("checked above"));
    let VtEvent::Write(restore_data) = &events[restore_index] else {
        unreachable!("restore event is a write");
    };
    for line in ["first", "second", "third", "fourth", "fifth", "sixth"] {
        assert!(restore_data.contains(line), "restore must contain {line}");
    }
    let first_index = restore_data.find("first");
    let sixth_index = restore_data.find("sixth");
    assert!(first_index < sixth_index);
}

// ---------------------------------------------------------------------
// Self-test gate: exit reprint strips OSC 133 zone prefixes (T31 自测清单)
// ---------------------------------------------------------------------

#[test]
fn exit_reprint_strips_osc133_zone_prefixes() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 3);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = test_text(&[
        "\x1b]133;A\x07prompt one".to_string(),
        "plain".to_string(),
        "\x1b]133;B\x1b\\\x1b]133;C\x07zoned".to_string(),
    ]);
    tui.add_child(content);
    tui.start();
    settle(&tui);
    stop(&tui);

    let restore = terminal
        .events()
        .iter()
        .rev()
        .find_map(|event| match event {
            VtEvent::Write(data) if data.contains("\x1b[?1049l") => Some(data.clone()),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        restore.contains("prompt one"),
        "reprint keeps text: {restore:?}"
    );
    assert!(restore.contains("zoned"));
    assert!(
        !restore.contains("\x1b]133;"),
        "reprint must strip OSC 133 prefixes: {restore:?}"
    );

    // Pure-function spot checks (BEL/ST terminators, repeated zones,
    // non-zone lines untouched).
    assert_eq!(strip_osc133_zone_prefix("\x1b]133;A\x07x"), "x");
    assert_eq!(strip_osc133_zone_prefix("\x1b]133;B\x1b\\x"), "x");
    assert_eq!(
        strip_osc133_zone_prefix("\x1b]133;B\x07\x1b]133;C\x1b\\x"),
        "x"
    );
    assert_eq!(strip_osc133_zone_prefix("plain"), "plain");
    assert_eq!(
        strip_osc133_zone_prefix("\x1b]133;D\x07x"),
        "\x1b]133;D\x07x"
    );
}

// ---------------------------------------------------------------------
// it("invalidates overlays with an explicit layout root")
// ---------------------------------------------------------------------

/// Overlay component with an observable `invalidate` (upstream overrides
/// `overlay.invalidate` on a `Text`).
struct InvalidatableOverlay {
    lines: Vec<String>,
    invalidated: Arc<AtomicBool>,
}

impl Component for InvalidatableOverlay {
    fn render(&self, _width: usize) -> Vec<String> {
        self.lines.clone()
    }

    fn invalidate(&mut self) {
        self.invalidated.store(true, Ordering::Relaxed);
    }
}

#[test]
fn invalidates_overlays_with_an_explicit_layout_root() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let tui = TuiAltScreen::new(Box::new(VirtualTerminal::default()));
    let invalidated = Arc::new(AtomicBool::new(false));
    let overlay = shared_component(InvalidatableOverlay {
        lines: vec!["overlay".to_string()],
        invalidated: Arc::clone(&invalidated),
    });
    tui.set_layout_root(Some(text("root")));
    tui.show_overlay(overlay, None);

    tui.invalidate();

    assert!(invalidated.load(Ordering::Relaxed));
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("routes wheel input to the scroll view under the pointer")
// ---------------------------------------------------------------------

#[test]
fn routes_wheel_input_to_the_scroll_view_under_the_pointer() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (left_text, _) = test_text(&[
        "a1".to_string(),
        "a2".to_string(),
        "a3".to_string(),
        "a4".to_string(),
        "a5".to_string(),
        "a6".to_string(),
        "a7".to_string(),
    ]);
    let left = shared_component(ScrollView::new(
        left_text,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    let (right_text, _) = test_text(&[
        "b1".to_string(),
        "b2".to_string(),
        "b3".to_string(),
        "b4".to_string(),
        "b5".to_string(),
        "b6".to_string(),
        "b7".to_string(),
    ]);
    let right = shared_component(ScrollView::new(
        right_text,
        ScrollViewOptions {
            follow: Follow::End,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(shared_component(HStack::new(
        vec![
            StackChild::Entry(
                left.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(10.0)),
                    shrink: Some(0.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                right.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(10.0)),
                    shrink: Some(0.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<64;15;1M");
    settle(&tui);
    assert_eq!(with_sv(&left, ScrollView::scroll_top), 3);
    assert_eq!(with_sv(&right, ScrollView::scroll_top), 2);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec![
            "a4        b3",
            "a5        b4",
            "a6        b5",
            "a7        b6"
        ]
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("uses button-motion tracking inside terminal multiplexers")
// ---------------------------------------------------------------------

#[test]
fn uses_button_motion_tracking_inside_terminal_multiplexers() {
    let _caps = CapsGuard::lock_only();
    let _tmux = EnvGuard::set("TMUX", None);
    let _zellij = EnvGuard::set("ZELLIJ", None);
    let _sty = EnvGuard::set("STY", None);
    let _term = EnvGuard::set("TERM", Some("xterm-256color"));

    let direct_terminal = RecordingTerminal::default();
    let direct_tui = TuiAltScreen::new(Box::new(direct_terminal.clone()));
    direct_tui.start();
    assert!(direct_terminal.writes().contains("\x1b[?1003h"));
    stop(&direct_tui);

    type Env = [(&'static str, Option<&'static str>); 4];
    let multiplexers: [(&str, Env); 5] = [
        (
            "tmux environment",
            [
                ("TMUX", Some("/tmp/tmux/default,1,0")),
                ("ZELLIJ", None),
                ("STY", None),
                ("TERM", Some("xterm-256color")),
            ],
        ),
        (
            "tmux TERM",
            [
                ("TMUX", None),
                ("ZELLIJ", None),
                ("STY", None),
                ("TERM", Some("tmux-256color")),
            ],
        ),
        (
            "Zellij environment",
            [
                ("TMUX", None),
                ("ZELLIJ", Some("0")),
                ("STY", None),
                ("TERM", Some("xterm-256color")),
            ],
        ),
        (
            "Screen environment",
            [
                ("TMUX", None),
                ("ZELLIJ", None),
                ("STY", Some("123.session")),
                ("TERM", Some("xterm-256color")),
            ],
        ),
        (
            "Screen TERM",
            [
                ("TMUX", None),
                ("ZELLIJ", None),
                ("STY", None),
                ("TERM", Some("screen-256color")),
            ],
        ),
    ];
    for (name, environment) in multiplexers {
        let _guards: Vec<EnvGuard> = environment
            .iter()
            .map(|(key, value)| EnvGuard::set(key, *value))
            .collect();
        let terminal = RecordingTerminal::default();
        let tui = TuiAltScreen::new(Box::new(terminal.clone()));
        tui.start();
        let writes = terminal.writes();
        assert!(
            writes.contains("\x1b[?1002h"),
            "{name} should enable button-motion tracking"
        );
        assert!(
            !writes.contains("\x1b[?1003h"),
            "{name} should not enable all-motion tracking"
        );
        assert!(
            writes.contains("\x1b[?1006h"),
            "{name} should enable SGR mouse encoding"
        );
        stop(&tui);
    }
}

// ---------------------------------------------------------------------
// it("invokes the right-click paste handler only on Windows")
// ---------------------------------------------------------------------

#[test]
fn invokes_the_right_click_paste_handler_only_on_windows() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::default();
    let paste_count = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&paste_count);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            on_right_click_paste: Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            })),
            win32_override: Some(true),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.start();
    send_input(&terminal, &tui, "\x1b[<2;1;1M");
    send_input(&terminal, &tui, "\x1b[<2;1;1m");
    assert_eq!(paste_count.load(Ordering::Relaxed), 1);

    tui.set_win32_for_test(false);
    send_input(&terminal, &tui, "\x1b[<2;1;1M");
    assert_eq!(paste_count.load(Ordering::Relaxed), 1);
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("chains unused wheel delta to an outer scroll view")
// ---------------------------------------------------------------------

#[test]
fn chains_unused_wheel_delta_to_an_outer_scroll_view() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            wheel_scroll_lines: Some(WheelScrollLines::Lines(3)),
            ..TuiAltScreenOptions::default()
        },
    );
    let (inner_text, _) = test_text(&[
        "i1".to_string(),
        "i2".to_string(),
        "i3".to_string(),
        "i4".to_string(),
        "i5".to_string(),
        "i6".to_string(),
    ]);
    let inner = shared_component(ScrollView::new(inner_text, ScrollViewOptions::default()));
    let (tail_text, _) = test_text(&[
        "tail1".to_string(),
        "tail2".to_string(),
        "tail3".to_string(),
        "tail4".to_string(),
        "tail5".to_string(),
    ]);
    let outer = shared_component(ScrollView::new(
        shared_component(VStack::new(
            vec![
                StackChild::Entry(
                    inner.clone(),
                    StackEntryOptions {
                        basis: Some(Basis::Fixed(2.0)),
                        ..StackEntryOptions::default()
                    },
                ),
                StackChild::Component(tail_text),
            ],
            StackOptions::default(),
        )),
        ScrollViewOptions {
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(outer.clone()));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<65;1;1M");
    settle(&tui);
    assert_eq!(with_sv(&inner, ScrollView::scroll_top), 3);
    assert_eq!(with_sv(&outer, ScrollView::scroll_top), 0);

    send_input(&terminal, &tui, "\x1b[<65;1;1M");
    settle(&tui);
    assert_eq!(with_sv(&inner, ScrollView::scroll_top), 4);
    assert_eq!(with_sv(&outer, ScrollView::scroll_top), 2);
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("supports configurable keyboard viewport navigation with four rows of page overlap")
// ---------------------------------------------------------------------

#[test]
fn supports_configurable_keyboard_viewport_navigation_with_four_rows_of_page_overlap() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 8);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = numbered_text(12);
    tui.add_child(content);
    tui.start();
    settle(&tui);

    let lines_1_to_8: Vec<String> = numbered_lines(8);
    let lines_5_to_12: Vec<String> = (5..=12).map(|index| format!("line {index}")).collect();

    send_input(&terminal, &tui, "\x1b[57421u");
    send_input(&terminal, &tui, "\x1b[57421;1:3u");
    settle(&tui);
    assert_eq!(trimmed_viewport(&terminal), lines_1_to_8);

    send_input(&terminal, &tui, "\x1b[57422u");
    send_input(&terminal, &tui, "\x1b[57422;1:3u");
    settle(&tui);
    assert_eq!(trimmed_viewport(&terminal), lines_5_to_12);

    // #10314: the transcript top/bottom keys are Ctrl+Home / Ctrl+End.
    send_input(&terminal, &tui, "\x1b[1;5H");
    settle(&tui);
    assert_eq!(trimmed_viewport(&terminal), lines_1_to_8);

    send_input(&terminal, &tui, "\x1b[1;5F");
    settle(&tui);
    assert_eq!(trimmed_viewport(&terminal), lines_5_to_12);

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("scrolls the transcript by half a page with custom bindings")
// ---------------------------------------------------------------------

#[test]
fn scrolls_the_transcript_by_half_a_page_with_custom_bindings() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 10);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let mut user_bindings = crate::keybindings::KeybindingsConfig::new();
    user_bindings.insert(
        "tui.altScreen.halfPageUp".to_string(),
        crate::keybindings::KeyBindingValue::Single("ctrl+u".to_string()),
    );
    user_bindings.insert(
        "tui.altScreen.halfPageDown".to_string(),
        crate::keybindings::KeyBindingValue::Single("ctrl+d".to_string()),
    );
    crate::keybindings::set_keybindings(crate::keybindings::KeybindingsManager::new(
        crate::keybindings::tui_keybindings().to_vec(),
        user_bindings,
    ));
    // Restore the default manager afterwards (upstream restores the
    // previous instance; a fresh default manager is equivalent).
    let restore = scopeguard_defaults();
    let (content, _) = numbered_text(30);
    tui.add_child(content);
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 20);

    send_input(&terminal, &tui, "\x15");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 15);

    send_input(&terminal, &tui, "\x04");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 20);

    stop(&tui);
    drop(restore);
}

/// Reinstall the default keybinding manager on drop (upstream
/// `setKeybindings(originalKeybindings)` in `finally`).
fn scopeguard_defaults() -> impl Drop {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::keybindings::set_keybindings(
                crate::keybindings::KeybindingsManager::with_defaults(),
            );
        }
    }
    Restore
}

// ---------------------------------------------------------------------
// it("routes Home and End to the focused component and Ctrl+Home/End to the transcript")
// ---------------------------------------------------------------------

/// Editor component recording its inputs (upstream's inline `{ focused,
/// render, invalidate, handleInput }` object).
struct RecordingEditor {
    inputs: Arc<Mutex<Vec<String>>>,
    focused: Arc<Mutex<bool>>,
}

impl Component for RecordingEditor {
    fn render(&self, _width: usize) -> Vec<String> {
        vec!["editor".to_string()]
    }

    fn handle_input(&mut self, data: &str) {
        lock_shared(&self.inputs).push(data.to_string());
    }

    fn as_focusable(&self) -> Option<&dyn Focusable> {
        Some(self)
    }

    fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
        Some(self)
    }
}

impl Focusable for RecordingEditor {
    fn focused(&self) -> bool {
        *lock_shared(&self.focused)
    }

    fn set_focused(&mut self, focused: bool) {
        *lock_shared(&self.focused) = focused;
    }
}

#[test]
fn routes_home_and_end_to_the_focused_component_and_ctrl_home_end_to_the_transcript() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 6);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (transcript_text, _) = numbered_text(12);
    let transcript = shared_component(ScrollView::new(
        transcript_text,
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    let editor_inputs = Arc::new(Mutex::new(Vec::new()));
    let editor = shared_component(RecordingEditor {
        inputs: Arc::clone(&editor_inputs),
        focused: Arc::new(Mutex::new(false)),
    });
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                editor.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(1.0)),
                    shrink: Some(0.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.set_focus(Some(editor.clone()));
    tui.start();
    settle(&tui);

    let bottom = with_sv(&transcript, ScrollView::scroll_top);
    assert!(bottom > 0);

    // #10314: unmodified Home/End belong to the editor in every UI mode.
    let editor_keys = ["\x1bOH", "\x1b[F", "\x1b[57423u", "\x1b[5;5~", "\x1b[6;5~"];
    for input in editor_keys {
        send_input(&terminal, &tui, input);
    }
    settle(&tui);
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), bottom);
    assert_eq!(lock_shared(&editor_inputs).as_slice(), editor_keys);

    // Ctrl+Home / Ctrl+End scroll the transcript and never reach the
    // editor.
    send_input(&terminal, &tui, "\x1b[1;5H");
    settle(&tui);
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), 0);

    send_input(&terminal, &tui, "\x1b[1;5F");
    settle(&tui);
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), bottom);
    assert!(with_sv(&transcript, ScrollView::is_following_end));

    send_input(&terminal, &tui, "\x1b[57423;5u");
    send_input(&terminal, &tui, "\x1b[57423;5:3u");
    settle(&tui);
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), 0);

    send_input(&terminal, &tui, "\x1b[6~");
    settle(&tui);
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), 1);
    assert_eq!(lock_shared(&editor_inputs).as_slice(), editor_keys);

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("jumps between OSC 133 semantic prompt markers")
// ---------------------------------------------------------------------

#[test]
fn jumps_between_osc_133_semantic_prompt_markers() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    const OSC133_ZONE_START: &str = "\x1b]133;A\x07";
    let terminal = VirtualTerminal::new(20, 3);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let mut lines = Vec::new();
    for message in 1..=4 {
        lines.push(format!("{OSC133_ZONE_START}message {message}"));
        lines.push("detail".to_string());
    }
    let (content, _) = test_text(&lines);
    tui.add_child(content);
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 5);

    send_input(&terminal, &tui, "\x1b[57419;6u");
    send_input(&terminal, &tui, "\x1b[57419;6:3u");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 4);
    assert_eq!(terminal.get_viewport()[0].trim_end(), "message 3");

    send_input(&terminal, &tui, "\x1b[1;6A");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 2);
    assert_eq!(terminal.get_viewport()[0].trim_end(), "message 2");

    send_input(&terminal, &tui, "\x1b[57420;6u");
    send_input(&terminal, &tui, "\x1b[57420;6:3u");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 4);
    assert_eq!(terminal.get_viewport()[0].trim_end(), "message 3");

    send_input(&terminal, &tui, "\x1b[1;6B");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 5);
    assert_eq!(terminal.get_viewport()[1].trim_end(), "message 4");
    assert!(tui.is_following_output());

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("ignores horizontal trackpad wheel events")
// ---------------------------------------------------------------------

#[test]
fn ignores_horizontal_trackpad_wheel_events() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = numbered_text(8);
    tui.add_child(content);
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<66;1;1M");
    send_input(&terminal, &tui, "\x1b[<67;1;1M");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 4);
    assert_eq!(
        trimmed_viewport(&terminal),
        vec!["line 5", "line 6", "line 7", "line 8"]
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("drags a visible scrollbar thumb and keeps it visible until release")
// ---------------------------------------------------------------------

#[test]
fn drags_a_visible_scrollbar_thumb_and_keeps_it_visible_until_release() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(10, 5);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = numbered_text(20);
    let scroll_view = shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            primary: true,
            scrollbar: ScrollbarMode::Auto,
            scrollbar_hide_delay: Duration::from_millis(50),
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);
    assert!(!with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    send_input(&terminal, &tui, "\x1b[<65;10;1M");
    settle(&tui);
    assert_eq!(with_sv(&scroll_view, ScrollView::scroll_top), 1);
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    // Primary-button press on the thumb starts the drag; while the
    // scrollbar is active no hide deadline is armed (upstream: 70ms
    // real-time wait).
    send_input(&terminal, &tui, "\x1b[<0;10;1M");
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(70));
    settle(&tui);
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    send_input(&terminal, &tui, "\x1b[<32;10;4M");
    settle(&tui);
    assert_eq!(with_sv(&scroll_view, ScrollView::scroll_top), 15);
    // V14-16 (457ae8c79): the viewport now overlays the full track —
    // `│` on non-thumb rows, `█` on the thumb while active (scrollTop
    // 15/15 → thumb rows 3-4 of 5).
    assert_eq!(
        trimmed_viewport(&terminal),
        vec![
            "line 16  │",
            "line 17  │",
            "line 18  │",
            "line 19  █",
            "line 20  █"
        ]
    );

    // Release over the thumb keeps it hovered: still visible after 70ms.
    send_input(&terminal, &tui, "\x1b[<0;10;4m");
    let now = settle(&tui);
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_visible));
    tui.tick(now + Duration::from_millis(70));
    settle(&tui);
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    // Moving off the thumb clears the hover; the hide deadline fires.
    send_input(&terminal, &tui, "\x1b[<35;9;4M");
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(70));
    settle(&tui);
    assert!(!with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    // Wheeling over the thumb shows and hovers it again.
    send_input(&terminal, &tui, "\x1b[<64;10;5M");
    settle(&tui);
    assert_eq!(with_sv(&scroll_view, ScrollView::scroll_top), 14);
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(70));
    settle(&tui);
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    send_input(&terminal, &tui, "\x1b[<35;9;5M");
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(70));
    settle(&tui);
    assert!(!with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    assert!(
        terminal
            .events()
            .iter()
            .all(|event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b]52;c;")))
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("keeps the scrollbar column selectable while the thumb is hidden")
// ---------------------------------------------------------------------

#[test]
fn keeps_the_scrollbar_column_selectable_while_the_thumb_is_hidden() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(10, 2);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = test_text(&[
        "123456789A".to_string(),
        "abcdefghij".to_string(),
        "more".to_string(),
        "lines".to_string(),
    ]);
    let scroll_view = shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            scrollbar: ScrollbarMode::Auto,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);
    assert!(!with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    send_input(&terminal, &tui, "\x1b[<0;10;1M");
    send_input(&terminal, &tui, "\x1b[<32;10;2M");
    send_input(&terminal, &tui, "\x1b[<0;10;2m");
    settle(&tui);

    let expected = osc52_sequence("A\nabcdefghij");
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains(&expected))),
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("reveals an auto scrollbar when the pointer enters its hidden track")
// ---------------------------------------------------------------------

#[test]
fn reveals_an_auto_scrollbar_when_the_pointer_enters_its_hidden_track() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(10, 5);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = numbered_text(20);
    let scroll_view = shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            primary: true,
            scrollbar: ScrollbarMode::Auto,
            scrollbar_hide_delay: Duration::from_millis(20),
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);
    assert!(!with_sv(&scroll_view, ScrollView::is_scrollbar_visible));

    // Pointer motion (button 35 = no-button move) onto the hidden track
    // column wakes it (hover hit-test with includeHiddenAuto).
    send_input(&terminal, &tui, "\x1b[<35;10;3M");
    settle(&tui);
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_visible));
    assert!(with_sv(&scroll_view, ScrollView::is_scrollbar_active));
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains(['│', '█']))
    );

    // Leaving the track arms the hide deadline; after it fires the
    // scrollbar is hidden again.
    send_input(&terminal, &tui, "\x1b[<35;9;3M");
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(40));
    settle(&tui);
    assert!(!with_sv(&scroll_view, ScrollView::is_scrollbar_visible));
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("jumps to a scrollbar track position and continues dragging from there")
// ---------------------------------------------------------------------

#[test]
fn jumps_to_a_scrollbar_track_position_and_continues_dragging_from_there() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(10, 10);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = numbered_text(50);
    let scroll_view = shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            primary: true,
            scrollbar: ScrollbarMode::Always,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(scroll_view.clone()));
    tui.start();
    settle(&tui);
    assert_eq!(with_sv(&scroll_view, ScrollView::scroll_top), 0);

    // Press on the track ABOVE the thumb: the thumb center jumps to the
    // pointer row (content 50 / track 10 → thumb 2 rows; press row 6 →
    // thumb top 5, center 6 → scrollTop 20).
    send_input(&terminal, &tui, "\x1b[<0;10;6M");
    settle(&tui);
    assert_eq!(with_sv(&scroll_view, ScrollView::scroll_top), 20);

    // Drag to the bottom track row: thumb center follows the pointer.
    send_input(&terminal, &tui, "\x1b[<32;10;10M");
    settle(&tui);
    assert_eq!(with_sv(&scroll_view, ScrollView::scroll_top), 40);

    // Track drags/presses never touch the clipboard.
    send_input(&terminal, &tui, "\x1b[<0;10;10m");
    settle(&tui);
    assert!(
        terminal
            .events()
            .iter()
            .all(|event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b]52;c;")))
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("opens an OSC 8 hyperlink on click but not on drag")
// ---------------------------------------------------------------------

#[test]
fn opens_an_osc_8_hyperlink_on_click_but_not_on_drag() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 3);
    let opened_urls = Arc::new(Mutex::new(Vec::new()));
    let opened = Arc::clone(&opened_urls);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            open_url: Some(Arc::new(move |url: &str| {
                lock_shared(&opened).push(url.to_string());
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    let url = "https://example.com/path?q=1";
    let bel_url = "https://example.com/bel";
    let emoji_url = "https://example.com/emoji";
    tui.add_child(text(&format!(
        "{}\n\x1b]8;;{bel_url}\x07link\x1b]8;;\x07\n{}",
        hyperlink("link", url),
        hyperlink("\u{1F642}", emoji_url),
    )));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<0;2;1m");
    settle(&tui);
    assert_eq!(lock_shared(&opened_urls).as_slice(), [url]);

    send_input(&terminal, &tui, "\x1b[<0;2;2M");
    send_input(&terminal, &tui, "\x1b[<0;2;2m");
    settle(&tui);
    assert_eq!(lock_shared(&opened_urls).as_slice(), [url, bel_url]);

    send_input(&terminal, &tui, "\x1b[<0;2;3M");
    send_input(&terminal, &tui, "\x1b[<0;2;3m");
    settle(&tui);
    assert_eq!(
        lock_shared(&opened_urls).as_slice(),
        [url, bel_url, emoji_url]
    );

    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;1M");
    send_input(&terminal, &tui, "\x1b[<0;4;1m");
    settle(&tui);
    assert_eq!(
        lock_shared(&opened_urls).as_slice(),
        [url, bel_url, emoji_url]
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("selects visible text with the mouse and copies it with OSC 52")
// ---------------------------------------------------------------------

#[test]
fn selects_visible_text_with_the_mouse_and_copies_it_with_osc_52() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("\x1b[1mal\x1b[0mpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);

    let expected_clipboard_sequence = osc52_sequence("alpha\nbeta");
    assert!(terminal.events().iter().any(
        |event| matches!(event, VtEvent::Write(data) if data.contains(&expected_clipboard_sequence))
    ),);
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b[7m")))
    );
    assert!(
        terminal.events().iter().any(
            |event| matches!(event, VtEvent::Write(data) if data.contains("al\x1b[0m\x1b[7mpha"))
        ),
        "selection inverse must be reapplied after a reset inside the selection"
    );
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Copied!"))
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("uses an injected copySelection handler instead of OSC 52 and reports success")
// ---------------------------------------------------------------------

#[test]
fn uses_an_injected_copy_selection_handler_instead_of_osc52_and_reports_success() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let copied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let copied_handle = Arc::clone(&copied);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_selection: Some(Arc::new(move |text: &str| {
                lock_shared(&copied_handle).push(text.to_string());
                CopySelectionOutcome::Copied
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);

    assert_eq!(lock_shared(&copied).as_slice(), ["alpha\nbeta".to_string()]);
    assert!(
        terminal
            .events()
            .iter()
            .all(|event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b]52;c;"))),
        "must not emit OSC 52 when a copySelection handler is provided"
    );
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Copied!"))
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("leaves selections visible without copying when copyOnSelect is disabled")
// ---------------------------------------------------------------------

#[test]
fn leaves_selections_visible_without_copying_when_copy_on_select_is_disabled() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let copied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let copied_handle = Arc::clone(&copied);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_on_select: Some(false),
            copy_selection: Some(Arc::new(move |text: &str| {
                lock_shared(&copied_handle).push(text.to_string());
                CopySelectionOutcome::Copied
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);

    assert!(lock_shared(&copied).is_empty());
    assert!(tui.has_active_selection());
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b[7m")))
    );
    assert!(
        terminal
            .get_viewport()
            .iter()
            .all(|line| !line.contains("Copied!"))
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("copies an active selection programmatically")
// ---------------------------------------------------------------------

#[test]
fn copies_an_active_selection_programmatically() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let copied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let copied_handle = Arc::clone(&copied);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_selection: Some(Arc::new(move |text: &str| {
                lock_shared(&copied_handle).push(text.to_string());
                CopySelectionOutcome::Copied
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    assert!(!tui.has_active_selection());
    assert!(!tui.copy_active_selection_to_clipboard());

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);

    assert_eq!(lock_shared(&copied).as_slice(), ["alpha\nbeta".to_string()]);
    assert!(tui.has_active_selection());

    lock_shared(&copied).clear();
    assert!(tui.copy_active_selection_to_clipboard());
    settle(&tui);

    assert_eq!(lock_shared(&copied).as_slice(), ["alpha\nbeta".to_string()]);
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Copied!"))
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("resetTextSelection drops the selection and multi-click state")
// ---------------------------------------------------------------------

#[test]
fn reset_text_selection_drops_selection_and_multi_click_state() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    // A drag selects across two rows; a double click records the
    // multi-click anchor.
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<0;1;1m");
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<0;1;1m");
    settle(&tui);
    assert!(tui.has_active_selection());
    assert_eq!(tui.try_read(|inner| inner.last_click.is_some()), Some(true));

    tui.reset_text_selection();
    settle(&tui);
    assert!(!tui.has_active_selection());
    assert_eq!(tui.try_read(|inner| inner.last_click.is_none()), Some(true));

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("flashes an error when the injected copySelection handler fails")
// ---------------------------------------------------------------------

#[test]
fn flashes_an_error_when_the_injected_copy_selection_handler_fails() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_selection: Some(Arc::new(|_text: &str| CopySelectionOutcome::Failed)),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);

    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Copy failed"))
    );
    assert!(
        terminal
            .events()
            .iter()
            .all(|event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b]52;c;"))),
        "must not emit OSC 52 when a copySelection handler is provided"
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("does not append whitespace to double-click word highlighting")
// ---------------------------------------------------------------------

#[test]
fn does_not_append_whitespace_to_double_click_word_highlighting() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 1);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("foo  bar"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<0;1;1m");
    send_input(&terminal, &tui, "\x1b[<0;3;1M");
    settle(&tui);

    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("foo\x1b[27m")))
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("highlights a complete whitespace segment during a word drag")
// ---------------------------------------------------------------------

#[test]
fn highlights_a_complete_whitespace_segment_during_a_word_drag() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 1);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("foo  bar"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<0;1;1m");
    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;1M");
    settle(&tui);

    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("foo  \x1b[27m")))
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("selects whole words on double click, extends word drags, and selects lines on triple click")
// ---------------------------------------------------------------------

#[test]
fn selects_whole_words_on_double_click_extends_word_drags_and_selects_lines_on_triple_click() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 2);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("zero alpha beta\ngamma delta"));
    tui.start();
    settle(&tui);

    // The second click lands on a different character in alpha.
    send_input(&terminal, &tui, "\x1b[<0;6;1M");
    send_input(&terminal, &tui, "\x1b[<0;6;1m");
    send_input(&terminal, &tui, "\x1b[<0;10;1M");
    send_input(&terminal, &tui, "\x1b[<0;10;1m");
    settle(&tui);
    let alpha = osc52_sequence("alpha");
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains(&alpha)))
    );

    // A double-click drag includes each word touched, rather than partial words.
    send_input(&terminal, &tui, "\x1b[<0;12;1M");
    send_input(&terminal, &tui, "\x1b[<0;12;1m");
    send_input(&terminal, &tui, "\x1b[<0;14;1M");
    send_input(&terminal, &tui, "\x1b[<32;3;2M");
    send_input(&terminal, &tui, "\x1b[<0;3;2m");
    settle(&tui);
    let words = osc52_sequence("beta\ngamma");
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains(&words)))
    );

    send_input(&terminal, &tui, "\x1b[<0;7;2M");
    send_input(&terminal, &tui, "\x1b[<0;7;2m");
    send_input(&terminal, &tui, "\x1b[<0;9;2M");
    send_input(&terminal, &tui, "\x1b[<0;9;2m");
    send_input(&terminal, &tui, "\x1b[<0;11;2M");
    send_input(&terminal, &tui, "\x1b[<0;11;2m");
    settle(&tui);
    let line = osc52_sequence("gamma delta");
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains(&line)))
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("ignores orphan selection events and cancels an active selection on focus loss")
// ---------------------------------------------------------------------

#[test]
fn ignores_orphan_selection_events_and_cancels_an_active_selection_on_focus_loss() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    let clipboard_write_count = || {
        terminal
            .events()
            .iter()
            .filter(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b]52;c;")))
            .count()
    };

    // A completed click leaves a zero-width anchor, but later orphaned
    // drag/release events must not extend it.
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<0;1;1m");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);
    assert_eq!(clipboard_write_count(), 0);

    // Losing focus also cancels a press whose matching release never arrived.
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[O");
    send_input(&terminal, &tui, "\x1b[I");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    send_input(&terminal, &tui, "\x1b[<0;4;2m");
    settle(&tui);
    assert_eq!(clipboard_write_count(), 0);
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b[?1004h")))
    );

    stop(&tui);
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b[?1004l")))
    );
}

// ---------------------------------------------------------------------
// it("auto-scrolls and extends a drag selection held at the viewport edge")
// ---------------------------------------------------------------------

#[test]
fn auto_scrolls_and_extends_a_drag_selection_held_at_the_viewport_edge() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = numbered_text(10);
    tui.add_child(content);
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 6);

    send_input(&terminal, &tui, "\x1b[<0;1;3M");
    send_input(&terminal, &tui, "\x1b[<32;1;1M");
    // The auto-scroll "interval" (50ms upstream) is driven by explicit
    // ticks: two periods elapse (upstream: 130ms real time).
    let base = Instant::now();
    tui.tick(base + Duration::from_millis(60));
    tui.tick(base + Duration::from_millis(120));
    settle(&tui);

    let selection_top = tui.viewport_top();
    assert!(
        selection_top < 6,
        "expected auto-scroll above row 6, got {selection_top}"
    );
    send_input(&terminal, &tui, "\x1b[<0;1;1m");
    settle(&tui);

    let mut selected_lines: Vec<String> = (0..(8 - selection_top))
        .map(|index| format!("line {}", selection_top + index + 1))
        .collect();
    selected_lines.push("l".to_string());
    let expected_clipboard_sequence = osc52_sequence(&selected_lines.join("\n"));
    assert!(terminal.events().iter().any(
        |event| matches!(event, VtEvent::Write(data) if data.contains(&expected_clipboard_sequence))
    ),);
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("snaps mouse selection to CJK, emoji, and combining grapheme boundaries")
// ---------------------------------------------------------------------

#[test]
fn snaps_mouse_selection_to_cjk_emoji_and_combining_grapheme_boundaries() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 2);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("A\u{754C}\u{1F642}e\u{0301}Z"));
    tui.start();
    settle(&tui);

    let wide_selection = osc52_sequence("\u{754C}\u{1F642}");
    send_input(&terminal, &tui, "\x1b[<0;3;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;1M");
    send_input(&terminal, &tui, "\x1b[<0;4;1m");
    settle(&tui);
    assert_eq!(
        terminal
            .events()
            .iter()
            .filter(|event| matches!(event, VtEvent::Write(data) if data.contains(&wide_selection)))
            .count(),
        1
    );

    send_input(&terminal, &tui, "\x1b[<0;5;1M");
    send_input(&terminal, &tui, "\x1b[<32;2;1M");
    send_input(&terminal, &tui, "\x1b[<0;2;1m");
    settle(&tui);
    assert_eq!(
        terminal
            .events()
            .iter()
            .filter(|event| matches!(event, VtEvent::Write(data) if data.contains(&wide_selection)))
            .count(),
        2
    );

    let combining_selection = osc52_sequence("e\u{0301}Z");
    send_input(&terminal, &tui, "\x1b[<0;6;1M");
    send_input(&terminal, &tui, "\x1b[<32;7;1M");
    send_input(&terminal, &tui, "\x1b[<0;7;1m");
    settle(&tui);
    assert!(
        terminal.events().iter().any(
            |event| matches!(event, VtEvent::Write(data) if data.contains(&combining_selection))
        )
    );

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("does not emit Kitty graphics commands or OSC 133 zones in iTerm2")
// ---------------------------------------------------------------------

/// Sets terminal capabilities and restores the cache on drop (upstream
/// `setCapabilities` / `resetCapabilitiesCache` try/finally); holds both
/// global-state locks: capabilities and the Kitty metadata registry are
/// process globals mutated by this module, the `terminal_image`/
/// `kitty_registry` suites and the main-screen suite (the Kitty image
/// cache itself is per TUI instance).
struct CapsGuard {
    _state: MutexGuard<'static, ()>,
    _image_state: MutexGuard<'static, ()>,
    _caps: MutexGuard<'static, ()>,
}

impl CapsGuard {
    fn lock_only() -> CapsGuard {
        let state = state_lock();
        let image_state = crate::terminal_image::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The shared caps lock keeps markdown/image/main-screen tests from
        // overwriting the capabilities this suite pinned.
        let caps = crate::terminal_image::TEST_CAPS_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        CapsGuard {
            _state: state,
            _image_state: image_state,
            _caps: caps,
        }
    }

    fn set(caps: TerminalCapabilities) -> CapsGuard {
        let guard = CapsGuard::lock_only();
        set_capabilities(caps);
        guard
    }

    fn iterm2() -> CapsGuard {
        CapsGuard::set(TerminalCapabilities {
            images: Some(ImageProtocol::ITerm2),
            true_color: true,
            hyperlinks: true,
        })
    }

    fn kitty() -> CapsGuard {
        CapsGuard::set(TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        })
    }
}

impl Drop for CapsGuard {
    fn drop(&mut self) {
        reset_capabilities_cache();
    }
}

#[test]
fn does_not_emit_kitty_graphics_commands_or_osc_133_zones_in_iterm2() {
    let _caps = CapsGuard::iterm2();
    let terminal = RecordingTerminal::new(20, 3);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (zones, _) = test_text(&["\x1b]133;B\x07\x1b]133;C\x07\x1b]133;A\x07content".to_string()]);
    tui.add_child(zones);
    tui.add_child(shared_component(Image::new(
        "AAAA",
        "image/png",
        ImageTheme {
            fallback_color: Box::new(|value| value.to_string()),
        },
        Some(ImageOptions {
            filename: Some("example.png".to_string()),
            ..ImageOptions::default()
        }),
        Some(ImageDimensions {
            width_px: 10.0,
            height_px: 10.0,
        }),
    )));
    tui.start();
    settle(&tui);
    stop(&tui);

    let events = terminal.events();
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b_G")))
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b]133;")))
    );
    assert!(
        events.iter().all(
            |event| !matches!(event, VtEvent::Write(data) if data.contains("\x1b]1337;File="))
        )
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("[Image:")))
    );
}

// ---------------------------------------------------------------------
// it("clears stale iTerm2 image placements when they leave the viewport")
// ---------------------------------------------------------------------

#[test]
fn clears_stale_iterm2_image_placements_when_they_leave_the_viewport() {
    let _caps = CapsGuard::iterm2();
    let terminal = RecordingTerminal::new(20, 3);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let image_line = "\x1b]1337;File=inline=1;width=2;height=auto:AAAA\x07";
    let (content, _) = test_text(&[
        image_line.to_string(),
        String::new(),
        String::new(),
        "after".to_string(),
        "more".to_string(),
        "end".to_string(),
    ]);
    tui.add_child(content);
    tui.start();
    settle(&tui);
    tui.scroll_to_top();
    settle(&tui);
    let event_count = terminal.events().len();

    tui.scroll_by(1);
    settle(&tui);
    assert!(
        terminal.events()[event_count..]
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b[2J")))
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("crops a Kitty image whose first line is above the viewport")
// ---------------------------------------------------------------------

#[test]
fn crops_a_kitty_image_whose_first_line_is_above_the_viewport() {
    // No capabilities override (like upstream); the guard serializes the
    // global Kitty metadata registry / image cache with the other suites.
    let _guard = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 3);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let image_id = 123u32;
    let image_line = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(2),
            rows: Some(3),
            image_id: Some(image_id),
            move_cursor: Some(false),
        },
    );
    register_kitty_image_metadata(KittyImageMetadata {
        image_id,
        columns: 2,
        rows: 3,
        width_px: 100.0,
        height_px: 100.0,
    });
    let (content, _) = test_text(&[
        "before".to_string(),
        image_line,
        String::new(),
        String::new(),
        "after".to_string(),
        "end".to_string(),
    ]);
    tui.add_child(content);
    tui.start();
    settle(&tui);

    assert_eq!(tui.viewport_top(), 3);
    assert!(terminal.events().iter().any(|event| matches!(
        event,
        VtEvent::Write(data) if data.contains("i=123") && data.contains("y=66,h=34,r=1")
    )));

    stop(&tui);
}

// ---------------------------------------------------------------------
// it("preserves fullscreen images in WezTerm") (#9169, `803f0e906`)
// ---------------------------------------------------------------------

/// #9169: WezTerm erases intersecting Kitty image cells when a later
/// EL clears a covered row, so frames that place images must separate
/// the row clears from the drawing pass. Text-only frames and other
/// terminals keep the interleaved `CUP + EL + line` form.
#[test]
fn separates_row_clears_from_drawing_for_wezterm_kitty_frames() {
    fn frame_output(wezterm: bool) -> String {
        let _caps = CapsGuard::kitty();
        let _wezterm_pane = EnvGuard::set("WEZTERM_PANE", wezterm.then_some("1"));
        // Hermetic: a host running the suite inside WezTerm sets
        // TERM_PROGRAM=WezTerm, which alone satisfies `is_wezterm_env()`.
        let _term_program = EnvGuard::set("TERM_PROGRAM", None);
        let terminal = RecordingTerminal::new(20, 4);
        let tui = TuiAltScreen::new(Box::new(terminal.clone()));
        let image_id = 321u32;
        let image_line = encode_kitty(
            "BBBB",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(2),
                image_id: Some(image_id),
                move_cursor: Some(false),
            },
        );
        register_kitty_image_metadata(KittyImageMetadata {
            image_id,
            columns: 2,
            rows: 2,
            width_px: 100.0,
            height_px: 100.0,
        });
        let (content, _) = test_text(&[
            "before".to_string(),
            image_line,
            String::new(),
            "after".to_string(),
        ]);
        tui.add_child(content);
        tui.start();
        settle(&tui);
        let output = terminal
            .events()
            .iter()
            .filter_map(|event| match event {
                VtEvent::Write(data) => Some(data.as_str()),
                _ => None,
            })
            .collect::<String>();
        stop(&tui);
        output
    }

    // WezTerm frame: every changed-row EL comes before any drawn line
    // (the clear pass runs first, then the draw pass without ELs).
    let wezterm_output = frame_output(true);
    let last_clear = wezterm_output
        .rfind("\x1b[2K")
        .expect("WezTerm kitty frame clears rows");
    let first_content = wezterm_output
        .find("before")
        .expect("frame draws the text row");
    assert!(
        last_clear < first_content,
        "all row clears precede drawing: {wezterm_output:?}"
    );
    // Two changed rows prove the clear pass groups the ELs together
    // (a clear immediately followed by the next row's CUP).
    assert!(
        wezterm_output.contains("\x1b[2K\x1b[2;1H"),
        "clears are grouped before drawing: {wezterm_output:?}"
    );

    // Non-WezTerm frame: the interleaved CUP + EL + line form is kept
    // (a row's EL lands after earlier rows' content).
    let other_output = frame_output(false);
    let first_content = other_output
        .find("before")
        .expect("frame draws the text row");
    assert!(
        other_output[first_content..].contains("\x1b[2K"),
        "non-WezTerm frames keep interleaved clears: {other_output:?}"
    );
}

/// #12010 (tui-alt-screen.test.ts "keeps uploaded Kitty images across a
/// full redraw" @ fb0fe823): Kitty frees image data without placements
/// on ED 2, so a full redraw that deleted placements and then cleared the
/// screen left placement-only reuse pointing at nothing — fullscreen
/// images disappeared after a resize. The redraw re-places (`a=p`) the
/// uploaded image and writes neither a transmission nor `\x1b[2J`.
#[test]
fn full_redraw_keeps_uploaded_kitty_images() {
    let _caps = CapsGuard::kitty();
    let _wezterm_pane = EnvGuard::set("WEZTERM_PANE", None);
    let _term_program = EnvGuard::set("TERM_PROGRAM", None);
    let terminal = RecordingTerminal::new(20, 6);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let image_id = 12010u32;
    let image_line = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(2),
            rows: Some(3),
            image_id: Some(image_id),
            move_cursor: Some(false),
        },
    );
    register_kitty_image_metadata(KittyImageMetadata {
        image_id,
        columns: 2,
        rows: 3,
        width_px: 100.0,
        height_px: 100.0,
    });
    let (root, root_lines) = test_text(&[
        "before".to_string(),
        image_line.clone(),
        String::new(),
        String::new(),
        "after".to_string(),
    ]);
    tui.set_layout_root(Some(root));
    tui.start();
    settle(&tui);
    let event_count = terminal.events().len();

    terminal.resize(20, 8);
    // KI-05: wait (bounded) for the resize frame's redraw instead of
    // trusting one `settle` — under load it landed on a later tick.
    settle_until_written_after(&tui, &terminal, event_count);
    let redraw_writes: String = terminal.events()[event_count..]
        .iter()
        .filter_map(|event| match event {
            VtEvent::Write(data) => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        redraw_writes.contains("\x1b_Ga=p,q=2"),
        "placement-only reuse after the resize: {redraw_writes:?}"
    );
    assert!(
        !redraw_writes.contains("\x1b_Ga=T"),
        "no re-transmission: {redraw_writes:?}"
    );
    assert!(
        !redraw_writes.contains("\x1b[2J"),
        "no screen clear: {redraw_writes:?}"
    );
    set_lines(&root_lines, &[]);
    tui.request_render(false);
    settle(&tui);
}

// tui-alt-screen.test.ts: "redraws WezTerm Kitty images after writes to
// covered rows" (#10319, 672000c80): a scrollbar update below an
// unchanged image anchor must redraw the image.
#[test]
fn redraws_wezterm_kitty_images_after_writes_to_covered_rows() {
    let _caps = CapsGuard::kitty();
    let _wezterm_pane = EnvGuard::set("WEZTERM_PANE", Some("1"));
    let _term_program = EnvGuard::set("TERM_PROGRAM", None);
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let image_id = 10319u32;
    let image_line = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(2),
            rows: Some(3),
            image_id: Some(image_id),
            move_cursor: Some(false),
        },
    );
    register_kitty_image_metadata(KittyImageMetadata {
        image_id,
        columns: 2,
        rows: 3,
        width_px: 100.0,
        height_px: 100.0,
    });
    let (root, root_lines) = test_text(&[
        image_line.clone(),
        String::new(),
        String::new(),
        "after".to_string(),
    ]);
    tui.set_layout_root(Some(root));
    tui.start();
    settle(&tui);
    let event_count = terminal.events().len();

    // A write to a row COVERED by the image placement (row 0 covers rows
    // 0..3) while the anchor line itself is unchanged: only the
    // covered-row scan can trigger the redraw.
    set_lines(
        &root_lines,
        &[
            image_line,
            "changed".to_string(),
            String::new(),
            "after".to_string(),
        ],
    );
    tui.request_render(false);
    settle(&tui);
    let redraw_writes: String = terminal.events()[event_count..]
        .iter()
        .filter_map(|event| match event {
            VtEvent::Write(data) => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert!(redraw_writes.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
    let placement_index = redraw_writes
        .find("\x1b_Ga=p,q=2")
        .unwrap_or_else(|| panic!("placement-only redraw expected: {redraw_writes:?}"));
    let changed_index = redraw_writes
        .find("changed")
        .unwrap_or_else(|| unreachable!("changed row expected"));
    assert!(
        placement_index > changed_index,
        "images are drawn last: {redraw_writes:?}"
    );
    assert!(!redraw_writes.contains("\x1b_Ga=T"));
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("reuses moved Kitty images without dropping HStack siblings")
// ---------------------------------------------------------------------

#[test]
fn reuses_moved_kitty_images_without_dropping_h_stack_siblings() {
    let _caps = CapsGuard::kitty();
    let terminal = RecordingTerminal::new(20, 6);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (label, label_handle) = test_text(&["left".to_string()]);
    let image = shared_component(Image::new(
        "A".repeat(8192),
        "image/png",
        ImageTheme {
            fallback_color: Box::new(|value| value.to_string()),
        },
        None,
        Some(ImageDimensions {
            width_px: 100.0,
            height_px: 100.0,
        }),
    ));
    let (header, header_handle) = test_text(&["header".to_string()]);
    let row = shared_component(HStack::new(
        vec![
            StackChild::Entry(
                label,
                StackEntryOptions {
                    basis: Some(Basis::Fixed(10.0)),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                image,
                StackEntryOptions {
                    basis: Some(Basis::Fixed(10.0)),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                header,
                StackEntryOptions {
                    basis: Some(Basis::Auto),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                row,
                StackEntryOptions {
                    basis: Some(Basis::Fixed(4.0)),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b_Ga=T")))
    );

    let event_count = terminal.events().len();
    set_lines(&label_handle, &["changed".to_string()]);
    set_lines(
        &header_handle,
        &["header".to_string(), "second".to_string()],
    );
    tui.request_render(false);
    settle(&tui);
    let redraw_writes: String = terminal.events()[event_count..]
        .iter()
        .filter_map(|event| match event {
            VtEvent::Write(data) => Some(data.as_str()),
            _ => None,
        })
        .collect();
    let placement_index = redraw_writes.find("\x1b_Ga=p,q=2").unwrap_or_else(|| {
        panic!(
            "placement-only redraw expected; a=T retransmit: {}, probe: {:?}",
            redraw_writes.contains("\x1b_Ga=T"),
            crate::kitty_registry::retransmit_probe_log(),
        )
    });
    assert!(redraw_writes.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
    let changed_index = redraw_writes
        .find("changed")
        .unwrap_or_else(|| unreachable!("sibling text expected"));
    assert!(placement_index > changed_index);
    assert!(!redraw_writes.contains("\x1b_Ga=T"));
    assert!(
        redraw_writes.len() < 2000,
        "expected placement-only redraw, got {} bytes",
        redraw_writes.len()
    );
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.trim_end() == "changed")
    );
    stop(&tui);
}

/// KI-17: the uploaded-image cache belongs to this TUI instance. Another
/// instance starting (or stopping) between two of its frames used to wipe
/// the process-global cache, and the moved image was re-transmitted
/// instead of reused placement-only — under parallel test load, or with
/// two fullscreen surfaces in one process.
#[test]
fn another_instance_starting_between_frames_does_not_retransmit() {
    let _caps = CapsGuard::kitty();
    let terminal = RecordingTerminal::new(20, 6);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (label, label_handle) = test_text(&["left".to_string()]);
    let image = shared_component(Image::new(
        "A".repeat(8192),
        "image/png",
        ImageTheme {
            fallback_color: Box::new(|value| value.to_string()),
        },
        None,
        Some(ImageDimensions {
            width_px: 100.0,
            height_px: 100.0,
        }),
    ));
    let (header, header_handle) = test_text(&["header".to_string()]);
    let row = shared_component(HStack::new(
        vec![
            StackChild::Entry(
                label,
                StackEntryOptions {
                    basis: Some(Basis::Fixed(10.0)),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                image,
                StackEntryOptions {
                    basis: Some(Basis::Fixed(10.0)),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                header,
                StackEntryOptions {
                    basis: Some(Basis::Auto),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                row,
                StackEntryOptions {
                    basis: Some(Basis::Fixed(4.0)),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b_Ga=T")))
    );

    // A second fullscreen surface starts and stops between the frames.
    let other_terminal = RecordingTerminal::new(20, 4);
    let other = TuiAltScreen::new(Box::new(other_terminal.clone()));
    other.start();
    stop(&other);

    let event_count = terminal.events().len();
    set_lines(&label_handle, &["changed".to_string()]);
    set_lines(
        &header_handle,
        &["header".to_string(), "second".to_string()],
    );
    tui.request_render(false);
    settle(&tui);
    let redraw_writes: String = terminal.events()[event_count..]
        .iter()
        .filter_map(|event| match event {
            VtEvent::Write(data) => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        redraw_writes.contains("\x1b_Ga=p,q=2"),
        "placement-only redraw expected; a=T retransmit: {}, probe: {:?}",
        redraw_writes.contains("\x1b_Ga=T"),
        crate::kitty_registry::retransmit_probe_log()
    );
    assert!(
        !redraw_writes.contains("\x1b_Ga=T"),
        "another instance's start must not wipe this instance's uploads"
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("retains recently offscreen Kitty images for placement-only reuse")
// ---------------------------------------------------------------------

#[test]
fn retains_recently_offscreen_kitty_images_for_placement_only_reuse() {
    let _caps = CapsGuard::kitty();
    let terminal = RecordingTerminal::new(20, 1);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let image_id = 321u32;
    let image_line = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(2),
            rows: Some(1),
            image_id: Some(image_id),
            move_cursor: Some(false),
        },
    );
    register_kitty_image_metadata(KittyImageMetadata {
        image_id,
        columns: 2,
        rows: 1,
        width_px: 100.0,
        height_px: 50.0,
    });
    let (content, _) = test_text(&[image_line, "after".to_string()]);
    tui.set_layout_root(Some(shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            primary: true,
            ..ScrollViewOptions::default()
        },
    ))));
    tui.start();
    settle(&tui);
    assert!(
        terminal
            .events()
            .iter()
            .any(|event| matches!(event, VtEvent::Write(data) if data.contains("\x1b_Ga=T")))
    );

    let event_count = terminal.events().len();
    tui.scroll_by(1);
    settle(&tui);
    tui.scroll_by(-1);
    settle(&tui);
    let reentry_writes: String = terminal.events()[event_count..]
        .iter()
        .filter_map(|event| match event {
            VtEvent::Write(data) => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        reentry_writes.contains("\x1b_Ga=p,q=2"),
        "expected placement-only reentry; retransmits a=T: {}; probe: {:?}",
        reentry_writes.contains("\x1b_Ga=T"),
        crate::kitty_registry::retransmit_probe_log(),
    );
    assert!(!reentry_writes.contains("\x1b_Ga=T"));
    assert!(!reentry_writes.contains(&format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\")));
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("evicts the least recently visible Kitty image when the cache is full")
// ---------------------------------------------------------------------

#[test]
fn evicts_the_least_recently_visible_kitty_image_when_the_cache_is_full() {
    let _caps = CapsGuard::kitty();
    let terminal = RecordingTerminal::new(20, 1);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let first_image_id = 500u32;
    let image_lines: Vec<String> = (0..18)
        .map(|index| {
            let image_id = first_image_id + index;
            register_kitty_image_metadata(KittyImageMetadata {
                image_id,
                columns: 2,
                rows: 1,
                width_px: 100.0,
                height_px: 50.0,
            });
            encode_kitty(
                "AAAA",
                &KittyEncodeOptions {
                    columns: Some(2),
                    rows: Some(1),
                    image_id: Some(image_id),
                    move_cursor: Some(false),
                },
            )
        })
        .collect();
    let (content, _) = test_text(&image_lines);
    tui.set_layout_root(Some(shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            primary: true,
            ..ScrollViewOptions::default()
        },
    ))));
    tui.start();
    settle(&tui);
    for _ in 1..image_lines.len() {
        tui.scroll_by(1);
        settle(&tui);
    }
    assert!(terminal.events().iter().any(|event| matches!(
            event,
            VtEvent::Write(data) if data.contains(&format!("\x1b_Ga=d,d=I,i={first_image_id},q=2\x1b\\"))
        )));

    let event_count = terminal.events().len();
    tui.scroll_to_top();
    settle(&tui);
    let reentry_writes: String = terminal.events()[event_count..]
        .iter()
        .filter_map(|event| match event {
            VtEvent::Write(data) => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert!(reentry_writes.contains("\x1b_Ga=T"));
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("evicts offscreen Kitty images when decoded raster memory exceeds the cache quota")
// ---------------------------------------------------------------------

#[test]
fn evicts_offscreen_kitty_images_when_decoded_raster_memory_exceeds_the_cache_quota() {
    let _caps = CapsGuard::kitty();
    let terminal = RecordingTerminal::new(20, 1);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let first_image_id = 600u32;
    let image_lines: Vec<String> = (0..4)
        .map(|index| {
            let image_id = first_image_id + index;
            register_kitty_image_metadata(KittyImageMetadata {
                image_id,
                columns: 2,
                rows: 1,
                width_px: 3840.0,
                height_px: 2160.0,
            });
            encode_kitty(
                "AAAA",
                &KittyEncodeOptions {
                    columns: Some(2),
                    rows: Some(1),
                    image_id: Some(image_id),
                    move_cursor: Some(false),
                },
            )
        })
        .collect();
    let (content, _) = test_text(&image_lines);
    tui.set_layout_root(Some(shared_component(ScrollView::new(
        content,
        ScrollViewOptions {
            primary: true,
            ..ScrollViewOptions::default()
        },
    ))));
    tui.start();
    settle(&tui);
    for _ in 1..image_lines.len() {
        tui.scroll_by(1);
        settle(&tui);
    }
    assert!(terminal.events().iter().any(|event| matches!(
            event,
            VtEvent::Write(data) if data.contains(&format!("\x1b_Ga=d,d=I,i={first_image_id},q=2\x1b\\"))
        )));
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("stacks flash messages and collapses them as they expire")
// ---------------------------------------------------------------------

#[test]
fn stacks_flash_messages_and_collapses_them_as_they_expire() {
    // Serialized with the other global-state tests (capabilities,
    // kitty metadata/image caches are process globals).
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("one\ntwo\nthree\nfour"));
    tui.start();
    settle(&tui);

    tui.flash("First", Some(80));
    tui.flash("Second", Some(500));
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport[0].ends_with(" First "));
    assert!(viewport[1].ends_with(" Second "));

    // Upstream waits 100ms real time; the flash expiry deadline is
    // driven by an explicit tick.
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(100));
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport[0].ends_with(" Second "));
    assert!(!viewport.iter().any(|line| line.contains("First")));

    stop(&tui);
}

// ---------------------------------------------------------------------
// V14-14: component mouse dispatch + click synthesis + fix family
// (`71026970a`, `2470ea440`, `83aed2ba5`, `1ac6128e6`, `9841914c7`,
// `374e56e55`, `2e4d23959`, `4a879dd75`)
// ---------------------------------------------------------------------

/// (label, event type, x, click count) entries recorded by `MouseSpy`.
type MouseSpyLog = Arc<Mutex<Vec<(&'static str, TuiMouseEventType, u32, Option<u32>)>>>;

/// Component recording mouse events into a shared log; answers with a
/// fixed result table keyed by event type.
struct MouseSpy {
    label: &'static str,
    results: Vec<(TuiMouseEventType, TuiMouseEventResult)>,
    log: MouseSpyLog,
}

impl Component for MouseSpy {
    fn render(&self, _width: usize) -> Vec<String> {
        vec![format!("{} row", self.label)]
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        lock_shared(&self.log).push((
            self.label,
            event.event_type,
            event.x as u32,
            event.click_count,
        ));
        self.results
            .iter()
            .find(|(event_type, _)| *event_type == event.event_type)
            .map(|(_, result)| TuiMouseHandlerResult::Event(*result))
    }
}

fn press_result() -> TuiMouseEventResult {
    TuiMouseEventResult {
        handled: true,
        focus: true,
        ..Default::default()
    }
}

fn click_result() -> TuiMouseEventResult {
    TuiMouseEventResult {
        handled: true,
        ..Default::default()
    }
}

/// Decode the last OSC 52 clipboard write from the terminal output.
fn last_osc52_clipboard(terminal: &RecordingTerminal) -> Option<String> {
    let mut last = None;
    for event in terminal.events() {
        if let VtEvent::Write(data) = event {
            let data: String = data.clone();
            if let Some(start) = data.find("\x1b]52;c;") {
                let payload = &data[start + 7..];
                if let Some(end) = payload.find('\x07')
                    && let Ok(bytes) =
                        base64::engine::general_purpose::STANDARD.decode(&payload[..end])
                {
                    last = Some(String::from_utf8(bytes).unwrap_or_default());
                }
            }
        }
    }
    last
}

#[test]
fn gesture_press_release_same_cell_synthesizes_click_with_count() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    // A component that handles presses (e.g. a list row) and clicks.
    tui.add_child(shared_component(MouseSpy {
        label: "spy",
        results: vec![
            (TuiMouseEventType::Press, press_result()),
            (TuiMouseEventType::Click, click_result()),
        ],
        log: Arc::clone(&log),
    }));
    tui.start();
    settle(&tui);

    // Single press+release on the same cell: press handled → gesture
    // path; release synthesizes click 1 (tui-alt-screen.ts:895-905).
    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<0;2;1m");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        events
            .iter()
            .any(|(label, event_type, x, count)| *label == "spy"
                && *event_type == TuiMouseEventType::Click
                && *x == 1
                && *count == Some(1)),
        "events: {events:?}"
    );

    // Immediate second press+release on the same cell: click 2.
    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<0;2;1m");
    settle(&tui);
    let events = lock_shared(&log).clone();
    let clicks: Vec<_> = events
        .iter()
        .filter(|(label, event_type, _, _)| {
            *label == "spy" && *event_type == TuiMouseEventType::Click
        })
        .collect();
    assert_eq!(clicks.len(), 2, "events: {events:?}");
    assert_eq!(clicks[0].3, Some(1));
    assert_eq!(clicks[1].3, Some(2), "double click counts up");

    stop(&tui);
}

#[test]
fn gesture_release_after_movement_does_not_synthesize_click() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    tui.add_child(shared_component(MouseSpy {
        label: "spy",
        results: vec![(TuiMouseEventType::Press, press_result())],
        log: Arc::clone(&log),
    }));
    tui.start();
    settle(&tui);

    // Press at (2,1), drag to (5,1), release there: moved → no click.
    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<32;5;1M");
    send_input(&terminal, &tui, "\x1b[<0;5;1m");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        !events
            .iter()
            .any(|(_, event_type, _, _)| *event_type == TuiMouseEventType::Click),
        "no click after movement: {events:?}"
    );
    // The drag and release were still routed to the press target.
    assert!(
        events
            .iter()
            .any(|(_, event_type, x, _)| *event_type == TuiMouseEventType::Drag && *x == 4),
        "drag re-dispatched to press target: {events:?}"
    );

    stop(&tui);
}

#[test]
fn selection_release_same_cell_synthesizes_click_for_components() {
    // The second click-synthesis point (tui-alt-screen.ts:1324-1336):
    // press fell through to screen selection (component ignores press),
    // and the release synthesizes a click for the MouseRegion-style
    // handler.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    tui.add_child(shared_component(MouseSpy {
        label: "region",
        results: vec![(TuiMouseEventType::Click, click_result())],
        log: Arc::clone(&log),
    }));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    send_input(&terminal, &tui, "\x1b[<0;2;1m");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        events
            .iter()
            .any(|(label, event_type, _, _)| *label == "region"
                && *event_type == TuiMouseEventType::Click),
        "selection release synthesizes click: {events:?}"
    );
    // The click result clears the selection instead of copying it (no
    // OSC 52 write for an empty selection anyway — assert no clipboard).
    assert_eq!(last_osc52_clipboard(&terminal), None);

    stop(&tui);
}

#[test]
fn captured_component_receives_subsequent_events_without_hit_test() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    // Captures on press (tui.ts:50, tui-alt-screen.ts:836-837).
    tui.add_child(shared_component(MouseSpy {
        label: "capturer",
        results: vec![
            (
                TuiMouseEventType::Press,
                TuiMouseEventResult {
                    handled: true,
                    capture: true,
                    ..Default::default()
                },
            ),
            (TuiMouseEventType::Click, click_result()),
        ],
        log: Arc::clone(&log),
    }));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;2;1M");
    // Move off the component: capture routing still delivers the move.
    send_input(&terminal, &tui, "\x1b[<35;10;3M");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        events
            .iter()
            .any(|(label, event_type, _, _)| *label == "capturer"
                && *event_type == TuiMouseEventType::Move),
        "capture routes off-target moves: {events:?}"
    );

    stop(&tui);
}

#[test]
fn overlay_hit_consumes_and_hit_without_result_blocks_layout() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    // Layout child: claims presses (must NOT receive overlay-area hits).
    tui.add_child(shared_component(MouseSpy {
        label: "layout",
        results: vec![
            (TuiMouseEventType::Press, press_result()),
            (TuiMouseEventType::Click, click_result()),
        ],
        log: Arc::clone(&log),
    }));
    tui.start();
    settle(&tui);

    // Overlay WITHOUT a handler (hit-but-no-result must still block the
    // layout dispatch, tui.ts:846-847).
    tui.show_overlay(
        text("overlay content"),
        Some(OverlayOptions {
            width: Some(SizeValue::Absolute(16)),
            row: Some(SizeValue::Absolute(0)),
            col: Some(SizeValue::Absolute(2)),
            ..Default::default()
        }),
    );
    settle(&tui);

    // Press inside the overlay: the layout spy must not see it.
    send_input(&terminal, &tui, "\x1b[<0;4;1M");
    send_input(&terminal, &tui, "\x1b[<0;4;1m");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        !events.iter().any(|(label, _, _, _)| *label == "layout"),
        "overlay hit blocks layout dispatch: {events:?}"
    );

    stop(&tui);
}

/// v1.2.0: in fullscreen mode the hardware cursor replaces the focused
/// fake cursor (the unfocused reverse-video path is covered by the main
/// screen test).
#[test]
fn hardware_cursor_suppresses_the_focused_fake_cursor_in_fullscreen() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(40, 10);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        Some(true),
        None,
        TuiAltScreenOptions::default(),
    );
    let (component, handle) = test_text(&[format!(
        "left{}{}right",
        CURSOR_MARKER,
        render_fake_cursor("Z")
    )]);
    tui.add_child(component.clone());
    tui.set_focus(Some(component));
    tui.start();
    settle(&tui);
    let writes = terminal.get_writes();
    assert!(
        !writes.contains(FAKE_CURSOR_START),
        "markers resolved: {writes:?}"
    );
    assert!(!writes.contains("\x1b[7mZ"), "no double cursor: {writes:?}");
    assert!(writes.contains("leftZright"), "text stays: {writes:?}");

    let _ = handle;
    stop(&tui);
}

#[test]
fn overlay_handler_receives_clicks_and_focused_overlay_defers_page_keys() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (transcript, handle) = numbered_text(20);
    tui.add_child(transcript);
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    let overlay = shared_component(MouseSpy {
        label: "overlay",
        results: vec![
            (TuiMouseEventType::Press, press_result()),
            (TuiMouseEventType::Click, click_result()),
        ],
        log: Arc::clone(&log),
    });
    tui.start();
    settle(&tui);
    let before_top = tui.viewport_top();
    assert_eq!(before_top, 16, "follows the end of 20 lines");

    let _overlay_handle = tui.show_overlay(
        overlay,
        Some(OverlayOptions {
            width: Some(SizeValue::Absolute(16)),
            row: Some(SizeValue::Absolute(0)),
            col: Some(SizeValue::Absolute(2)),
            ..Default::default()
        }),
    );
    settle(&tui);
    // showOverlay focuses the overlay → isOverlayFocused (FR-G).
    assert!(tui.lock_inner().base.is_overlay_focused());

    // Click inside the overlay reaches its handler (dispatch order:
    // overlay before layout).
    send_input(&terminal, &tui, "\x1b[<0;4;1M");
    send_input(&terminal, &tui, "\x1b[<0;4;1m");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        events
            .iter()
            .any(|(label, event_type, _, _)| *label == "overlay"
                && *event_type == TuiMouseEventType::Click),
        "overlay handler receives click: {events:?}"
    );

    // #10769: unconsumed wheel events still scroll the transcript while
    // an overlay holds focus (the overlay only gets what it consumes).
    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    let after_wheel = tui.viewport_top();
    assert!(
        after_wheel < before_top,
        "focused overlay does not block wheel scrolling: {after_wheel} vs {before_top}"
    );
    // Page keys still defer to the focused overlay.
    send_input(&terminal, &tui, "\x1b[5~");
    settle(&tui);
    assert_eq!(
        tui.viewport_top(),
        after_wheel,
        "focused overlay defers PageUp"
    );

    // Closing the overlay restores viewport scrolling.
    _overlay_handle.hide();
    settle(&tui);
    assert!(!tui.lock_inner().base.is_overlay_focused());
    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    assert_eq!(tui.viewport_top(), after_wheel - 1);
    let _ = handle;

    stop(&tui);
}

#[test]
fn sgr_release_button_three_completes_selection() {
    // FR-C (83aed2ba5 #7963): terminals reporting the generic release
    // code (button bits 3) must complete the selection. Old behavior
    // rejected the release, leaving the press active.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    // Release with button code 3 (the "no button" release).
    send_input(&terminal, &tui, "\x1b[<3;4;2m");
    settle(&tui);

    assert_eq!(
        last_osc52_clipboard(&terminal),
        Some("alpha\nbeta".to_string())
    );
    // The gesture fully ended: a following motion is ignored.
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    settle(&tui);
    assert_eq!(
        last_osc52_clipboard(&terminal),
        Some("alpha\nbeta".to_string()),
        "no second copy for orphan motion"
    );

    stop(&tui);
}

#[test]
fn double_click_word_selection_joins_slash_and_dash() {
    // FR-D (1ac6128e6 #7746): "foo/bar-baz" double-click selects the
    // whole path+kebab token via the joiner segments.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(30, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("foo/bar-baz qux"));
    tui.start();
    settle(&tui);

    // Double-click the "bar" part: both clicks land inside the joined
    // token; the selection covers "foo/bar-baz" (col 0..11).
    send_input(&terminal, &tui, "\x1b[<0;7;1M");
    send_input(&terminal, &tui, "\x1b[<0;7;1m");
    send_input(&terminal, &tui, "\x1b[<0;7;1M");
    send_input(&terminal, &tui, "\x1b[<0;7;1m");
    settle(&tui);
    assert_eq!(
        last_osc52_clipboard(&terminal),
        Some("foo/bar-baz".to_string()),
        "joiners glue the word-like segments"
    );

    stop(&tui);
}

#[test]
fn double_click_word_selection_matrix() {
    // FR-D edge matrix: plain words, mixed "a/b-c", punctuation
    // separators (not joiners), and leading/trailing joiners.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(40, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("a/b-c foo,bar -lead tail- 你好"));
    tui.start();
    settle(&tui);

    let click_at = |col: usize| {
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1M", c = col + 1));
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1m", c = col + 1));
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1M", c = col + 1));
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1m", c = col + 1));
    };

    // Layout: "a/b-c foo,bar -lead tail- 你好"
    //           01234 5 6..12 13 14..18 19 20..24 25 26 27

    // "a/b-c" (cols 0..4): whole token.
    click_at(2);
    assert_eq!(last_osc52_clipboard(&terminal), Some("a/b-c".to_string()));

    // "foo,bar": comma is not a joiner — only "foo".
    click_at(7);
    assert_eq!(last_osc52_clipboard(&terminal), Some("foo".to_string()));

    // "-lead" (cols 14..18): the space before it is not selectable, so
    // the token does not glue to "foo,bar" — but its own leading "-"
    // joiner glues to "lead" → "-lead" whole.
    click_at(15);
    assert_eq!(last_osc52_clipboard(&terminal), Some("-lead".to_string()));

    // "tail-" (cols 20..24): trailing joiner stays attached.
    click_at(22);
    assert_eq!(last_osc52_clipboard(&terminal), Some("tail-".to_string()));

    // CJK (cols 26..27): each Han char is its own word-like segment
    // (no joiners).
    click_at(26);
    assert_eq!(last_osc52_clipboard(&terminal), Some("你".to_string()));

    stop(&tui);
}

#[test]
fn double_click_hiragana_run_selects_whole_run() {
    // D-093 refinement: Intl.Segmenter keeps Hiragana runs whole; the
    // selection path merges the per-character UAX #29 segments
    // (`merge_hiragana_runs`), so a double-click over hiragana selects
    // the run like the upstream terminal.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(30, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("こんにちは世界"));
    tui.start();
    settle(&tui);

    let click_at = |col: usize| {
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1M", c = col + 1));
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1m", c = col + 1));
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1M", c = col + 1));
        send_input(&terminal, &tui, &format!("\x1b[<0;{c};1m", c = col + 1));
    };
    // The hiragana run こんにちは (columns 0..9, two columns per char)
    // selects whole; the Han part (columns 10..13) stays per-character.
    click_at(2);
    assert_eq!(
        last_osc52_clipboard(&terminal),
        Some("こんにちは".to_string())
    );
    click_at(10);
    assert_eq!(last_osc52_clipboard(&terminal), Some("世".to_string()));

    stop(&tui);
}

#[test]
fn vscode_term_program_suppresses_right_click_paste() {
    // FR-F (374e56e55 #8186): VS Code's terminal handles right-click
    // paste itself; rpi must not double-paste under TERM_PROGRAM=vscode.
    let _caps = CapsGuard::lock_only();
    // #12406: Tabby pastes on right click itself too.
    for (term_program, expect_paste) in [
        (Some(Some("vscode".to_string())), false),
        (Some(Some("VSCode".to_string())), false),
        (Some(Some("Tabby".to_string())), false),
        (Some(Some("code.cmd".to_string())), true),
        (Some(None), true),
        (None, true),
    ] {
        let pasted = Arc::new(AtomicBool::new(false));
        let pasted_flag = Arc::clone(&pasted);
        let terminal = RecordingTerminal::new(20, 4);
        let tui = TuiAltScreen::with_options(
            Box::new(terminal.clone()),
            None,
            None,
            TuiAltScreenOptions {
                win32_override: Some(true),
                on_right_click_paste: Some(Arc::new(move || {
                    pasted_flag.store(true, Ordering::SeqCst);
                })),
                term_program_override: term_program.clone(),
                ..Default::default()
            },
        );
        tui.add_child(text("content"));
        tui.start();
        settle(&tui);
        send_input(&terminal, &tui, "\x1b[<2;3;2M");
        settle(&tui);
        assert_eq!(
            pasted.load(Ordering::SeqCst),
            expect_paste,
            "TERM_PROGRAM={term_program:?}"
        );
        stop(&tui);
    }
}

#[test]
fn focus_out_without_selection_does_not_render() {
    // FR-H (4a879dd75 #7892): clearing empty selection state on focus
    // loss must not request a render.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);
    let writes_before = terminal.events().len();

    send_input(&terminal, &tui, "\x1b[O");
    settle(&tui);
    assert_eq!(
        terminal.events().len(),
        writes_before,
        "no render output for an empty selection"
    );

    stop(&tui);
}

#[test]
fn focus_out_with_active_selection_renders_once() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("alpha\nbeta\ngamma\ndelta"));
    tui.start();
    settle(&tui);

    // Non-empty active selection: press + drag (selection visible).
    send_input(&terminal, &tui, "\x1b[<0;1;1M");
    send_input(&terminal, &tui, "\x1b[<32;4;2M");
    settle(&tui);
    let writes_before = terminal.events().len();
    // Still press-active (no release yet) → hadActiveSelection.
    send_input(&terminal, &tui, "\x1b[O");
    settle(&tui);
    assert!(
        terminal.events().len() > writes_before,
        "non-empty selection cleared on focus loss renders"
    );
    // The selection is gone: the next release-less motion copies
    // nothing new.
    assert_eq!(
        last_osc52_clipboard(&terminal),
        None,
        "selection dropped without a release copy"
    );

    stop(&tui);
}

#[test]
fn wheel_events_reach_layout_components() {
    // SelectList-style wheel handling inside the layout
    // (71026970a): the wheel dispatches to components (implicit-document
    // hit-test) before the viewport fallback; a handled wheel stops the
    // viewport routing.
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let log: MouseSpyLog = Arc::new(Mutex::new(Vec::new()));
    // The spy is the whole document (1 row) — the wheel over it is
    // dispatched to it and handled, so routeWheel never runs.
    tui.add_child(shared_component(MouseSpy {
        label: "wheel",
        results: vec![(
            TuiMouseEventType::Wheel,
            TuiMouseEventResult {
                handled: true,
                ..Default::default()
            },
        )],
        log: Arc::clone(&log),
    }));
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 0);

    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    let events = lock_shared(&log).clone();
    assert!(
        events
            .iter()
            .any(|(label, event_type, _, _)| *label == "wheel"
                && *event_type == TuiMouseEventType::Wheel),
        "wheel dispatched to components: {events:?}"
    );
    assert_eq!(
        tui.viewport_top(),
        0,
        "no viewport scroll for a handled wheel"
    );

    stop(&tui);
}
/// Char (column) index of `needle` in `line` (JS `indexOf` returns a
/// UTF-16 unit index; these tests need columns, not byte offsets).
fn column_of(line: &str, needle: &str) -> i32 {
    let byte = line.find(needle).expect("needle in line");
    line[..byte].chars().count() as i32
}

fn column_of_last(line: &str, needle: &str) -> i32 {
    let byte = line.rfind(needle).expect("needle in line");
    line[..byte].chars().count() as i32
}

// ---------------------------------------------------------------------
// V14-15: fullscreen transcript search (00121ed99 / 7d399e7be /
// 2d4116333) and scrollToEndIndicator (79680533c)
// ---------------------------------------------------------------------

/// Upstream test layout: `ScrollView(follow: "end", primary)` over the
/// transcript, docked above a fixed editor/footer VStack, on a TUI built
/// with `options`.
fn transcript_with_dock(
    lines: Vec<String>,
    options: TuiAltScreenOptions,
    columns: usize,
    rows: usize,
) -> (SharedComponent, TuiAltScreen, VirtualTerminal) {
    let terminal = VirtualTerminal::new(columns, rows);
    let tui = TuiAltScreen::with_options(Box::new(terminal.clone()), None, None, options);
    let transcript = shared_component(ScrollView::new(
        shared_component(TestText {
            lines: Arc::new(Mutex::new(lines)),
        }),
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    let dock = shared_component(VStack::new(
        vec![
            StackChild::Component(text("editor")),
            StackChild::Component(text("footer")),
        ],
        StackOptions::default(),
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                dock,
                StackEntryOptions {
                    basis: Some(Basis::Auto),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    (transcript, tui, terminal)
}

// it("renders transcript search with a muted placeholder and right-aligned
// controls") (tui-alt-screen.test.ts:553)
#[test]
fn search_component_renders_placeholder_and_right_aligned_controls() {
    let _caps = CapsGuard::lock_only();
    let query_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&query_log);
    let component = AltScreenSearchComponent::new(
        Arc::new(move |query: &str| {
            lock_shared(&log).push(query.to_string());
        }),
        None,
    );
    let rendered = Component::render(&component, 48);
    let lines: Vec<String> = rendered
        .iter()
        .map(|l| strip_terminal_sequences(l))
        .collect();

    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|line| visible_width(line) == 48));
    assert!(lines[0].starts_with('┌') && lines[0].ends_with('┐'));
    assert_eq!(
        lines[1],
        format!("│ {:<width$} │", "Find in transcript", width = 44)
    );
    assert!(rendered[1].contains("\x1b[2m"));
    assert_eq!(
        lines[2]
            .trim_start_matches('└')
            .trim_end_matches('┘')
            .trim_matches('─'),
        " ↑ Shift+Enter · ↓ Enter "
    );
    let controls = lines[2].clone();
    let arrow_col = column_of(&controls, "↑");
    assert_eq!(
        component.get_navigation_direction_at(2, arrow_col),
        Some(-1)
    );
    let shift_enter = column_of(&controls, "Shift+Enter");
    assert_eq!(
        component.get_navigation_direction_at(2, shift_enter + 5),
        Some(-1)
    );
    let separator = column_of(&controls, "·");
    assert_eq!(component.get_navigation_direction_at(2, separator), None);
    let next_arrow = column_of(&controls, "↓");
    assert_eq!(
        component.get_navigation_direction_at(2, next_arrow),
        Some(1)
    );
    let next_enter = column_of_last(&controls, "Enter");
    assert_eq!(
        component.get_navigation_direction_at(2, next_enter + 2),
        Some(1)
    );
    // Other rows never hit the buttons.
    assert_eq!(component.get_navigation_direction_at(0, arrow_col), None);

    // Typing reports the query and replaces the placeholder with n/m.
    let mut component = component;
    component.handle_input("n");
    assert_eq!(lock_shared(&query_log).as_slice(), ["n"]);
    component.set_result(0, 2);
    let populated = Component::render(&component, 48);
    let plain: Vec<String> = populated
        .iter()
        .map(|l| strip_terminal_sequences(l))
        .collect();
    assert!(plain[1].contains('n'));
    assert!(plain[1].contains("1/2"));
    assert!(populated[1].contains("\x1b[2m 1/2 \x1b[22m"));
    assert!(!plain.iter().any(|line| line.contains("Find in transcript")));
}

/// Narrow overlay: the button labels degrade (alt-screen-search.ts:297).
#[test]
fn search_component_degrades_on_narrow_width() {
    let component = AltScreenSearchComponent::new(Arc::new(|_: &str| {}), None);
    let rendered = Component::render(&component, 20);
    let lines: Vec<String> = rendered
        .iter()
        .map(|l| strip_terminal_sequences(l))
        .collect();
    // Width 20 → inner 18: " ↑ Shift+Enter · ↓ Enter " does not fit, the
    // labels collapse to bare arrows separated by one space.
    assert!(
        lines[2].contains("↑ ↓") || lines[2].contains("↑ ·↓"),
        "got {:?}",
        lines[2]
    );
}

/// macOS test injection: `alt` renders as `Option`
/// (alt-screen-search.ts:268).
#[test]
fn search_button_key_renames_alt_to_option_on_darwin() {
    let _caps = CapsGuard::lock_only();
    {
        use crate::keybindings::{KeyBindingValue, KeybindingsConfig, KeybindingsManager};
        let mut config = KeybindingsConfig::new();
        config.insert(
            "tui.altScreen.searchPrevious".to_string(),
            KeyBindingValue::Single("alt+enter".to_string()),
        );
        crate::keybindings::set_keybindings(KeybindingsManager::new(
            crate::keybindings::tui_keybindings().to_vec(),
            config,
        ));
    }
    let _restore = scopeguard_defaults();
    let mut component = AltScreenSearchComponent::new(Arc::new(|_: &str| {}), None);
    component.set_darwin_override(Some(true));
    let rendered = Component::render(&component, 48);
    let plain = strip_terminal_sequences(&rendered[2]);
    assert!(plain.contains("Option+Enter"), "got: {plain:?}");
    component.set_darwin_override(Some(false));
    let rendered = Component::render(&component, 48);
    let plain = strip_terminal_sequences(&rendered[2]);
    assert!(plain.contains("Alt+Enter"), "got: {plain:?}");
}

// it("searches the transcript with Ctrl+Shift+F and restores editor focus
// on close") (tui-alt-screen.test.ts:691)
#[test]
fn searches_transcript_with_ctrl_shift_f_and_restores_editor_focus_on_close() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(60, 8);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    struct EditorStub {
        inputs: Arc<Mutex<Vec<String>>>,
    }
    impl Component for EditorStub {
        fn render(&self, _width: usize) -> Vec<String> {
            vec!["editor".to_string()]
        }
        fn handle_input(&mut self, data: &str) {
            lock_shared(&self.inputs).push(data.to_string());
        }
        fn as_focusable(&self) -> Option<&dyn Focusable> {
            Some(self)
        }
        fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
            Some(self)
        }
    }
    impl Focusable for EditorStub {
        fn focused(&self) -> bool {
            false
        }
        fn set_focused(&mut self, _focused: bool) {}
    }
    let editor_inputs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let editor = shared_component(EditorStub {
        inputs: Arc::clone(&editor_inputs),
    });
    let transcript = shared_component(ScrollView::new(
        shared_component(TestText {
            lines: Arc::new(Mutex::new(
                (0..12)
                    .map(|index| {
                        if index == 4 {
                            "line 5 needle one".to_string()
                        } else if index == 9 {
                            "line 10 needle two".to_string()
                        } else {
                            format!("line {}", index + 1)
                        }
                    })
                    .collect::<Vec<_>>(),
            )),
        }),
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                editor.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(1.0)),
                    shrink: Some(0.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.set_focus(Some(editor.clone()));
    tui.start();
    settle(&tui);

    // ctrl+shift+f (kitty CSI-u) opens the search; typing fills it.
    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "needle");
    settle(&tui);
    assert!(!with_sv(&transcript, ScrollView::is_following_end));
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("2/2")));
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("↑ Shift+Enter · ↓ Enter"))
    );
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("line 10 needle two"))
    );
    assert!(lock_shared(&editor_inputs).is_empty());
    // Default current-match style (tui-alt-screen.ts:266).
    assert!(terminal.writes().contains("\x1b[1;7mneedle\x1b[22;27m"));

    // Manual wheel scrolling does not snap back to the current match
    // (selectionMode stays "retain", tui-alt-screen.ts:580-589).
    for _ in 0..6 {
        send_input(&terminal, &tui, "\x1b[<64;1;4M");
    }
    settle(&tui);
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), 0);
    let viewport = terminal.get_viewport();
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("needle") && line.contains("2/2"))
    );

    // ctrl+g → next match.
    send_input(&terminal, &tui, "\x07");
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("1/2")));
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("line 5 needle one"))
    );

    // ctrl+shift+g → previous match.
    send_input(&terminal, &tui, "\x1b[103;6u");
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("2/2")));
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("line 10 needle two"))
    );

    // escape closes; plain keys flow back to the editor.
    send_input(&terminal, &tui, "\x1b");
    send_input(&terminal, &tui, "x");
    settle(&tui);
    assert!(
        !terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("↑ Shift+Enter · ↓ Enter"))
    );
    assert_eq!(lock_shared(&editor_inputs).as_slice(), ["x"]);

    stop(&tui);
}

// it("navigates transcript search with hoverable arrow buttons and toggles
// it with its shortcut") (tui-alt-screen.test.ts:581)
#[test]
fn navigates_search_with_hoverable_arrow_buttons_and_toggles_with_shortcut() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(120, 6);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            search_navigation_button_style: Some(Arc::new(|text: &str, hovered: bool| {
                format!(
                    "{}{text}\x1b[49m",
                    if hovered { "\x1b[45m" } else { "\x1b[44m" }
                )
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("needle one\nmiddle\nneedle two\nend"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "needle");
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("1/2")));
    assert!(
        viewport
            .iter()
            .any(|line| line.contains("↑ Shift+Enter · ↓ Enter"))
    );

    let arrow_row = viewport
        .iter()
        .position(|line| line.contains('↑') && line.contains('↓'))
        .expect("button row");
    let arrow_column = column_of_last(&viewport[arrow_row], "Enter") as u32 + 1;
    // Motion (button 35) over the next button → hovered style emitted.
    send_input(
        &terminal,
        &tui,
        &format!("\x1b[<35;{arrow_column};{}M", arrow_row as u32 + 1),
    );
    settle(&tui);
    assert!(terminal.writes().contains("\x1b[45m↓ Enter\x1b[49m"));
    // Click the next button → 2/2.
    send_input(
        &terminal,
        &tui,
        &format!("\x1b[<0;{arrow_column};{}M", arrow_row as u32 + 1),
    );
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("2/2")));

    let viewport = terminal.get_viewport();
    let arrow_column = column_of(&viewport[arrow_row], "Shift+Enter") as u32 + 3;
    send_input(
        &terminal,
        &tui,
        &format!("\x1b[<0;{arrow_column};{}M", arrow_row as u32 + 1),
    );
    settle(&tui);
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("1/2"))
    );

    // Toggle with ctrl+shift+f again closes the overlay.
    send_input(&terminal, &tui, "\x1b[102;6u");
    settle(&tui);
    assert!(
        !terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("↑ Shift+Enter · ↓ Enter"))
    );
    stop(&tui);
}

// it("does not treat transcript box drawing as search navigation buttons")
// (tui-alt-screen.test.ts:628)
#[test]
fn box_drawing_is_not_treated_as_search_navigation_buttons() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(80, 10);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text(
        &[
            "needle one",
            "middle",
            "needle two",
            "filler",
            "┌────────────────────────────────────────┐",
            "│ box                                    │",
            "└────────────────────────────────────────┘",
            "end",
        ]
        .join("\n"),
    ));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "needle");
    settle(&tui);
    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("1/2")));

    let box_bottom_row = viewport
        .iter()
        .position(|line| line.starts_with('└'))
        .expect("box bottom");
    send_input(
        &terminal,
        &tui,
        &format!("\x1b[<0;24;{}M", box_bottom_row as u32 + 1),
    );
    settle(&tui);

    let viewport = terminal.get_viewport();
    assert!(viewport.iter().any(|line| line.contains("1/2")));
    assert!(!viewport.iter().any(|line| line.contains("2/2")));
    stop(&tui);
}

// it("uses configured styles for current and non-current search matches")
// (tui-alt-screen.test.ts:668)
#[test]
fn uses_configured_styles_for_current_and_non_current_search_matches() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(60, 4);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            search_match_style: Some(Arc::new(|text: &str| format!("\x1b[41m{text}\x1b[49m"))),
            search_current_match_style: Some(Arc::new(|text: &str| {
                format!("\x1b[42m{text}\x1b[49m")
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    tui.add_child(text("needle first\nmiddle\nneedle second\nend"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "needle");
    settle(&tui);

    assert!(terminal.writes().contains("\x1b[42mneedle\x1b[49m"));
    assert!(terminal.writes().contains("\x1b[41mneedle\x1b[49m"));
    stop(&tui);
}

// it("keeps viewport scrolling while transcript search is focused")
// (tui-alt-screen.test.ts:1873; the R5 search exception to the
// overlay-input deferral)
#[test]
fn keeps_viewport_scrolling_while_transcript_search_is_focused() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 6);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text(
        &(1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    tui.start();
    settle(&tui);
    let top_before = tui.viewport_top();

    send_input(&terminal, &tui, "\x1b[102;6u");
    settle(&tui);
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("↑ ↓"))
    );

    // PageUp and wheel still scroll the transcript (the focused search
    // overlay only consumes its own keys).
    send_input(&terminal, &tui, "\x1b[5~");
    send_input(&terminal, &tui, "\x1b[<64;1;4M");
    settle(&tui);
    assert!(tui.viewport_top() < top_before);
    assert!(
        terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("↑ ↓"))
    );
    stop(&tui);
}

/// R6: complete SGR mouse sequences arriving while the search input holds
/// focus never reach the query (the viewport listener consumes all mouse
/// sequences; fragmented sequences are reassembled by the stdin buffer
/// before the TUI sees them — stdin_buffer.rs:273
/// `extract_complete_sequences`, verified by its own test suite).
#[test]
fn sgr_mouse_sequences_do_not_pollute_the_search_query() {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(60, 8);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text("needle one\nmiddle\nneedle two"));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "need");
    settle(&tui);
    // Motion + press + release mouse sequences around the overlay.
    send_input(&terminal, &tui, "\x1b[<35;40;1M");
    send_input(&terminal, &tui, "\x1b[<0;40;1M");
    send_input(&terminal, &tui, "\x1b[<0;40;1m");
    // A wheel event likewise.
    send_input(&terminal, &tui, "\x1b[<64;1;3M");
    settle(&tui);
    let viewport = terminal.get_viewport();
    // Query still "need" → 1/2, no stray characters in the box.
    assert!(viewport.iter().any(|line| line.contains("1/2")));
    let input_row = viewport
        .iter()
        .find(|line| line.contains("need"))
        .expect("query row");
    let plain = strip_terminal_sequences(input_row);
    assert!(
        !plain.contains('[') && !plain.contains('M'),
        "no mouse bytes leaked into the query: {plain:?}"
    );
    stop(&tui);
}

// it("scrolls the transcript by one line with custom bindings")
// (tui-alt-screen.test.ts:772; 1279952de FR-C R1)
#[test]
fn scrolls_the_transcript_by_one_line_with_custom_bindings() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 10);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    {
        use crate::keybindings::{KeyBindingValue, KeybindingsConfig, KeybindingsManager};
        let mut config = KeybindingsConfig::new();
        config.insert(
            "tui.altScreen.lineUp".to_string(),
            KeyBindingValue::Single("ctrl+y".to_string()),
        );
        config.insert(
            "tui.altScreen.lineDown".to_string(),
            KeyBindingValue::Single("ctrl+e".to_string()),
        );
        crate::keybindings::set_keybindings(KeybindingsManager::new(
            crate::keybindings::tui_keybindings().to_vec(),
            config,
        ));
    }
    let _restore = scopeguard_defaults();
    tui.add_child(text(
        &(1..=30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 20);

    send_input(&terminal, &tui, "\x19"); // ctrl+y → lineUp
    settle(&tui);
    assert_eq!(tui.viewport_top(), 19);

    send_input(&terminal, &tui, "\x05"); // ctrl+e → lineDown
    settle(&tui);
    assert_eq!(tui.viewport_top(), 20);
    stop(&tui);
}

/// Unbound by default: plain `ctrl+y` does nothing without a user
/// binding (1279952de).
#[test]
fn line_scroll_actions_are_unbound_by_default() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(20, 10);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    tui.add_child(text(
        &(1..=30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    tui.start();
    settle(&tui);
    assert_eq!(tui.viewport_top(), 20);

    send_input(&terminal, &tui, "\x19");
    settle(&tui);
    assert_eq!(tui.viewport_top(), 20);
    stop(&tui);
}

// it("shows a clickable jump-to-end indicator on the transcript's last row
// while scrolled up") (tui-alt-screen.test.ts:97; 79680533c)
#[test]
fn shows_clickable_jump_to_end_indicator_while_scrolled_up() {
    let _caps = CapsGuard::lock_only();
    let (transcript, tui, terminal) = transcript_with_dock(
        (1..=8).map(|i| format!("line {i}")).collect::<Vec<_>>(),
        TuiAltScreenOptions {
            scroll_to_end_indicator: Some(Arc::new(|| {
                "\x1b[7m ↓ Jump to end \x1b[27m".to_string()
            })),
            ..TuiAltScreenOptions::default()
        },
        30,
        6,
    );
    tui.start();
    settle(&tui);
    assert!(
        !terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Jump to end"))
    );

    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    assert!(!with_sv(&transcript, ScrollView::is_following_end));
    assert_eq!(terminal.get_viewport()[3], "line 7  ↓ Jump to end         ");
    assert_eq!(terminal.get_viewport()[4].trim_end(), "editor");

    // Pressing next to the label starts a selection instead of jumping.
    send_input(&terminal, &tui, "\x1b[<0;2;4M");
    send_input(&terminal, &tui, "\x1b[<0;2;4m");
    settle(&tui);
    assert!(!with_sv(&transcript, ScrollView::is_following_end));

    send_input(&terminal, &tui, "\x1b[<0;15;4M");
    send_input(&terminal, &tui, "\x1b[<0;15;4m");
    settle(&tui);
    assert!(with_sv(&transcript, ScrollView::is_following_end));
    assert_eq!(
        terminal
            .get_viewport()
            .iter()
            .map(|line| line.trim_end().to_string())
            .collect::<Vec<_>>(),
        vec!["line 5", "line 6", "line 7", "line 8", "editor", "footer"]
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("keeps the jump-to-end indicator centered as the auto scrollbar
// hides and reappears") (tui-alt-screen.test.ts:141-171 @ 8c7279378,
// #9842)
// ---------------------------------------------------------------------

#[test]
fn keeps_the_jump_to_end_indicator_centered_as_the_auto_scrollbar_hides_and_reappears() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(80, 6);
    let label = " ↓ Jump to latest message · End ";
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            scroll_to_end_indicator: Some(Arc::new(move || label.to_string())),
            ..TuiAltScreenOptions::default()
        },
    );
    let transcript = shared_component(ScrollView::new(
        shared_component(TestText {
            lines: Arc::new(Mutex::new(
                (1..=20).map(|i| format!("line {i}")).collect::<Vec<_>>(),
            )),
        }),
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            scrollbar: ScrollbarMode::Auto,
            scrollbar_hide_delay: Duration::ZERO,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(transcript.clone()));
    tui.start();
    settle(&tui);

    // Scrolling over the track keeps the scrollbar visible until the
    // pointer leaves.
    send_input(&terminal, &tui, "\x1b[<64;80;1M");
    settle(&tui);
    assert!(with_sv(&transcript, ScrollView::is_scrollbar_visible));
    assert!(!with_sv(&transcript, ScrollView::is_following_end));
    let scroll_top = with_sv(&transcript, ScrollView::scroll_top);
    let visible_column = terminal.get_viewport()[5].find(label);

    // Leaving the track lets the auto-hide timer expire without changing
    // the content or the label position.
    send_input(&terminal, &tui, "\x1b[<35;79;1M");
    let now = settle(&tui);
    tui.tick(now + Duration::from_millis(1));
    settle(&tui);
    assert!(!with_sv(&transcript, ScrollView::is_scrollbar_visible));
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), scroll_top);
    let hidden_column = terminal.get_viewport()[5].find(label);

    send_input(&terminal, &tui, "\x1b[<35;80;1M");
    settle(&tui);
    assert!(with_sv(&transcript, ScrollView::is_scrollbar_visible));
    assert_eq!(with_sv(&transcript, ScrollView::scroll_top), scroll_top);
    let revealed_column = terminal.get_viewport()[5].find(label);

    // Centered on the clip width independently of the scrollbar
    // (80 - 32 visible label width) / 2 = 24.
    assert_eq!(
        [visible_column, hidden_column, revealed_column],
        [Some(24), Some(24), Some(24)]
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// it("leaves the scrollbar clickable when the jump-to-end indicator spans the transcript")
// (tui-alt-screen.test.ts:141-169 @ 9841914; with 457ae8c79 the press
// lands on the scrollbar TRACK and starts a drag instead of activating
// the full-width indicator)
// ---------------------------------------------------------------------

#[test]
fn leaves_the_scrollbar_clickable_when_the_jump_to_end_indicator_spans_the_transcript() {
    let _caps = CapsGuard::lock_only();
    // Upstream test layout: a follow-end transcript with `always`
    // scrollbar + a two-line dock (tui-alt-screen.test.ts:148-158).
    let terminal = VirtualTerminal::new(30, 6);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            scroll_to_end_indicator: Some(Arc::new(|| "↓".repeat(30))),
            ..TuiAltScreenOptions::default()
        },
    );
    let transcript = shared_component(ScrollView::new(
        shared_component(TestText {
            lines: Arc::new(Mutex::new(
                (1..=12).map(|i| format!("line {i}")).collect::<Vec<_>>(),
            )),
        }),
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            scrollbar: ScrollbarMode::Always,
            ..ScrollViewOptions::default()
        },
    ));
    let dock = shared_component(VStack::new(
        vec![
            StackChild::Component(text("editor")),
            StackChild::Component(text("footer")),
        ],
        StackOptions::default(),
    ));
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                dock,
                StackEntryOptions {
                    basis: Some(Basis::Auto),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);

    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    assert!(!with_sv(&transcript, ScrollView::is_following_end));

    // #9842: the indicator is clipped before the scrollbar column.
    assert_eq!(terminal.get_viewport()[3], format!("{}┃", "↓".repeat(29)));

    // The indicator must not intercept a press on the scrollbar's last
    // column: the track press starts a drag (jump-to-page clamps at the
    // pointer row, which is above the end).
    send_input(&terminal, &tui, "\x1b[<0;30;4M");
    send_input(&terminal, &tui, "\x1b[<0;30;4m");
    settle(&tui);
    assert!(!with_sv(&transcript, ScrollView::is_following_end));
    stop(&tui);
}

// it("never shows the jump-to-end indicator for a primary scroll view
// without follow-end") (tui-alt-screen.test.ts:174)
#[test]
fn never_shows_jump_to_end_indicator_without_follow_end() {
    let _caps = CapsGuard::lock_only();
    let terminal = VirtualTerminal::new(30, 3);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            scroll_to_end_indicator: Some(Arc::new(|| " ↓ Jump to end ".to_string())),
            ..TuiAltScreenOptions::default()
        },
    );
    let transcript = shared_component(ScrollView::new(
        text("one\ntwo\nthree\nfour\nfive"),
        ScrollViewOptions {
            primary: true,
            ..ScrollViewOptions::default()
        },
    ));
    tui.set_layout_root(Some(transcript.clone()));
    tui.start();
    settle(&tui);

    assert!(!with_sv(&transcript, ScrollView::is_following_end));
    assert!(
        !terminal
            .get_viewport()
            .iter()
            .any(|line| line.contains("Jump to end"))
    );
    stop(&tui);
}

/// FR-B R3 wiring: the indicator label carries the current
/// `tui.altScreen.bottom` key display and `selectedBg`/`text` styling
/// (tui-renderer.ts:29-34) — exercised through the same options the app
/// passes (`fullscreen_alt_screen_options` lives in the rpi crate; this
/// checks the contract from the tui side with an equivalent closure).
#[test]
fn jump_to_end_indicator_label_reflects_bottom_shortcut() {
    let _caps = CapsGuard::lock_only();
    let (transcript, tui, terminal) = transcript_with_dock(
        (1..=8).map(|i| format!("line {i}")).collect::<Vec<_>>(),
        TuiAltScreenOptions {
            scroll_to_end_indicator: Some(Arc::new(move || {
                // keyDisplayText("tui.altScreen.bottom") with the app
                // default table → "End".
                let shortcut = {
                    let manager = crate::keybindings::get_keybindings()
                        .read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let keys = manager.get_keys_by_id("tui.altScreen.bottom");
                    if keys.is_empty() {
                        String::new()
                    } else {
                        // capitalize parts like formatKeys
                        keys[0]
                            .split('+')
                            .map(|part| {
                                let mut chars = part.chars();
                                match chars.next() {
                                    Some(first) => {
                                        first.to_uppercase().collect::<String>() + chars.as_str()
                                    }
                                    None => String::new(),
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("+")
                    }
                };
                if shortcut.is_empty() {
                    " ↓ Jump to latest message ".to_string()
                } else {
                    format!(" ↓ Jump to latest message · {shortcut} ")
                }
            })),
            ..TuiAltScreenOptions::default()
        },
        40,
        6,
    );
    let _ = &transcript;
    tui.start();
    settle(&tui);
    send_input(&terminal, &tui, "\x1b[<64;1;1M");
    settle(&tui);
    let row = terminal.get_viewport()[3].clone();
    assert!(
        row.contains("↓ Jump to latest message · Ctrl+End"),
        "label with bottom shortcut: {row:?}"
    );
    stop(&tui);
}

// ---------------------------------------------------------------------
// V19-06: transcript virtualization through the real renderer
// ---------------------------------------------------------------------

/// The application's document regions: a `Container` behind an
/// `Arc<Mutex<..>>`. `expose` selects the transcript contract (the
/// virtual path) or the opaque full-render oracle; both render the same
/// children.
struct Region {
    container: Arc<Mutex<Container>>,
    expose: bool,
}

impl Component for Region {
    fn render(&self, width: usize) -> Vec<String> {
        lock_shared(&self.container).render(width)
    }
    fn invalidate(&mut self) {
        lock_shared(&self.container).invalidate();
    }
    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        lock_shared(&self.container).handle_mouse(event)
    }
    fn as_transcript_document(&self) -> Option<&dyn TranscriptDocument> {
        self.expose.then_some(self)
    }
}

impl TranscriptDocument for Region {
    fn sync(&self, width: usize) -> crate::transcript::TranscriptSync {
        lock_shared(&self.container).sync(width)
    }
    fn total_height(&self) -> usize {
        lock_shared(&self.container).total_height()
    }
    fn child_count(&self) -> usize {
        lock_shared(&self.container).child_count()
    }
    fn revision_at(&self, index: usize) -> Option<u64> {
        lock_shared(&self.container).revision_at(index)
    }
    fn height_at(&self, index: usize) -> Option<usize> {
        lock_shared(&self.container).height_at(index)
    }
    fn visible_range(
        &self,
        scroll_top: usize,
        viewport: usize,
        overscan: usize,
    ) -> std::ops::Range<usize> {
        lock_shared(&self.container).visible_range(scroll_top, viewport, overscan)
    }
    fn render_range(&self, children: std::ops::Range<usize>, width: usize) -> Arc<[String]> {
        lock_shared(&self.container).render_range(children, width)
    }
    fn rows(&self, rows: std::ops::Range<usize>, width: usize) -> Arc<[String]> {
        lock_shared(&self.container).rows(rows, width)
    }
    fn line(&self, row: usize, width: usize) -> Option<String> {
        lock_shared(&self.container).line(row, width)
    }
    fn materialize(&self, width: usize) -> Arc<[String]> {
        lock_shared(&self.container).materialize(width)
    }
    fn prompt_rows(&self) -> Vec<usize> {
        lock_shared(&self.container).prompt_rows()
    }
    fn block_row(&self, index: usize) -> usize {
        lock_shared(&self.container).block_row(index)
    }
    fn stats(&self) -> crate::transcript::TranscriptStats {
        lock_shared(&self.container).stats()
    }
}

/// A fullscreen session shaped like the application's: a transcript
/// scroll view over nested document regions (header + chat, with OSC 133
/// prompt lines, trusted `Text` blocks, a spacer and a Kitty image), and
/// an editor dock. Returns the observable log of every interaction: the
/// oracle (`expose: false`, full render) and the virtual transcript must
/// produce the same log.
fn transcript_scenario(expose: bool) -> Vec<String> {
    let _caps = CapsGuard::lock_only();
    let terminal = RecordingTerminal::new(40, 8);
    let copied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let copied_handle = Arc::clone(&copied);
    let tui = TuiAltScreen::with_options(
        Box::new(terminal.clone()),
        None,
        None,
        TuiAltScreenOptions {
            copy_selection: Some(Arc::new(move |text: &str| {
                lock_shared(&copied_handle).push(text.to_string());
                CopySelectionOutcome::Copied
            })),
            ..TuiAltScreenOptions::default()
        },
    );
    let image_id = 4_243u32;
    let image_line = encode_kitty(
        "AAAA",
        &KittyEncodeOptions {
            columns: Some(2),
            rows: Some(3),
            image_id: Some(image_id),
            move_cursor: Some(false),
        },
    );
    register_kitty_image_metadata(KittyImageMetadata {
        image_id,
        columns: 2,
        rows: 3,
        width_px: 100.0,
        height_px: 100.0,
    });
    let header = Arc::new(Mutex::new(Container::new()));
    lock_shared(&header)
        .children
        .push(Box::new(Text::new("header", 0, 0, None)));
    let chat = Arc::new(Mutex::new(Container::new()));
    {
        let mut chat = lock_shared(&chat);
        chat.children
            .push(Box::new(Text::new("intro line", 0, 0, None)));
        for message in 1..=6 {
            chat.children.push(Box::new(Text::new(
                format!("\x1b]133;A\x07user question {message}"),
                0,
                0,
                None,
            )));
            chat.children.push(Box::new(Text::new(
                format!(
                    "answer {message} mentions needle {message}\nsecond row of answer {message}"
                ),
                0,
                0,
                None,
            )));
        }
        chat.children.push(Box::new(Text::new(
            format!("{image_line}\n\nafter the image"),
            0,
            0,
            None,
        )));
        chat.children
            .push(Box::new(crate::components::spacer::Spacer::new(1)));
        // A tail after the image, so the viewport can scroll past the
        // image's first line (Kitty residual crop).
        chat.children.push(Box::new(Text::new(
            "tail 1\ntail 2\ntail 3\ntail 4\ntail 5",
            0,
            0,
            None,
        )));
    }
    let document = Arc::new(Mutex::new(Container::new()));
    {
        let mut document = lock_shared(&document);
        document.children.push(Box::new(Region {
            container: header,
            expose: true,
        }));
        document.children.push(Box::new(Region {
            container: chat,
            expose: true,
        }));
    }
    let transcript = shared_component(ScrollView::new(
        shared_component(Region {
            container: document,
            expose,
        }),
        ScrollViewOptions {
            follow: Follow::End,
            primary: true,
            scrollbar: ScrollbarMode::Auto,
            ..ScrollViewOptions::default()
        },
    ));
    struct EditorStub;
    impl Component for EditorStub {
        fn render(&self, _width: usize) -> Vec<String> {
            vec!["editor".to_string()]
        }
        fn as_focusable(&self) -> Option<&dyn Focusable> {
            Some(self)
        }
        fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
            Some(self)
        }
    }
    impl Focusable for EditorStub {
        fn focused(&self) -> bool {
            false
        }
        fn set_focused(&mut self, _focused: bool) {}
    }
    let editor = shared_component(EditorStub);
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Entry(
                transcript.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(0.0)),
                    grow: Some(1.0),
                    min_size: Some(1.0),
                    ..StackEntryOptions::default()
                },
            ),
            StackChild::Entry(
                editor.clone(),
                StackEntryOptions {
                    basis: Some(Basis::Fixed(1.0)),
                    shrink: Some(0.0),
                    ..StackEntryOptions::default()
                },
            ),
        ],
        StackOptions::default(),
    ))));
    tui.set_focus(Some(editor));
    tui.start();
    settle(&tui);

    let mut log = Vec::new();
    macro_rules! snap {
        ($label:expr) => {{
            settle(&tui);
            log.push(format!(
                "{}: top={} follow={} viewport={:?}",
                $label,
                tui.viewport_top(),
                tui.is_following_output(),
                trimmed_viewport(&terminal)
            ));
        }};
    }
    snap!("start");
    // Wheel up over the transcript, then a drag selection across rows.
    for _ in 0..9 {
        send_input(&terminal, &tui, "\x1b[<64;1;4M");
    }
    snap!("wheel-up");
    send_input(&terminal, &tui, "\x1b[<0;3;2M");
    send_input(&terminal, &tui, "\x1b[<32;12;5M");
    send_input(&terminal, &tui, "\x1b[<0;12;5m");
    snap!("selected");
    log.push(format!("copied={:?}", lock_shared(&copied).as_slice()));
    // OSC 133 prompt jumps.
    send_input(&terminal, &tui, "\x1b[1;6A");
    snap!("prompt-prev");
    send_input(&terminal, &tui, "\x1b[1;6B");
    snap!("prompt-next");
    send_input(&terminal, &tui, "\x1b[57419;6u");
    snap!("prompt-prev-kitty-u");
    // Top, then search across the whole transcript.
    tui.scroll_to_top();
    snap!("top");
    send_input(&terminal, &tui, "\x1b[102;6u");
    send_input(&terminal, &tui, "needle 4");
    snap!("search");
    send_input(&terminal, &tui, "\x07");
    snap!("search-next");
    send_input(&terminal, &tui, "\x1b[103;6u");
    snap!("search-prev");
    send_input(&terminal, &tui, "\x1b");
    snap!("search-closed");
    // Kitty residual crop: the image block starts at content row 20
    // (header, intro, six three-row messages); with `scroll_top` 21 its
    // first line is one row above the viewport and the placement must be
    // rewritten cropped (`y=` offset) on the top row.
    with_sv(&transcript, |view| view.scroll_to(21));
    snap!("kitty-residual");
    log.push(format!(
        "image-writes={:?}",
        terminal
            .writes()
            .split('\x1b')
            .filter(|part| part.contains(&format!("i={image_id}")))
            .map(|part| part.chars().take(48).collect::<String>())
            .collect::<Vec<_>>()
    ));
    // Back to the end.
    with_sv(&transcript, |view| view.scroll_to_end());
    snap!("end");
    stop(&tui);
    log
}

#[test]
fn transcript_virtualization_matches_the_full_render_for_every_consumer() {
    let oracle = transcript_scenario(false);
    let virtual_ = transcript_scenario(true);
    assert_eq!(oracle, virtual_);
    // The scenario exercised non-trivial states (not a single blank frame).
    assert!(oracle.iter().any(|entry| entry.contains("copied=[\"")));
    assert!(
        oracle.iter().any(|entry| entry.contains("1/1")),
        "search found the match"
    );

    assert!(
        oracle
            .iter()
            .any(|entry| entry.contains("image-writes=[") && entry.contains("y=")),
        "the Kitty residual crop rewrote a cropped placement"
    );
    assert!(
        oracle
            .iter()
            .any(|entry| entry.contains("prompt-prev: top=11"))
    );
    assert!(
        oracle
            .iter()
            .any(|entry| entry.contains("prompt-next: top=14"))
    );
    assert!(
        oracle
            .iter()
            .any(|entry| entry.contains("kitty-residual: top=21"))
    );
}

// ---------------------------------------------------------------------
// V19-06 FR-D: latest-wins scheduling, adaptive backpressure, input bypass
// ---------------------------------------------------------------------

#[test]
fn slow_frames_fold_500_deltas_into_the_latest_state_and_keep_final_frames() {
    let terminal = VirtualTerminal::new(30, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, lines) = test_text(&["start".to_string()]);
    tui.add_child(content);
    tui.start();
    let rendered_at = settle(&tui);
    terminal.clear_writes();

    // 500 deltas arrive while one frame is already pending.
    for index in 0..500 {
        set_lines(&lines, &[format!("delta-{index:05}")]);
        tui.request_render(false);
    }
    let pending = tui.render_schedule_stats();
    assert_eq!(
        pending.superseded_requests, 499,
        "latest-wins folds the deltas"
    );
    assert_eq!(
        pending.requested_generation - pending.rendered_generation,
        500,
        "every delta bumped the requested generation"
    );
    assert!(
        tui.next_deadline().is_some(),
        "one pending frame covers them"
    );
    // The frame fires at the baseline interval and shows only the newest state.
    tui.tick(rendered_at + Duration::from_millis(17));
    let after = tui.render_schedule_stats();
    assert_eq!(after.rendered_generation, after.requested_generation);
    assert_eq!(after.superseded_requests, 499);
    assert!(terminal.get_writes().contains("delta-00499"));
    assert!(!terminal.get_writes().contains("delta-00498"));
    assert!(!terminal.get_writes().contains("delta-00000"));
    assert!(!tui.has_pending_work(), "no stale frame is left queued");

    // Forced renders (message_end / resize / theme / final invalidate)
    // are immediate and never folded away.
    set_lines(&lines, &["final".to_string()]);
    tui.request_render(true);
    tui.tick(rendered_at + Duration::from_millis(18));
    assert!(terminal.get_writes().contains("final"));
    stop(&tui);
}

#[test]
fn input_frames_bypass_the_adaptive_backpressure_tier() {
    let terminal = VirtualTerminal::new(30, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, lines) = test_text(&["start".to_string()]);
    tui.add_child(content);
    tui.start();
    let rendered_at = settle(&tui);
    terminal.clear_writes();

    // Slow frames drove the schedule to the 20 fps tier.
    record_frame_cost(&tui.schedule, Duration::from_millis(40));
    assert_eq!(tui.render_schedule_stats().tier_fps, 20);

    // A streaming request waits for the 50 ms interval...
    set_lines(&lines, &["stream".to_string()]);
    tui.request_render(false);
    tui.tick(rendered_at + Duration::from_millis(20));
    assert!(
        !terminal.get_writes().contains("stream"),
        "the 20 fps tier throttles streaming frames"
    );
    // ...while a keystroke in the same window is latency-class: the
    // pending frame is promoted and renders at the baseline interval.
    terminal.send_input("x");
    tui.tick(rendered_at + Duration::from_millis(21));
    assert_eq!(tui.render_schedule_stats().latency_promotions, 1);
    tui.tick(rendered_at + Duration::from_millis(37));
    assert!(
        terminal.get_writes().contains("stream"),
        "the input-promoted frame did not wait for 50 ms"
    );
    assert!(!tui.has_pending_work());
    stop(&tui);
}

#[test]
fn resize_events_are_latency_class_and_render_at_the_baseline_interval() {
    let terminal = VirtualTerminal::new(30, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let (content, _) = test_text(&["start".to_string()]);
    tui.add_child(content);
    tui.start();
    let rendered_at = settle(&tui);
    terminal.clear_writes();
    record_frame_cost(&tui.schedule, Duration::from_millis(40));
    terminal.resize(40, 6);
    tui.tick(rendered_at + Duration::from_millis(1));
    assert_eq!(tui.render_schedule_stats().latency_promotions, 1);
    // The frame is due one baseline interval after the resize tick. Under
    // heavy load its writes landed on a later real-time tick than this
    // one (KI-16, same shape as KI-05), so the same synthetic instant is
    // ticked until they show up: a frame not due by then never renders
    // and the wait fails.
    let due = rendered_at + Duration::from_millis(17);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !terminal.get_writes().contains("\x1b[2J") {
        tui.tick(due);
        assert!(Instant::now() < deadline, "full redraw after the resize");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!tui.has_pending_work());
    stop(&tui);
}

#[test]
fn removed_children_drop_their_layout_cache_entries() {
    let terminal = VirtualTerminal::new(20, 4);
    let tui = TuiAltScreen::new(Box::new(terminal.clone()));
    let leaf = text("leaf");
    let dock = text("dock");
    let replacement = text("replacement");
    // The same shared components are TUI children and layout-root leaves,
    // so the cross-frame cache holds entries for them.
    tui.add_child(leaf.clone());
    tui.add_child(dock.clone());
    tui.set_layout_root(Some(shared_component(VStack::new(
        vec![
            StackChild::Component(leaf.clone()),
            StackChild::Component(dock.clone()),
        ],
        StackOptions::default(),
    ))));
    tui.start();
    settle(&tui);
    {
        let inner = tui.lock_inner();
        assert_eq!(
            inner.render_cache.stats().retained_entries,
            2,
            "both trusted leaves are retained"
        );
    }
    tui.remove_child(&leaf);
    {
        let inner = tui.lock_inner();
        assert_eq!(inner.render_cache.stats().retained_entries, 1);
    }
    tui.swap_child(&dock, &replacement);
    {
        let inner = tui.lock_inner();
        assert_eq!(
            inner.render_cache.stats().retained_entries,
            0,
            "the swapped-out leaf is forgotten"
        );
    }
    stop(&tui);
}
