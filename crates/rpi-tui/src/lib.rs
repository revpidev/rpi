//! `rpi-tui` — port of `@earendil-works/pi-tui` @ pi 0.82.1 (2efa728).
//!
//! Terminal UI: components, custom diff renderer, keybindings.
//!
//! Boundaries (coding-standards §8.1): ports pi-tui's algorithms (ANSI line
//! lists + custom diff + Overlay + Kitty input); does NOT use ratatui — its
//! widget/layout model is incompatible with Pi's interaction contract.
//! Terminal I/O uses `crossterm` only. Depends on no other internal crate
//! (coding-standards §2.2).
//!
//! Engine lands in T11 (in progress): utils / keys / stdin_buffer /
//! terminal_* modules first, then components, the TUI core and terminal
//! state recovery (`recovery`, coding-standards §8.5).

// TUI 库进程内禁止 stdout/stderr 直写（rc.1 缺口根治）：raw mode + alt
// screen 下任何裸 print 都会落在光标处硬伤终端显示（v0.1.4-rc.1 的
// `[DBG layout dispatch]` 遗留调试行即此类缺陷——全屏鼠标分发路径逐事件
// 打印，覆写右下角并破坏进度条/输入区）。组件错误一律经
// [`crate::tui::TuiHandle::on_debug`] / Result 上报；测试代码豁免。
#![cfg_attr(
    not(test),
    deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)
)]

pub mod alt_screen_search;
pub mod autocomplete;
pub mod benchmark;
pub mod colors;
pub mod components;
pub(crate) mod container_sequence;
pub mod error;
pub mod fuzzy;
pub mod keybindings;
pub mod keys;
pub mod kill_ring;
pub mod kitty_registry;
pub mod latex;
pub mod layout;
pub mod layout_cache;
pub mod layout_node;
pub mod mermaid;
pub mod mouse;
pub mod native_modifiers;
pub mod oklab;
pub mod program_resume;
pub mod program_status;
pub mod recovery;
pub mod stdin_buffer;
#[cfg(unix)]
pub mod suspend_signal;
pub mod terminal;
pub mod terminal_colors;
pub mod terminal_image;
pub mod transcript;

#[cfg(any(test, feature = "v19-benchmark"))]
#[doc(hidden)]
pub mod test_vt;
pub mod tui;
pub mod tui_alt_screen;
pub(crate) mod tui_base;
pub mod tui_handle;
pub mod tui_main_screen;
pub mod undo_stack;
pub mod utils;
pub mod wheel_scroll;
pub mod word_navigation;

pub use error::TuiError;
