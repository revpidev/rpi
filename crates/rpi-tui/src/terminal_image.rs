//! Terminal image support: Kitty/iTerm2 graphics sequences, terminal
//! capability detection, cell/image sizing (terminal-image.ts).
//!
//! Port of `packages/tui/src/terminal-image.ts` @ pi 0.82.1 (2efa728), with
//! `detect_capabilities_with` tracking the 4181f66 revision (fa07e7bd9:
//! Windows consoles fall back to truecolor when no terminal is positively
//! identified) and the capability-override layer (env
//! `RPI_HYPERLINKS`/`RPI_IMAGE_PROTOCOL`/`RPI_TRUE_COLOR` + programmatic
//! `set_capability_overrides`, e86823096 / #8665) and the Zed branch
//! (`649214477` / #8828) tracking 9841914. The `-direct` TERM truecolor hint
//! (terminal-image.ts:75) and `get_terminal_color_mode`
//! (terminal-image.ts:170-172) track b4afdddf / pi v1.5.2. The Kitty image
//! metadata registry
//! (`register_kitty_image_metadata` / `get_kitty_image_metadata` /
//! `crop_kitty_image_line` / `get_kitty_image_placement`) and the
//! `render_image` registration call also track the 4181f66 revision
//! (T30/T31).
//!
//! Intentional differences:
//! - `probeTmuxHyperlinks` runs `tmux display-message` through `try_wait`
//!   polling with the same 250 ms budget as upstream's `execSync` timeout and
//!   kills the child when it is exceeded; a stuck tmux falls back to `false`
//!   exactly like upstream.
//! - `allocateImageId` mixes `RandomState` (seeded from OS entropy) with a
//!   counter instead of `Math.random()`; same range and distribution, no RNG
//!   dependency.
//! - Base64 decoding in `get*Dimensions` uses the strict `base64` crate
//!   engine; Node's `Buffer.from(_, "base64")` silently ignores non-alphabet
//!   characters. Clean base64 input behaves identically; invalid input yields
//!   `None` instead of a best-effort parse.
//! - `encodeITerm2` models upstream's `number | string` `width`/`height`
//!   parameters as `Option<String>`; callers format numbers themselves.
//! - `transmissionGeneration` is a `u64` counter inside the metadata registry
//!   (upstream module-level number); same per-registration increment
//!   semantics.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;

/// `ImageProtocol` (terminal-image.ts:3): `"kitty" | "iterm2" | null`; the
/// `null` case is represented by `TerminalCapabilities::images` being `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    ITerm2,
}

/// `TerminalCapabilities` (terminal-image.ts:5-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCapabilities {
    pub images: Option<ImageProtocol>,
    pub true_color: bool,
    pub hyperlinks: bool,
}

/// `Partial<TerminalCapabilities>` — the programmatic override set of
/// [`set_capability_overrides`] (terminal-image.ts:29, 170-182 @ 9841914).
/// `None` = not overridden; `images: Some(None)` = explicitly disabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalCapabilityOverrides {
    pub images: Option<Option<ImageProtocol>>,
    pub true_color: Option<bool>,
    pub hyperlinks: Option<bool>,
}

/// `CellDimensions` (terminal-image.ts:11-14).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellDimensions {
    pub width_px: f64,
    pub height_px: f64,
}

impl CellDimensions {
    /// Upstream default `{ widthPx: 9, heightPx: 18 }` (terminal-image.ts:33-34).
    pub const DEFAULT: CellDimensions = CellDimensions {
        width_px: 9.0,
        height_px: 18.0,
    };
}

impl Default for CellDimensions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// `ImageDimensions` (terminal-image.ts:16-19).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageDimensions {
    pub width_px: f64,
    pub height_px: f64,
}

/// `ImageRenderOptions` (terminal-image.ts:21-29).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImageRenderOptions {
    pub max_width_cells: Option<f64>,
    pub max_height_cells: Option<f64>,
    pub preserve_aspect_ratio: Option<bool>,
    /// Kitty image ID. If provided, reuses/replaces existing image with this ID.
    pub image_id: Option<u32>,
    /// Whether Kitty should apply its default cursor movement after placement.
    pub move_cursor: Option<bool>,
}

// Default cell dimensions — updated by TUI when terminal responds to query
// (terminal-image.ts:33-34).
static CELL_DIMENSIONS: Mutex<CellDimensions> = Mutex::new(CellDimensions::DEFAULT);

static CACHED_CAPABILITIES: Mutex<Option<TerminalCapabilities>> = Mutex::new(None);

/// Monotonic generation of the cached capabilities. Any code that derives
/// rendered output from capabilities (Mermaid clickable labels, images,
/// hyperlinks) can include it in a cache key or revision. Bumped whenever the
/// cached value is replaced or invalidated.
static CAPABILITIES_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Current capabilities generation (V19-04 R3.1.2 / R4.1.2).
pub fn capabilities_generation() -> u64 {
    CAPABILITIES_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

fn bump_capabilities_generation() {
    CAPABILITIES_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Components fold the generation into their revision lazily (V110-07):
    // tell every transcript index to re-verify its registered children.
    crate::tui::mark_all_dirty();
}

/// `capabilityOverrides` (terminal-image.ts:29) — programmatic overrides
/// applied on top of environment detection by `get_capabilities`.
static CAPABILITY_OVERRIDES: Mutex<TerminalCapabilityOverrides> =
    Mutex::new(TerminalCapabilityOverrides {
        images: None,
        true_color: None,
        hyperlinks: None,
    });

fn lock_cell_dimensions() -> std::sync::MutexGuard<'static, CellDimensions> {
    CELL_DIMENSIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_cached_capabilities() -> std::sync::MutexGuard<'static, Option<TerminalCapabilities>> {
    CACHED_CAPABILITIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_capability_overrides() -> std::sync::MutexGuard<'static, TerminalCapabilityOverrides> {
    CAPABILITY_OVERRIDES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `RPI_HYPERLINKS` (ADR-0001 rename of `PI_HYPERLINKS`, e86823096 / #8665).
const ENV_HYPERLINKS: &str = "RPI_HYPERLINKS";
/// `RPI_IMAGE_PROTOCOL` (ADR-0001 rename of `PI_IMAGE_PROTOCOL`).
const ENV_IMAGE_PROTOCOL: &str = "RPI_IMAGE_PROTOCOL";
/// `RPI_TRUE_COLOR` (ADR-0001 rename of `PI_TRUE_COLOR`).
const ENV_TRUE_COLOR: &str = "RPI_TRUE_COLOR";

/// `parseBooleanCapabilityOverride` (terminal-image.ts:130-132):
/// `"1"` → `Some(true)`, `"0"` → `Some(false)`, anything else (unset
/// included) → `None` (no override).
fn parse_boolean_capability_override(value: Option<&str>) -> Option<bool> {
    match value {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }
}

/// `getCellDimensions` (terminal-image.ts:36-38).
pub fn get_cell_dimensions() -> CellDimensions {
    *lock_cell_dimensions()
}

/// `setCellDimensions` (terminal-image.ts:40-42).
pub fn set_cell_dimensions(dims: CellDimensions) {
    *lock_cell_dimensions() = dims;
}

fn env_var(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

/// JS truthiness of `process.env[key]`: set to a non-empty string.
fn env_flag(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| !v.is_empty())
}

/// `probeTmuxHyperlinks` (terminal-image.ts:44-63): checks whether the attached
/// tmux client forwards OSC 8 hyperlinks to the outer terminal. tmux only
/// re-emits them when its `client_termfeatures` lists `hyperlinks`, and strips
/// them otherwise. On any error falls back to `false`.
fn probe_tmux_hyperlinks() -> bool {
    let Ok(mut child) = std::process::Command::new("tmux")
        .args(["display-message", "-p", "#{client_termfeatures}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    // Upstream `execSync(..., { timeout: 250 })` (terminal-image.ts:51-55);
    // poll `try_wait` so a stuck tmux is killed after the same budget.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let output = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => {
                // Reap the child before returning, like the deadline branch.
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    };
    let Ok(output) = output else {
        return false;
    };
    if !output.status.success() {
        return false;
    }

    // `termfeatures.split(",").map(trim).includes("hyperlinks")`
    // (terminal-image.ts:56-59).
    String::from_utf8_lossy(&output.stdout)
        .split(',')
        .map(str::trim)
        .any(|feature| feature == "hyperlinks")
}

/// `detectCapabilities()` (terminal-image.ts:65) with the default
/// `probeTmuxHyperlinks` probe.
pub fn detect_capabilities() -> TerminalCapabilities {
    detect_capabilities_with(probe_tmux_hyperlinks)
}

/// `detectCapabilities(tmuxForwardsHyperlink)` (terminal-image.ts:65-133
/// @ 4181f66 → 134-157 @ 9841914, e86823096 / #8665): environment detection
/// with the capability env overrides applied on top — an overridden
/// `RPI_HYPERLINKS` also replaces the tmux probe (constant closure) so the
/// probe is not spawned; `RPI_IMAGE_PROTOCOL` accepts `kitty`/`iterm2`
/// (protocol), `none`/`0` (disabled); `RPI_TRUE_COLOR` takes `1`/`0`.
/// Unset/ unrecognized values preserve the auto-detection result.
pub fn detect_capabilities_with(
    tmux_forwards_hyperlink: impl Fn() -> bool,
) -> TerminalCapabilities {
    detect_capabilities_env(cfg!(windows), &tmux_forwards_hyperlink)
}

fn detect_capabilities_env(
    is_windows_console: bool,
    tmux_forwards_hyperlink: &dyn Fn() -> bool,
) -> TerminalCapabilities {
    let hyperlinks =
        parse_boolean_capability_override(std::env::var(ENV_HYPERLINKS).ok().as_deref());
    let detected = match hyperlinks {
        Some(hyperlinks) => detect_capabilities_inner(is_windows_console, move || hyperlinks),
        None => detect_capabilities_inner(is_windows_console, tmux_forwards_hyperlink),
    };
    // `process.env.PI_IMAGE_PROTOCOL?.toLowerCase()` — "kitty"/"iterm2" map
    // to the protocol, "none"/"0" disable images, anything else (unset
    // included) leaves the detected value (terminal-image.ts:141-146).
    let image_protocol = env_var(ENV_IMAGE_PROTOCOL).to_lowercase();
    let images = match image_protocol.as_str() {
        "kitty" => Some(Some(ImageProtocol::Kitty)),
        "iterm2" => Some(Some(ImageProtocol::ITerm2)),
        "none" | "0" => Some(None),
        _ => None,
    };
    let true_color =
        parse_boolean_capability_override(std::env::var(ENV_TRUE_COLOR).ok().as_deref());

    let mut capabilities = detected;
    if let Some(images) = images {
        capabilities.images = images;
    }
    if let Some(true_color) = true_color {
        capabilities.true_color = true_color;
    }
    if let Some(hyperlinks) = hyperlinks {
        capabilities.hyperlinks = hyperlinks;
    }
    capabilities
}

/// Body of `detectCapabilities` with the platform check explicit so tests can
/// exercise the Windows branch (upstream mocks `process.platform`).
fn detect_capabilities_inner(
    is_windows_console: bool,
    tmux_forwards_hyperlink: impl Fn() -> bool,
) -> TerminalCapabilities {
    let term_program = env_var("TERM_PROGRAM").to_lowercase();
    let terminal_emulator = env_var("TERMINAL_EMULATOR").to_lowercase();
    let term = env_var("TERM").to_lowercase();
    let color_term = env_var("COLORTERM").to_lowercase();
    // terminal-image.ts:75 @ b4afdddf also treats a `-direct` TERM suffix as a
    // truecolor hint (e.g. `xterm-direct`).
    let has_true_color_hint =
        color_term == "truecolor" || color_term == "24bit" || term.ends_with("-direct");

    // Emit OSC 8 hyperlinks only when tmux confirms it forwards.
    // Image protocols are unreliable under tmux, so leave `images: null`.
    if env_flag("TMUX") || term.starts_with("tmux") {
        return TerminalCapabilities {
            images: None,
            true_color: has_true_color_hint,
            hyperlinks: tmux_forwards_hyperlink(),
        };
    }

    // screen does not forward OSC 8 hyperlinks, so keep them off there. It
    // also drops 24-bit color unless its `truecolor` option is on, which an
    // inherited COLORTERM cannot tell; RPI_TRUE_COLOR=1 or the
    // terminal.true_color setting opts in.
    if term.starts_with("screen") {
        return TerminalCapabilities {
            images: None,
            true_color: term.ends_with("-direct"),
            hyperlinks: false,
        };
    }

    // Herdr forwards OSC 8 and supports the Kitty graphics protocol
    // (terminal-image.ts:85-89 @ b4afdddf, #10774). Checked BEFORE the Kitty
    // branch so leaked variables such as KITTY_WINDOW_ID do not change the
    // reported capabilities inside Herdr panes.
    if term_program == "herdr" {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: has_true_color_hint,
            hyperlinks: true,
        };
    }

    // Rex supports OSC 8 and partially implements the Kitty graphics
    // protocol (no Unicode placeholders), which is enough for rpi
    // (terminal-image.ts:91-96, #11131/#11150/#11183).
    if term_program == "rex" {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        };
    }

    if term_program == "orca" && env_var("ORCA_IMAGE_PROTOCOL") == "kitty" {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        };
    }

    if env_flag("KITTY_WINDOW_ID") || term_program == "kitty" {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        };
    }

    if term_program == "ghostty" || term.contains("ghostty") || env_flag("GHOSTTY_RESOURCES_DIR") {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        };
    }

    if env_flag("WEZTERM_PANE") || term_program == "wezterm" {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        };
    }

    // Warp supports the Kitty graphics protocol and OSC 8 hyperlinks.
    if term_program == "warpterminal"
        || env_flag("WARP_SESSION_ID")
        || env_flag("WARP_TERMINAL_SESSION_UUID")
    {
        return TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        };
    }

    if env_flag("ITERM_SESSION_ID") || term_program == "iterm.app" {
        return TerminalCapabilities {
            images: Some(ImageProtocol::ITerm2),
            true_color: true,
            hyperlinks: true,
        };
    }

    if env_flag("WT_SESSION") {
        return TerminalCapabilities {
            images: None,
            true_color: true,
            hyperlinks: true,
        };
    }

    // `termProgram === "alacritty" || termProgram === "vscode" ||
    // termProgram === "zed"` (terminal-image.ts:112-115 @ 9841914;
    // `zed` joined in 649214477 / #8828): truecolor + hyperlinks on, images
    // off.
    let is_alacritty = term_program == "alacritty"
        || term.starts_with("alacritty")
        || env_flag("ALACRITTY_WINDOW_ID");
    if is_alacritty || term_program == "vscode" || term_program == "zed" {
        return TerminalCapabilities {
            images: None,
            true_color: true,
            hyperlinks: true,
        };
    }

    if terminal_emulator == "jetbrains-jediterm" {
        return TerminalCapabilities {
            images: None,
            true_color: true,
            hyperlinks: false,
        };
    }

    // Windows Terminal does not always set WT_SESSION, for example when it
    // hosts a cmd.exe launched directly from Win+R. Modern Windows consoles
    // support truecolor; keep hyperlinks off unless we positively detected
    // support above (terminal-image.ts:124-130 @ 4181f66, fa07e7bd9).
    if is_windows_console {
        return TerminalCapabilities {
            images: None,
            true_color: true,
            hyperlinks: false,
        };
    }

    // Unknown terminal: be conservative. OSC 8 is rendered invisibly as "just
    // text" on terminals that swallow it, which means the URL disappears from
    // the rendered output. Default to the legacy `text (url)` behavior unless we
    // have positively identified a hyperlink-capable terminal above.
    TerminalCapabilities {
        images: None,
        true_color: has_true_color_hint,
        hyperlinks: false,
    }
}

/// `getCapabilities` (terminal-image.ts:159-168 @ 9841914): cached; the
/// programmatic overrides replace the tmux probe when hyperlinks are
/// overridden (so the probe is not spawned) and then spread over the
/// detected capabilities — programmatic wins over both detection and env.
pub fn get_capabilities() -> TerminalCapabilities {
    let mut cache = lock_cached_capabilities();
    *cache.get_or_insert_with(|| {
        let overrides = *lock_capability_overrides();
        let mut capabilities = match overrides.hyperlinks {
            Some(hyperlinks) => detect_capabilities_with(move || hyperlinks),
            None => detect_capabilities(),
        };
        if let Some(images) = overrides.images {
            capabilities.images = images;
        }
        if let Some(true_color) = overrides.true_color {
            capabilities.true_color = true_color;
        }
        if let Some(hyperlinks) = overrides.hyperlinks {
            capabilities.hyperlinks = hyperlinks;
        }
        capabilities
    })
}

/// `getTerminalColorMode` (terminal-image.ts:170-172 @ b4afdddf): truecolor
/// when the detected capabilities advertise it, otherwise 256-color.
pub fn get_terminal_color_mode() -> crate::colors::TerminalColorMode {
    if get_capabilities().true_color {
        crate::colors::TerminalColorMode::TrueColor
    } else {
        crate::colors::TerminalColorMode::Color256
    }
}

/// `resetCapabilitiesCache` (terminal-image.ts:134-136).
pub fn reset_capabilities_cache() {
    *lock_cached_capabilities() = None;
    bump_capabilities_generation();
}

/// `setCapabilityOverrides` (terminal-image.ts:170-182 @ 9841914,
/// e86823096 / #8665): replace the programmatic overrides and invalidate
/// the capabilities cache; a no-op when unchanged (keeps a populated cache).
pub fn set_capability_overrides(overrides: TerminalCapabilityOverrides) {
    {
        let mut current = lock_capability_overrides();
        if *current == overrides {
            return;
        }
        *current = overrides;
    }
    reset_capabilities_cache();
}

/// `setCapabilities` (terminal-image.ts:138-141): override the cached
/// capabilities. Useful in tests to exercise both code paths.
pub fn set_capabilities(caps: TerminalCapabilities) {
    *lock_cached_capabilities() = Some(caps);
    bump_capabilities_generation();
}

const KITTY_PREFIX: &str = "\x1b_G";
const ITERM2_PREFIX: &str = "\x1b]1337;File=";

/// `isImageLine` (terminal-image.ts:146-153).
pub fn is_image_line(line: &str) -> bool {
    // Fast path: sequence at line start (single-row images)
    if line.starts_with(KITTY_PREFIX) || line.starts_with(ITERM2_PREFIX) {
        return true;
    }
    // Slow path: sequence elsewhere (multi-row images have cursor-up prefix)
    line.contains(KITTY_PREFIX) || line.contains(ITERM2_PREFIX)
}

/// `allocateImageId` (terminal-image.ts:280-289 @ fb0fe823): random ID in
/// range [1, 0x7fffffff] to avoid collisions between different module
/// instances (e.g., main app vs extensions). Konsole parses Kitty graphics
/// keys as signed 32-bit integers; larger IDs read as 0, so the image is
/// never stored and `d=I` deletes every such placement (#12548).
pub fn allocate_image_id() -> u32 {
    let counter = IMAGE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(counter);
    hasher.write_u64(nanos);
    // `Math.floor(Math.random() * 0x7fffffff) + 1` (terminal-image.ts:288).
    hasher.finish() as u32 % 0x7fff_ffff + 1
}

static IMAGE_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options for `encodeKitty` (terminal-image.ts:165-174).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KittyEncodeOptions {
    pub columns: Option<u32>,
    pub rows: Option<u32>,
    /// Kitty image ID. If provided, reuses/replaces existing image with this ID.
    pub image_id: Option<u32>,
    /// Whether Kitty should apply its default cursor movement after placement. Default: true.
    pub move_cursor: Option<bool>,
}

const KITTY_CHUNK_SIZE: usize = 4096;

/// `encodeKitty` (terminal-image.ts:165-209).
pub fn encode_kitty(base64_data: &str, options: &KittyEncodeOptions) -> String {
    let mut params: Vec<String> = vec!["a=T".into(), "f=100".into(), "q=2".into()];

    if options.move_cursor == Some(false) {
        params.push("C=1".into());
    }
    // Upstream uses JS truthiness (`if (options.columns)`, ...), so zero is
    // omitted (terminal-image.ts:180-182).
    if let Some(columns) = options.columns
        && columns != 0
    {
        params.push(format!("c={columns}"));
    }
    if let Some(rows) = options.rows
        && rows != 0
    {
        params.push(format!("r={rows}"));
    }
    if let Some(image_id) = options.image_id
        && image_id != 0
    {
        params.push(format!("i={image_id}"));
    }
    let params = params.join(",");

    if base64_data.len() <= KITTY_CHUNK_SIZE {
        return format!("\x1b_G{params};{base64_data}\x1b\\");
    }

    let mut chunks = String::new();
    let mut offset = 0;
    let mut is_first = true;
    while offset < base64_data.len() {
        let end = (offset + KITTY_CHUNK_SIZE).min(base64_data.len());
        // Base64 data is ASCII, so chunk boundaries are always char-aligned;
        // the `unwrap_or_default` keeps the function total for invalid input.
        let chunk = base64_data.get(offset..end).unwrap_or_default();
        let is_last = end >= base64_data.len();

        if is_first {
            chunks.push_str(&format!("\x1b_G{params},m=1;{chunk}\x1b\\"));
            is_first = false;
        } else if is_last {
            chunks.push_str(&format!("\x1b_Gm=0;{chunk}\x1b\\"));
        } else {
            chunks.push_str(&format!("\x1b_Gm=1;{chunk}\x1b\\"));
        }

        offset = end;
    }

    chunks
}

/// `deleteKittyImage` (terminal-image.ts:211-217). Uses uppercase 'I' to also
/// free the image data.
pub fn delete_kitty_image(image_id: u32) -> String {
    format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\")
}

/// `deleteAllKittyImages` (terminal-image.ts:219-225). Uses uppercase 'A' to
/// also free the image data.
pub fn delete_all_kitty_images() -> String {
    "\x1b_Ga=d,d=A,q=2\x1b\\".to_string()
}

/// `deleteAllKittyPlacements` (terminal-image.ts:238-241): delete all visible
/// Kitty placements while retaining their uploaded image data.
pub fn delete_all_kitty_placements() -> String {
    "\x1b_Ga=d,d=a,q=2\x1b\\".to_string()
}

/// Options for `encodeITerm2` (terminal-image.ts:227-236). Upstream's
/// `width`/`height` are `number | string`; numbers are formatted by the caller.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ITerm2EncodeOptions {
    pub width: Option<String>,
    pub height: Option<String>,
    pub name: Option<String>,
    pub preserve_aspect_ratio: Option<bool>,
    pub inline: Option<bool>,
}

/// `encodeITerm2` (terminal-image.ts:227-250).
pub fn encode_iterm2(base64_data: &str, options: &ITerm2EncodeOptions) -> String {
    let inline = if options.inline != Some(false) {
        "inline=1"
    } else {
        "inline=0"
    };
    let mut params: Vec<String> = vec![inline.to_string()];

    if let Some(width) = &options.width {
        params.push(format!("width={width}"));
    }
    if let Some(height) = &options.height {
        params.push(format!("height={height}"));
    }
    // `if (options.name)` — empty names are omitted (terminal-image.ts:241-244).
    if let Some(name) = options.name.as_deref().filter(|n| !n.is_empty()) {
        params.push(format!("name={}", base64_encode(name)));
    }
    if options.preserve_aspect_ratio == Some(false) {
        params.push("preserveAspectRatio=0".into());
    }

    format!("\x1b]1337;File={}:{base64_data}\x07", params.join(";"))
}

/// `Buffer.from(name, "utf8").toString("base64")` (terminal-image.ts:242).
fn base64_encode(name: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(name)
}

/// `ImageCellSize` (terminal-image.ts:252-255).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageCellSize {
    pub columns: u32,
    pub rows: u32,
}

/// `KittyImageMetadata` (terminal-image.ts:274-279 @ 4181f66).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KittyImageMetadata {
    pub image_id: u32,
    pub columns: u32,
    pub rows: u32,
    pub width_px: f64,
    pub height_px: f64,
}

/// `RegisteredKittyImageMetadata` (terminal-image.ts:282-284 @ 4181f66): the
/// public metadata plus the per-registration transmission generation.
#[derive(Debug, Clone, Copy)]
struct RegisteredKittyImageMetadata {
    metadata: KittyImageMetadata,
    transmission_generation: u64,
}

/// Metadata registry (terminal-image.ts:295): insertion-ordered map capped at
/// 1000 entries. Re-registering an id refreshes its position (`delete` + `set`
/// upstream); the oldest entry is evicted once the cap is exceeded. The queue
/// mirrors the JS `Map` first-key eviction exactly.
struct KittyImageMetadataRegistry {
    map: HashMap<u32, RegisteredKittyImageMetadata>,
    order: VecDeque<u32>,
    /// `kittyTransmissionGeneration` (terminal-image.ts:296): incremented on
    /// every registration and assigned to the registered entry.
    transmission_generation: u64,
    /// `maxKittyImageRows` (terminal-image.ts:415 @ fb0fe823): never lowered
    /// by eviction — the overlay image scan only needs an upper bound.
    max_rows: u32,
}

impl KittyImageMetadataRegistry {
    fn new() -> Self {
        KittyImageMetadataRegistry {
            map: HashMap::new(),
            order: VecDeque::new(),
            transmission_generation: 0,
            max_rows: 0,
        }
    }
}

const KITTY_IMAGE_METADATA_LIMIT: usize = 1000;

static KITTY_IMAGE_METADATA: Mutex<Option<KittyImageMetadataRegistry>> = Mutex::new(None);

fn lock_kitty_image_metadata() -> std::sync::MutexGuard<'static, Option<KittyImageMetadataRegistry>>
{
    KITTY_IMAGE_METADATA
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Clear the registry between tests (it is process-global). Also used by
/// `kitty_registry::tests`, which exercise placement reads against the same
/// registry.
#[cfg(test)]
pub(crate) fn reset_kitty_image_metadata() {
    *lock_kitty_image_metadata() = None;
}

/// `registerKittyImageMetadata` (terminal-image.ts:298-306 @ 4181f66).
pub fn register_kitty_image_metadata(metadata: KittyImageMetadata) {
    let mut guard = lock_kitty_image_metadata();
    let registry = guard.get_or_insert_with(KittyImageMetadataRegistry::new);
    // `kittyTransmissionGeneration += 1` precedes the delete+set
    // (terminal-image.ts:298-301).
    registry.transmission_generation = registry.transmission_generation.wrapping_add(1);
    let generation = registry.transmission_generation;
    if registry.map.remove(&metadata.image_id).is_some() {
        registry.order.retain(|&id| id != metadata.image_id);
    }
    registry.map.insert(
        metadata.image_id,
        RegisteredKittyImageMetadata {
            metadata,
            transmission_generation: generation,
        },
    );
    registry.order.push_back(metadata.image_id);
    // `maxKittyImageRows = Math.max(maxKittyImageRows, metadata.rows)`
    // (terminal-image.ts:419 @ fb0fe823).
    registry.max_rows = registry.max_rows.max(metadata.rows);
    if registry.map.len() > KITTY_IMAGE_METADATA_LIMIT
        && let Some(oldest_image_id) = registry.order.pop_front()
    {
        registry.map.remove(&oldest_image_id);
    }
}

/// Locate the first `\x1b_G<controls>;` command in a line (upstream regex
/// `/\x1b_G([^;]*);/`): returns `(match_index, controls, match_len)`.
fn find_kitty_command(line: &str) -> Option<(usize, &str, usize)> {
    let match_index = line.find(KITTY_PREFIX)?;
    let controls_start = match_index + KITTY_PREFIX.len();
    let semicolon = line[controls_start..].find(';')? + controls_start;
    Some((
        match_index,
        &line[controls_start..semicolon],
        semicolon + 1 - match_index,
    ))
}

/// `getRegisteredKittyImageMetadata` (terminal-image.ts:308-313 @ 4181f66).
fn get_registered_kitty_image_metadata(line: &str) -> Option<RegisteredKittyImageMetadata> {
    let (_, controls, _) = find_kitty_command(line)?;
    get_registered_kitty_image_metadata_from_controls(controls)
}

/// `getRegisteredKittyImageMetadataFromControls` (terminal-image.ts:359-362
/// @ 672000c80 / #10319): the id lookup without re-extracting the controls.
fn get_registered_kitty_image_metadata_from_controls(
    controls: &str,
) -> Option<RegisteredKittyImageMetadata> {
    // Upstream `/(?:^|,)i=(\d+)(?:,|$)/`: a whole `,`-separated control of
    // ASCII digits after `i=`.
    let image_id = controls
        .split(',')
        .filter_map(|control| control.strip_prefix("i="))
        .find(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse::<u32>().ok())?;
    let guard = lock_kitty_image_metadata();
    guard.as_ref()?.map.get(&image_id).copied()
}

/// `getExplicitKittyImageRows` (terminal-image.ts:369-374 @ 672000c80,
/// #10319): the explicit `r=` placement control, when positive.
fn get_explicit_kitty_image_rows(controls: &str) -> Option<u32> {
    let value = controls
        .split(',')
        .filter_map(|control| control.strip_prefix("r="))
        .find(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse::<u32>().ok());
    value.filter(|rows| *rows > 0)
}

/// `getKittyImageRowsFromControls` (terminal-image.ts:376-378 @ 672000c80):
/// the explicit `r=` wins over the registered metadata rows.
fn get_kitty_image_rows_from_controls(controls: &str, fallback_rows: u32) -> u32 {
    get_explicit_kitty_image_rows(controls).unwrap_or(fallback_rows)
}

/// `getKittyImageMetadata` (terminal-image.ts:315-325 @ 4181f66).
pub fn get_kitty_image_metadata(line: &str) -> Option<KittyImageMetadata> {
    get_registered_kitty_image_metadata(line).map(|registered| registered.metadata)
}

/// `ImageLineExtent` (terminal-image.ts @ fb0fe823, #11584): the cells an
/// image line draws over. Rows are relative to the line (Kitty places the
/// image at the line and extends it downward; iTerm2 lines move the cursor
/// up before drawing, so the image ends at the line). Columns are absolute,
/// with `end_col` exclusive and `None` when the image width cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLineExtent {
    pub first_row: i32,
    pub last_row: i32,
    pub start_col: usize,
    pub end_col: Option<usize>,
}

/// `getImageLineExtent` (terminal-image.ts @ fb0fe823, #11584).
pub fn get_image_line_extent(line: &str) -> Option<ImageLineExtent> {
    if let Some(kitty_start) = line.find(KITTY_PREFIX) {
        let (_, controls, _) = find_kitty_command(line)?;
        let column_value = controls
            .split(',')
            .filter_map(|control| control.strip_prefix("c="))
            .find(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<usize>().ok());
        let columns = column_value.or_else(|| {
            get_registered_kitty_image_metadata_from_controls(controls)
                .map(|metadata| metadata.metadata.columns as usize)
        });
        let start_col = crate::utils::visible_width(&line[..kitty_start]);
        let rows = get_kitty_image_placement_rows(line).unwrap_or(1);
        return Some(ImageLineExtent {
            first_row: 0,
            last_row: rows as i32 - 1,
            start_col,
            end_col: columns.map(|columns| start_col + columns),
        });
    }
    let iterm2_start = line.find(ITERM2_PREFIX)?;
    let before = &line[..iterm2_start];
    // Only a plain cell count is a known width; `auto`, pixel and percent
    // widths depend on the image.
    let rest = &line[iterm2_start..];
    let column_value = rest
        .split([';', ':'])
        .find_map(|part| part.strip_prefix("width="))
        .and_then(|value| value.parse::<usize>().ok());
    // `visible_width` counts the cursor-up sequence as text, so measure only
    // what precedes it.
    let (move_up, measured) = match cursor_up_prefix_len(before) {
        Some(prefix_len) => {
            let index = before.len() - prefix_len;
            let rows = before[index + 2..before.len() - 1].parse::<i32>().ok();
            (rows, &before[..index])
        }
        None => (None, before),
    };
    let start_col = crate::utils::visible_width(measured);
    Some(ImageLineExtent {
        first_row: move_up.map(|rows| -rows).unwrap_or(0),
        last_row: 0,
        start_col,
        end_col: column_value.map(|columns| start_col + columns),
    })
}

/// `stripImageSequences` (terminal-image.ts @ fb0fe823, #11584): remove Kitty
/// and iTerm2 image sequences, including iTerm2's cursor-up prefix, keeping
/// the text.
pub fn strip_image_sequences(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(index) = rest.find(KITTY_PREFIX) {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        match rest.find("\x1b\\") {
            Some(end) => rest = &rest[end + 2..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    // iTerm2: an optional cursor-up prefix (`\x1b[<n>A`) immediately before
    // the file sequence, then the sequence up to BEL.
    while let Some(index) = out.find(ITERM2_PREFIX) {
        let mut start = index;
        if let Some(prefix_len) = cursor_up_prefix_len(&out[..index]) {
            start = index - prefix_len;
        }
        let end = out[start..]
            .find('\x07')
            .map(|end| start + end + 1)
            .unwrap_or(out.len());
        out.replace_range(start..end, "");
    }
    out
}

/// Length of a trailing `\x1b[<digits>A` cursor-up sequence in `text`
/// (`None` when the text does not end in one).
fn cursor_up_prefix_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.last() != Some(&b'A') {
        return None;
    }
    let mut cursor = bytes.len() - 1;
    while cursor > 0 && bytes[cursor - 1].is_ascii_digit() {
        cursor -= 1;
    }
    if cursor >= 2
        && bytes[cursor - 1] == b'['
        && bytes[cursor - 2] == 0x1b
        && cursor - 2 < bytes.len() - 1
    {
        Some(bytes.len() - (cursor - 2))
    } else {
        None
    }
}

/// `getMaxKittyImageRows` (terminal-image.ts:415-431 @ fb0fe823): the
/// largest registered image height in rows, for scanning lines above the
/// viewport.
pub fn get_max_kitty_image_rows() -> usize {
    lock_kitty_image_metadata()
        .as_ref()
        .map(|registry| {
            registry
                .map
                .values()
                .map(|metadata| metadata.metadata.rows)
                .max()
                .unwrap_or(0) as usize
        })
        .unwrap_or(0)
}

/// `KittyImagePlacement` (terminal-image.ts:336-344 @ 4181f66, `rows` since
/// 672000c80 / #10319).
#[derive(Debug, Clone, PartialEq)]
pub struct KittyImagePlacement {
    pub image_id: u32,
    pub transmission_generation: u64,
    pub transmission_bytes: usize,
    pub estimated_decoded_bytes: f64,
    /// Rows the placement covers (explicit `r=` or the registered metadata).
    pub rows: u32,
    pub sequence: String,
    pub replacement_line: String,
}

/// `KITTY_PLACEMENT_CONTROL_KEYS` (terminal-image.ts:327-345 @ 4181f66).
const KITTY_PLACEMENT_CONTROL_KEYS: [&str; 17] = [
    "i", "p", "x", "y", "w", "h", "X", "Y", "c", "r", "C", "U", "z", "P", "Q", "H", "V",
];

/// `/(?:^|,)m=1(?:,|$)/.test(controls)` (terminal-image.ts:360 @ 4181f66):
/// `m=1` as a whole comma-separated control.
fn controls_have_m_1(controls: &str) -> bool {
    controls.split(',').any(|control| control == "m=1")
}

/// Read the number of rows covered by an image placement without scanning
/// its payload (`getKittyImagePlacementRows`, terminal-image.ts:413-419 @
/// 672000c80, #10319).
pub fn get_kitty_image_placement_rows(line: &str) -> Option<u32> {
    let (_, controls, _) = find_kitty_command(line)?;
    if let Some(explicit_rows) = get_explicit_kitty_image_rows(controls) {
        return Some(explicit_rows);
    }
    get_registered_kitty_image_metadata_from_controls(controls)
        .map(|metadata| metadata.metadata.rows)
}

/// Build a placement-only command for an image line emitted by `render_image`
/// (`getKittyImagePlacement`, terminal-image.ts:348-380 @ 4181f66).
pub fn get_kitty_image_placement(line: &str) -> Option<KittyImagePlacement> {
    let (match_index, controls, _) = find_kitty_command(line)?;
    let metadata = get_registered_kitty_image_metadata_from_controls(controls)?;

    // Skip `m=1` continuation chunks up to the final one
    // (terminal-image.ts:353-366). Payload bytes are base64, so the first ST
    // after the control prefix is the chunk terminator.
    let mut command_start = match_index;
    let mut command_controls = controls;
    let transmission_end = loop {
        let terminator = line[command_start + KITTY_PREFIX.len()..].find("\x1b\\")?;
        let terminator = command_start + KITTY_PREFIX.len() + terminator;
        let transmission_end = terminator + 2;
        if !controls_have_m_1(command_controls) {
            break transmission_end;
        }
        command_start = transmission_end;
        if !line[command_start..].starts_with(KITTY_PREFIX) {
            return None;
        }
        let controls_start = command_start + KITTY_PREFIX.len();
        let controls_end = line[controls_start..].find(';')?;
        command_controls = &line[controls_start..controls_start + controls_end];
    };

    // Placement controls come from the FIRST chunk (`match[1]`), filtered by
    // the whitelist; the key is everything before the first `=`
    // (terminal-image.ts:368-371).
    let kept: Vec<&str> = controls
        .split(',')
        .filter(|control| {
            let key = control.split('=').next().unwrap_or_default();
            KITTY_PLACEMENT_CONTROL_KEYS.contains(&key)
        })
        .collect();
    let sequence = format!("\x1b_Ga=p,q=2,{}\x1b\\", kept.join(","));
    let replacement_line = format!(
        "{}{}{}",
        &line[..match_index],
        sequence,
        &line[transmission_end..]
    );
    Some(KittyImagePlacement {
        image_id: metadata.metadata.image_id,
        transmission_generation: metadata.transmission_generation,
        transmission_bytes: transmission_end - match_index,
        estimated_decoded_bytes: metadata.metadata.width_px * metadata.metadata.height_px * 4.0,
        rows: get_kitty_image_rows_from_controls(controls, metadata.metadata.rows),
        sequence,
        replacement_line,
    })
}

/// `cropKittyImageLine` (terminal-image.ts:382-394 @ 4181f66): rewrite the
/// `y=`/`h=`/`r=` control keys so the terminal shows only rows
/// `hidden_rows .. hidden_rows + visible_rows` of the placed image.
pub fn crop_kitty_image_line(line: &str, hidden_rows: u32, visible_rows: u32) -> String {
    let metadata = get_kitty_image_metadata(line);
    let found = find_kitty_command(line);
    let (Some(metadata), Some((match_index, controls, match_len))) = (metadata, found) else {
        return line.to_string();
    };
    // The upstream `hiddenRows < 0` guard cannot occur with `u32`; the rest
    // mirrors terminal-image.ts:385.
    if hidden_rows >= metadata.rows || visible_rows == 0 {
        return line.to_string();
    }
    let cropped_rows = visible_rows.min(metadata.rows - hidden_rows);
    if hidden_rows == 0 && cropped_rows == metadata.rows {
        return line.to_string();
    }
    // f64 arithmetic mirrors upstream `Math.floor`/`Math.ceil` exactly.
    let height_px = metadata.height_px;
    let rows = f64::from(metadata.rows);
    let source_y = (height_px * f64::from(hidden_rows) / rows).floor();
    let source_end = (height_px * f64::from(hidden_rows + cropped_rows) / rows).ceil();
    let source_height = (height_px.min(source_end) - source_y).max(1.0);
    // Drop existing `y=`/`h=`/`r=` controls (upstream `/^[yhr]=/`).
    let mut cropped_controls: Vec<String> = controls
        .split(',')
        .filter(|control| {
            !control.starts_with("y=") && !control.starts_with("h=") && !control.starts_with("r=")
        })
        .map(str::to_string)
        .collect();
    // Rust's `{}` formats integral f64 without a decimal point, matching the
    // JS template-string interpolation upstream.
    cropped_controls.push(format!("y={source_y}"));
    cropped_controls.push(format!("h={source_height}"));
    cropped_controls.push(format!("r={cropped_rows}"));
    format!(
        "{}\x1b_G{};{}",
        &line[..match_index],
        cropped_controls.join(","),
        &line[match_index + match_len..]
    )
}

/// `calculateImageCellSize` (terminal-image.ts:449-486 @ 7cf037c21).
/// Mirrors upstream's f64 arithmetic exactly so results match
/// `Math.floor`/`Math.ceil` behavior. Without `optimize_aspect_ratio` the
/// ceiling placement is used; Kitty passes true to pick the less distorted
/// of the ceiling and one-cell-smaller counts.
pub fn calculate_image_cell_size(
    image_dimensions: ImageDimensions,
    max_width_cells: f64,
    max_height_cells: Option<f64>,
    cell_dimensions: CellDimensions,
) -> ImageCellSize {
    calculate_image_cell_size_with_aspect(
        image_dimensions,
        max_width_cells,
        max_height_cells,
        cell_dimensions,
        false,
    )
}

/// [`calculate_image_cell_size`] with the Kitty aspect-ratio optimization toggled.
pub fn calculate_image_cell_size_with_aspect(
    image_dimensions: ImageDimensions,
    max_width_cells: f64,
    max_height_cells: Option<f64>,
    cell_dimensions: CellDimensions,
    optimize_aspect_ratio: bool,
) -> ImageCellSize {
    let max_width = max_width_cells.floor().max(1.0);
    let max_height = max_height_cells.map(|h| h.floor().max(1.0));
    let image_width = image_dimensions.width_px.max(1.0);
    let image_height = image_dimensions.height_px.max(1.0);

    let width_scale = (max_width * cell_dimensions.width_px) / image_width;
    let height_scale = match max_height {
        Some(h) => (h * cell_dimensions.height_px) / image_height,
        None => width_scale,
    };
    let scale = width_scale.min(height_scale);

    let scaled_width_px = image_width * scale;
    let scaled_height_px = image_height * scale;
    let mut columns = (scaled_width_px / cell_dimensions.width_px)
        .ceil()
        .max(1.0)
        .min(max_width);
    let height_rows = scaled_height_px / cell_dimensions.height_px;
    let mut rows = height_rows.ceil().max(1.0);
    if let Some(h) = max_height {
        rows = rows.min(h);
    }

    if !optimize_aspect_ratio {
        return ImageCellSize {
            columns: columns as u32,
            rows: rows as u32,
        };
    }

    // #8938 (`7cf037c21`): reduce Kitty's cell-aligned distortion without
    // shrinking iTerm2 reservations.
    if width_scale <= height_scale {
        let ideal_rows = (columns * cell_dimensions.width_px * image_height)
            / (image_width * cell_dimensions.height_px);
        rows = choose_less_distorted_cell_count(rows, ideal_rows);
    } else {
        let ideal_columns = (rows * cell_dimensions.height_px * image_width)
            / (image_height * cell_dimensions.width_px);
        columns = choose_less_distorted_cell_count(columns, ideal_columns);
    }

    ImageCellSize {
        columns: columns as u32,
        rows: rows as u32,
    }
}

/// `chooseLessDistortedCellCount` (terminal-image.ts:440-447 @ 7cf037c21):
/// the ceiling count or one less, whichever is closer to the ideal count.
fn choose_less_distorted_cell_count(upper_count: f64, ideal_count: f64) -> f64 {
    if upper_count <= 1.0 {
        return upper_count;
    }

    let lower_count = upper_count - 1.0;
    let upper_distortion = (upper_count / ideal_count).max(ideal_count / upper_count);
    let lower_distortion = (lower_count / ideal_count).max(ideal_count / lower_count);
    if lower_distortion < upper_distortion {
        lower_count
    } else {
        upper_count
    }
}

/// `calculateImageRows` (terminal-image.ts:283-289).
pub fn calculate_image_rows(
    image_dimensions: ImageDimensions,
    target_width_cells: f64,
    cell_dimensions: CellDimensions,
) -> u32 {
    calculate_image_cell_size(image_dimensions, target_width_cells, None, cell_dimensions).rows
}

/// `Buffer.from(base64Data, "base64")` (terminal-image.ts:293). Strict engine
/// vs. Node's lenient decoder — see module-level Intentional differences.
fn decode_base64(base64_data: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(base64_data)
        .ok()
}

/// `getPngDimensions` (terminal-image.ts:291-310).
pub fn get_png_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let buffer = decode_base64(base64_data)?;

    if buffer.len() < 24 {
        return None;
    }

    if buffer[0] != 0x89 || buffer[1] != 0x50 || buffer[2] != 0x4e || buffer[3] != 0x47 {
        return None;
    }

    let width = u32::from_be_bytes([buffer[16], buffer[17], buffer[18], buffer[19]]);
    let height = u32::from_be_bytes([buffer[20], buffer[21], buffer[22], buffer[23]]);

    Some(ImageDimensions {
        width_px: width as f64,
        height_px: height as f64,
    })
}

/// `getJpegDimensions` (terminal-image.ts:312-353).
pub fn get_jpeg_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let buffer = decode_base64(base64_data)?;

    if buffer.len() < 2 {
        return None;
    }

    if buffer[0] != 0xff || buffer[1] != 0xd8 {
        return None;
    }

    let mut offset = 2usize;
    while offset + 9 < buffer.len() {
        if buffer[offset] != 0xff {
            offset += 1;
            continue;
        }

        let marker = buffer[offset + 1];

        if (0xc0..=0xc2).contains(&marker) {
            let height = u16::from_be_bytes([buffer[offset + 5], buffer[offset + 6]]);
            let width = u16::from_be_bytes([buffer[offset + 7], buffer[offset + 8]]);
            return Some(ImageDimensions {
                width_px: width as f64,
                height_px: height as f64,
            });
        }

        if offset + 3 >= buffer.len() {
            return None;
        }
        let length = u16::from_be_bytes([buffer[offset + 2], buffer[offset + 3]]);
        if length < 2 {
            return None;
        }
        offset += 2 + length as usize;
    }

    None
}

/// `getGifDimensions` (terminal-image.ts:355-375).
pub fn get_gif_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let buffer = decode_base64(base64_data)?;

    if buffer.len() < 10 {
        return None;
    }

    if &buffer[..6] != b"GIF87a" && &buffer[..6] != b"GIF89a" {
        return None;
    }

    let width = u16::from_le_bytes([buffer[6], buffer[7]]);
    let height = u16::from_le_bytes([buffer[8], buffer[9]]);

    Some(ImageDimensions {
        width_px: width as f64,
        height_px: height as f64,
    })
}

/// `getWebpDimensions` (terminal-image.ts:377-414).
pub fn get_webp_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let buffer = decode_base64(base64_data)?;

    if buffer.len() < 30 {
        return None;
    }

    if &buffer[..4] != b"RIFF" || &buffer[8..12] != b"WEBP" {
        return None;
    }

    let chunk = &buffer[12..16];
    if chunk == b"VP8 " {
        let width = u16::from_le_bytes([buffer[26], buffer[27]]) & 0x3fff;
        let height = u16::from_le_bytes([buffer[28], buffer[29]]) & 0x3fff;
        return Some(ImageDimensions {
            width_px: width as f64,
            height_px: height as f64,
        });
    } else if chunk == b"VP8L" {
        let bits = u32::from_le_bytes([buffer[21], buffer[22], buffer[23], buffer[24]]);
        let width = (bits & 0x3fff) + 1;
        let height = ((bits >> 14) & 0x3fff) + 1;
        return Some(ImageDimensions {
            width_px: width as f64,
            height_px: height as f64,
        });
    } else if chunk == b"VP8X" {
        let width =
            (u32::from(buffer[24]) | u32::from(buffer[25]) << 8 | u32::from(buffer[26]) << 16) + 1;
        let height =
            (u32::from(buffer[27]) | u32::from(buffer[28]) << 8 | u32::from(buffer[29]) << 16) + 1;
        return Some(ImageDimensions {
            width_px: width as f64,
            height_px: height as f64,
        });
    }

    None
}

/// `getImageDimensions` (terminal-image.ts:416-430).
pub fn get_image_dimensions(base64_data: &str, mime_type: &str) -> Option<ImageDimensions> {
    match mime_type {
        "image/png" => get_png_dimensions(base64_data),
        "image/jpeg" => get_jpeg_dimensions(base64_data),
        "image/gif" => get_gif_dimensions(base64_data),
        "image/webp" => get_webp_dimensions(base64_data),
        _ => None,
    }
}

/// Result of `renderImage` (terminal-image.ts:432-434).
#[derive(Debug, Clone, PartialEq)]
pub struct RenderImageResult {
    pub sequence: String,
    pub rows: u32,
    pub image_id: Option<u32>,
}

/// `renderImage` (terminal-image.ts:571-614 @ 4181f66; the pre-registry
/// revision was :432-466).
pub fn render_image(
    base64_data: &str,
    image_dimensions: ImageDimensions,
    options: &ImageRenderOptions,
) -> Option<RenderImageResult> {
    let caps = get_capabilities();

    // `if (!caps.images) return null` (terminal-image.ts:439-441).
    caps.images?;

    // `options.maxWidthCells ?? 80` (terminal-image.ts:443).
    let max_width = options.max_width_cells.unwrap_or(80.0);
    // Reduce Kitty's cell-aligned distortion without shrinking iTerm2
    // reservations (terminal-image.ts:647-655 @ 7cf037c21).
    let size = calculate_image_cell_size_with_aspect(
        image_dimensions,
        max_width,
        options.max_height_cells,
        get_cell_dimensions(),
        caps.images == Some(ImageProtocol::Kitty),
    );

    if caps.images == Some(ImageProtocol::Kitty) {
        // `registerKittyImageMetadata(...)` (terminal-image.ts:586-594 @
        // 4181f66): registration happens before encoding, only with an
        // explicit image id.
        if let Some(image_id) = options.image_id {
            register_kitty_image_metadata(KittyImageMetadata {
                image_id,
                columns: size.columns,
                rows: size.rows,
                width_px: image_dimensions.width_px,
                height_px: image_dimensions.height_px,
            });
        }
        let sequence = encode_kitty(
            base64_data,
            &KittyEncodeOptions {
                columns: Some(size.columns),
                rows: Some(size.rows),
                image_id: options.image_id,
                move_cursor: options.move_cursor,
            },
        );
        return Some(RenderImageResult {
            sequence,
            rows: size.rows,
            image_id: options.image_id,
        });
    }

    // iterm2
    let sequence = encode_iterm2(
        base64_data,
        &ITerm2EncodeOptions {
            width: Some(size.columns.to_string()),
            height: Some("auto".to_string()),
            preserve_aspect_ratio: Some(options.preserve_aspect_ratio.unwrap_or(true)),
            ..Default::default()
        },
    );
    Some(RenderImageResult {
        sequence,
        rows: size.rows,
        image_id: None,
    })
}

/// Longest URL that [`hyperlink`] wraps in an OSC 8 sequence
/// (`MAX_HYPERLINK_URL_LENGTH`, terminal-image.ts:796-797 @ fb0fe823).
/// Real links are far shorter.
pub const MAX_HYPERLINK_URL_LENGTH: usize = 8192;

/// `hyperlink` (terminal-image.ts:799-817 @ fb0fe823). URLs longer than
/// [`MAX_HYPERLINK_URL_LENGTH`] are not linked (#12416): wrapping re-opens
/// the link on every line with the full URL, so a multi-megabyte URL would
/// grow memory quadratically.
pub fn hyperlink(text: &str, url: &str) -> String {
    if url.chars().count() > MAX_HYPERLINK_URL_LENGTH {
        return text.to_owned();
    }
    format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
}

/// `imageFallback` (terminal-image.ts:482-487).
pub fn image_fallback(
    mime_type: &str,
    dimensions: Option<ImageDimensions>,
    filename: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    // Upstream `if (filename)` treats "" as falsy and skips it; an empty
    // name must not leave a dangling space in the placeholder.
    if let Some(filename) = filename.filter(|name| !name.is_empty()) {
        parts.push(filename.to_string());
    }
    parts.push(format!("[{mime_type}]"));
    if let Some(dimensions) = dimensions {
        parts.push(format!("{}x{}", dimensions.width_px, dimensions.height_px));
    }
    format!("[Image: {}]", parts.join(" "))
}

/// Serializes tests that mutate process-global state (capabilities cache,
/// Kitty metadata registry); cargo runs tests in one binary
/// with parallel threads. Shared between the `terminal_image` and
/// `kitty_registry` test modules.
#[cfg(test)]
pub(crate) static TEST_STATE_LOCK: Mutex<()> = Mutex::new(());

/// Serializes every test that mutates the process-global terminal
/// capabilities, across modules. Each suite used to keep a private lock, which
/// let a concurrent markdown/image/main-screen test overwrite the capabilities
/// an alt-screen test had just pinned (B07/Kitty review observation).
#[cfg(test)]
pub(crate) static TEST_CAPS_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// `withEnv` (terminal-image.test.ts:37-55): clears every capability env
    /// var, applies `overrides` (None = unset), runs `f`, then restores.
    fn with_env(overrides: &[(&str, Option<&str>)], f: impl FnOnce()) {
        const ENV_KEYS: [&str; 18] = [
            "TERM",
            "ORCA_IMAGE_PROTOCOL",
            "ALACRITTY_WINDOW_ID",
            "TERM_PROGRAM",
            "TERMINAL_EMULATOR",
            "COLORTERM",
            "TMUX",
            "KITTY_WINDOW_ID",
            "GHOSTTY_RESOURCES_DIR",
            "WEZTERM_PANE",
            "ITERM_SESSION_ID",
            "WT_SESSION",
            "CMUX_WORKSPACE_ID",
            "WARP_SESSION_ID",
            "WARP_TERMINAL_SESSION_UUID",
            "RPI_HYPERLINKS",
            "RPI_IMAGE_PROTOCOL",
            "RPI_TRUE_COLOR",
        ];
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let saved: Vec<(&str, Option<String>)> = ENV_KEYS
            .iter()
            .map(|&k| (k, std::env::var(k).ok()))
            .collect();
        for &k in &ENV_KEYS {
            rpi_test_env::remove_var(k);
        }
        for (k, v) in overrides {
            match v {
                Some(v) => rpi_test_env::set_var(k, v),
                None => rpi_test_env::remove_var(k),
            }
        }
        f();
        for (k, v) in saved {
            match v {
                Some(v) => rpi_test_env::set_var(k, v),
                None => rpi_test_env::remove_var(k),
            }
        }
    }

    /// Guards tests that read/write the capabilities cache and cell dimension
    /// globals. Takes the shared caps lock after `TEST_STATE_LOCK` so a
    /// concurrent markdown/image/alt-screen test cannot overwrite the
    /// capabilities under test (same order as the other suites).
    fn with_globals(f: impl FnOnce()) {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _caps = TEST_CAPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        f();
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    const KITTY_CAPS: TerminalCapabilities = TerminalCapabilities {
        images: Some(ImageProtocol::Kitty),
        true_color: true,
        hyperlinks: true,
    };

    // ── isImageLine ────────────────────────────────────────────────────────

    #[test]
    fn test_is_image_line_detects_iterm2_sequence_at_start_of_line() {
        // iTerm2 image escape sequence: ESC ]1337;File=...
        let iterm2_image_line = "\x1b]1337;File=size=100,100;inline=1:base64encodeddata==\x07";
        assert!(is_image_line(iterm2_image_line));
    }

    #[test]
    fn test_is_image_line_detects_iterm2_sequence_with_text_before_it() {
        // Simulating a line that has text then image data (bug scenario)
        let line_with_text_and_image =
            "Some text \x1b]1337;File=size=100,100;inline=1:base64data==\x07 more text";
        assert!(is_image_line(line_with_text_and_image));
    }

    #[test]
    fn test_is_image_line_detects_iterm2_sequence_in_middle_of_long_line() {
        // Simulate a very long line with image data in the middle
        let long_line_with_image =
            "Text before image...\x1b]1337;File=inline=1:verylongbase64data==...text after"
                .to_string();
        assert!(is_image_line(&long_line_with_image));
    }

    #[test]
    fn test_is_image_line_detects_iterm2_sequence_at_end_of_line() {
        let line_with_image_at_end =
            "Regular text ending with \x1b]1337;File=inline=1:base64data==\x07";
        assert!(is_image_line(line_with_image_at_end));
    }

    #[test]
    fn test_is_image_line_detects_minimal_iterm2_sequence() {
        let minimal_image_line = "\x1b]1337;File=:\x07";
        assert!(is_image_line(minimal_image_line));
    }

    #[test]
    fn test_is_image_line_detects_kitty_sequence_at_start_of_line() {
        // Kitty image escape sequence: ESC _G
        let kitty_image_line = "\x1b_Ga=T,f=100,t=f,d=base64data...\x1b\\\x1b_Gm=i=1;\x1b\\";
        assert!(is_image_line(kitty_image_line));
    }

    #[test]
    fn test_is_image_line_detects_kitty_sequence_with_text_before_it() {
        // Bug scenario: text + image data in same line
        let line_with_text_and_kitty_image =
            "Output: \x1b_Ga=T,f=100;data...\x1b\\\x1b_Gm=i=1;\x1b\\";
        assert!(is_image_line(line_with_text_and_kitty_image));
    }

    #[test]
    fn test_is_image_line_detects_kitty_sequence_with_padding() {
        // Kitty protocol adds padding to escape sequences
        let kitty_with_padding = "  \x1b_Ga=T,f=100...\x1b\\\x1b_Gm=i=1;\x1b\\  ";
        assert!(is_image_line(kitty_with_padding));
    }

    #[test]
    fn test_is_image_line_detects_sequences_in_very_long_lines() {
        // This simulates the crash scenario: a line with 304,401 chars
        // containing image escape sequences somewhere
        let base64_char = "A".repeat(100); // 100 chars of base64-like data
        let image_sequence = "\x1b]1337;File=size=800,600;inline=1:";

        // Build a long line with image sequence
        let long_line = format!(
            "Text prefix {image_sequence}{} suffix",
            base64_char.repeat(3000)
        ); // ~300,000 chars

        assert!(long_line.len() > 300000);
        assert!(is_image_line(&long_line));
    }

    #[test]
    fn test_is_image_line_detects_sequences_when_terminal_doesnt_support_images() {
        // The bug occurred when getImageEscapePrefix() returned null;
        // isImageLine should still detect image sequences regardless
        let line_with_image =
            "Read image file [image/jpeg]\x1b]1337;File=inline=1:base64data==\x07";
        assert!(is_image_line(line_with_image));
    }

    #[test]
    fn test_is_image_line_detects_sequences_with_ansi_codes_before_them() {
        // Text might have ANSI styling before image data
        let line_with_ansi_and_image = "\x1b[31mError output \x1b]1337;File=inline=1:image==\x07";
        assert!(is_image_line(line_with_ansi_and_image));
    }

    #[test]
    fn test_is_image_line_detects_sequences_with_ansi_codes_after_them() {
        let line_with_image_and_ansi =
            "\x1b_Ga=T,f=100:data...\x1b\\\x1b_Gm=i=1;\x1b\\\x1b[0m reset";
        assert!(is_image_line(line_with_image_and_ansi));
    }

    #[test]
    fn test_is_image_line_rejects_plain_text_lines() {
        let plain_text = "This is just a regular text line without any escape sequences";
        assert!(!is_image_line(plain_text));
    }

    #[test]
    fn test_is_image_line_rejects_lines_with_only_ansi_codes() {
        let ansi_text = "\x1b[31mRed text\x1b[0m and \x1b[32mgreen text\x1b[0m";
        assert!(!is_image_line(ansi_text));
    }

    #[test]
    fn test_is_image_line_rejects_lines_with_cursor_movement_codes() {
        let cursor_codes = "\x1b[1A\x1b[2KLine cleared and moved up";
        assert!(!is_image_line(cursor_codes));
    }

    #[test]
    fn test_is_image_line_rejects_partial_iterm2_sequences() {
        // Similar prefix but missing the complete sequence
        let partial_sequence = "Some text with ]1337;File but missing ESC at start";
        assert!(!is_image_line(partial_sequence));
    }

    #[test]
    fn test_is_image_line_rejects_partial_kitty_sequences() {
        // Similar prefix but missing the complete sequence
        let partial_sequence = "Some text with _G but missing ESC at start";
        assert!(!is_image_line(partial_sequence));
    }

    #[test]
    fn test_is_image_line_rejects_empty_lines() {
        assert!(!is_image_line(""));
    }

    #[test]
    fn test_is_image_line_rejects_newline_only_lines() {
        assert!(!is_image_line("\n"));
        assert!(!is_image_line("\n\n"));
    }

    #[test]
    fn test_is_image_line_detects_mixed_kitty_and_iterm2_sequences() {
        let mixed_line = "Kitty: \x1b_Ga=T...\x1b\\\x1b_Gm=i=1;\x1b\\ iTerm2: \x1b]1337;File=inline=1:data==\x07";
        assert!(is_image_line(mixed_line));
    }

    #[test]
    fn test_is_image_line_detects_multiple_text_and_image_segments() {
        let complex_line = "Start \x1b]1337;File=img1==\x07 middle \x1b]1337;File=img2==\x07 end";
        assert!(is_image_line(complex_line));
    }

    #[test]
    fn test_is_image_line_does_not_falsely_detect_file_paths() {
        // File path might contain "1337" or "File" but without escape sequences
        let file_path_line = "/path/to/File_1337_backup/image.jpg";
        assert!(!is_image_line(file_path_line));
    }

    // ── detectCapabilities ─────────────────────────────────────────────────

    #[test]
    fn test_detect_capabilities_defaults_to_hyperlinks_false_for_unknown_terminals() {
        with_env(&[], || {
            let caps = detect_capabilities();
            assert!(!caps.hyperlinks);
            assert_eq!(caps.images, None);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_truecolor_for_unidentified_windows_consoles() {
        // terminal-image.ts:121-127 @ 4181f66 (fa07e7bd9): a Windows console
        // that matches no known terminal (no WT_SESSION, no COLORTERM hint)
        // still gets truecolor, with hyperlinks off.
        with_env(&[("TERM", Some("xterm-256color"))], || {
            let caps = detect_capabilities_inner(true, || false);
            assert!(caps.true_color);
            assert!(!caps.hyperlinks);
            assert_eq!(caps.images, None);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_truecolor_from_direct_color_term() {
        // terminal-image.ts:75 @ b4afdddf: a `-direct` TERM suffix is a
        // truecolor hint (terminal-image.test.ts:446-450, `xterm-direct`).
        with_env(&[("TERM", Some("xterm-direct"))], || {
            let caps = detect_capabilities_with(|| false);
            assert!(caps.true_color);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_hyperlinks_under_tmux_when_client_forwards_them() {
        with_env(
            &[
                ("TMUX", Some("/tmp/tmux-1000/default,1234,0")),
                ("TERM_PROGRAM", Some("ghostty")),
            ],
            || {
                let caps = detect_capabilities_with(|| true);
                assert!(caps.hyperlinks);
                assert_eq!(caps.images, None);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_disables_hyperlinks_under_tmux_when_client_does_not_forward() {
        with_env(
            &[
                ("TMUX", Some("/tmp/tmux-1000/default,1234,0")),
                ("TERM_PROGRAM", Some("ghostty")),
            ],
            || {
                let caps = detect_capabilities_with(|| false);
                assert!(!caps.hyperlinks);
                assert_eq!(caps.images, None);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_checks_tmux_capability_when_term_starts_with_tmux() {
        with_env(
            &[
                ("TERM", Some("tmux-256color")),
                ("TERM_PROGRAM", Some("iterm.app")),
            ],
            || {
                let caps = detect_capabilities_with(|| true);
                assert!(caps.hyperlinks);
                assert_eq!(caps.images, None);

                let caps2 = detect_capabilities_with(|| false);
                assert!(!caps2.hyperlinks);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_forces_hyperlinks_false_when_term_starts_with_screen() {
        with_env(&[("TERM", Some("screen-256color"))], || {
            let caps = detect_capabilities();
            assert!(!caps.hyperlinks);
            assert_eq!(caps.images, None);
        });
    }

    // #10618 (terminal-image.test.ts @ 23b38e60): screen drops 24-bit color
    // despite an inherited COLORTERM; -direct, RPI_TRUE_COLOR and capability
    // overrides still opt in.
    #[test]
    fn test_detect_capabilities_ignores_colorterm_under_screen() {
        with_env(
            &[
                ("TERM", Some("screen.xterm-256color")),
                ("COLORTERM", Some("truecolor")),
            ],
            || {
                let caps = detect_capabilities();
                assert!(!caps.true_color, "screen ignores COLORTERM=truecolor");
            },
        );
        with_env(
            &[("TERM", Some("screen-direct")), ("COLORTERM", None)],
            || {
                let caps = detect_capabilities();
                assert!(caps.true_color, "screen-direct opts into truecolor");
            },
        );
        with_env(
            &[
                ("TERM", Some("screen-256color")),
                ("COLORTERM", Some("truecolor")),
                ("RPI_TRUE_COLOR", Some("1")),
            ],
            || {
                let caps = detect_capabilities();
                assert!(caps.true_color, "RPI_TRUE_COLOR=1 still overrides");
            },
        );
        with_env(
            &[
                ("TERM", Some("screen-256color")),
                ("COLORTERM", Some("truecolor")),
            ],
            || {
                reset_capabilities_cache();
                set_capability_overrides(TerminalCapabilityOverrides {
                    true_color: Some(true),
                    ..Default::default()
                });
                assert!(
                    get_capabilities().true_color,
                    "programmatic override still opts in"
                );
                set_capability_overrides(TerminalCapabilityOverrides::default());
                reset_capabilities_cache();
            },
        );
    }

    #[test]
    fn test_detect_capabilities_enables_hyperlinks_for_ghostty() {
        with_env(&[("TERM_PROGRAM", Some("ghostty"))], || {
            let caps = detect_capabilities();
            assert!(caps.hyperlinks);
        });
    }

    #[test]
    fn test_detect_capabilities_does_not_disable_ghostty_images_solely_because_cmux_is_present() {
        with_env(
            &[
                ("TERM_PROGRAM", Some("ghostty")),
                ("CMUX_WORKSPACE_ID", Some("workspace")),
            ],
            || {
                let caps = detect_capabilities();
                assert_eq!(caps.images, Some(ImageProtocol::Kitty));
                assert!(caps.hyperlinks);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_enables_hyperlinks_for_kitty() {
        with_env(&[("KITTY_WINDOW_ID", Some("1"))], || {
            let caps = detect_capabilities();
            assert!(caps.hyperlinks);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_hyperlinks_for_wezterm() {
        with_env(&[("WEZTERM_PANE", Some("0"))], || {
            let caps = detect_capabilities();
            assert!(caps.hyperlinks);
        });
    }

    // terminal-image.test.ts: "enables kitty images and hyperlinks for
    // Herdr" (#10774).
    #[test]
    fn test_detect_capabilities_enables_kitty_images_for_herdr() {
        with_env(
            &[
                ("TERM_PROGRAM", Some("herdr")),
                // A leaked Kitty variable must not change the Herdr branch
                // (it is checked before the Kitty one).
                ("KITTY_WINDOW_ID", Some("1")),
            ],
            || {
                let caps = detect_capabilities();
                assert_eq!(caps.images, Some(ImageProtocol::Kitty));
                assert!(caps.hyperlinks);
            },
        );
        // RPI_HYPERLINKS=0 still disables hyperlinks (the override layer).
        with_env(
            &[
                ("TERM_PROGRAM", Some("herdr")),
                ("RPI_HYPERLINKS", Some("0")),
            ],
            || {
                let caps = detect_capabilities();
                assert!(!caps.hyperlinks);
            },
        );
    }

    // terminal-image.test.ts: Rex gets OSC 8, truecolor and kitty images
    // (#11131/#11150/#11183).
    #[test]
    fn test_detect_capabilities_enables_rex_kitty_images_and_truecolor() {
        with_env(
            &[("TERM_PROGRAM", Some("rex")), ("COLORTERM", None)],
            || {
                let caps = detect_capabilities();
                assert_eq!(caps.images, Some(ImageProtocol::Kitty));
                assert!(caps.true_color);
                assert!(caps.hyperlinks);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_enables_images_and_hyperlinks_for_warp_via_term_program() {
        with_env(&[("TERM_PROGRAM", Some("WarpTerminal"))], || {
            let caps = detect_capabilities();
            assert_eq!(caps.images, Some(ImageProtocol::Kitty));
            assert!(caps.true_color);
            assert!(caps.hyperlinks);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_images_and_hyperlinks_for_warp_via_warp_session_id() {
        with_env(&[("WARP_SESSION_ID", Some("some-session-id"))], || {
            let caps = detect_capabilities();
            assert_eq!(caps.images, Some(ImageProtocol::Kitty));
            assert!(caps.true_color);
            assert!(caps.hyperlinks);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_images_and_hyperlinks_for_warp_via_warp_terminal_session_uuid()
     {
        with_env(
            &[(
                "WARP_TERMINAL_SESSION_UUID",
                Some("d0e1a2e5-7ca7-44cd-9037-ac7222011161"),
            )],
            || {
                let caps = detect_capabilities();
                assert_eq!(caps.images, Some(ImageProtocol::Kitty));
                assert!(caps.true_color);
                assert!(caps.hyperlinks);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_disables_images_for_warp_inside_tmux() {
        with_env(
            &[
                ("TERM_PROGRAM", Some("WarpTerminal")),
                ("TMUX", Some("/tmp/tmux-1000/default,1234,0")),
                ("TERM", Some("tmux-256color")),
            ],
            || {
                let caps = detect_capabilities_with(|| true);
                assert_eq!(caps.images, None);
                assert!(caps.hyperlinks);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_enables_hyperlinks_for_iterm2() {
        with_env(&[("TERM_PROGRAM", Some("iterm.app"))], || {
            let caps = detect_capabilities();
            assert!(caps.hyperlinks);
        });
    }

    #[test]
    fn test_detect_capabilities_enables_hyperlinks_for_vscode() {
        with_env(&[("TERM_PROGRAM", Some("vscode"))], || {
            let caps = detect_capabilities();
            assert!(caps.hyperlinks);
        });
    }

    /// "enables Alacritty capabilities for Zed" (terminal-image.test.ts:404-408,
    /// 649214477 / #8828).
    #[test]
    fn test_detect_capabilities_enables_alacritty_capabilities_for_zed() {
        with_env(&[("TERM_PROGRAM", Some("zed"))], || {
            assert_eq!(
                detect_capabilities(),
                TerminalCapabilities {
                    images: None,
                    true_color: true,
                    hyperlinks: true,
                }
            );
        });
    }

    #[test]
    fn orca_and_alacritty_capability_matrix() {
        with_env(
            &[
                ("TERM_PROGRAM", Some("orca")),
                ("ORCA_IMAGE_PROTOCOL", Some("kitty")),
            ],
            || assert_eq!(detect_capabilities(), KITTY_CAPS),
        );
        with_env(&[("TERM_PROGRAM", Some("orca"))], || {
            assert_eq!(detect_capabilities().images, None);
        });
        for overrides in [
            &[("TERM_PROGRAM", Some("alacritty"))][..],
            &[("TERM", Some("alacritty-direct"))][..],
            &[("ALACRITTY_WINDOW_ID", Some("1"))][..],
        ] {
            with_env(overrides, || {
                assert_eq!(
                    detect_capabilities(),
                    TerminalCapabilities {
                        images: None,
                        true_color: true,
                        hyperlinks: true,
                    }
                );
            });
        }
    }

    /// "applies environment overrides" (terminal-image.test.ts:228-238,
    /// e86823096 / #8665).
    #[test]
    fn test_detect_capabilities_applies_environment_overrides() {
        with_env(
            &[
                ("RPI_HYPERLINKS", Some("1")),
                ("RPI_IMAGE_PROTOCOL", Some("kitty")),
                ("RPI_TRUE_COLOR", Some("1")),
            ],
            || {
                assert_eq!(
                    detect_capabilities(),
                    TerminalCapabilities {
                        images: Some(ImageProtocol::Kitty),
                        true_color: true,
                        hyperlinks: true,
                    }
                );
            },
        );
        with_env(
            &[
                ("TERM_PROGRAM", Some("iterm.app")),
                ("RPI_HYPERLINKS", Some("0")),
                ("RPI_IMAGE_PROTOCOL", Some("none")),
                ("RPI_TRUE_COLOR", Some("0")),
            ],
            || {
                assert_eq!(
                    detect_capabilities(),
                    TerminalCapabilities {
                        images: None,
                        true_color: false,
                        hyperlinks: false,
                    }
                );
            },
        );
    }

    /// "preserves auto-detection for auto environment overrides"
    /// (terminal-image.test.ts:240-254): unrecognized values ("auto") leave
    /// the detected capabilities untouched.
    #[test]
    fn test_detect_capabilities_preserves_auto_detection_for_auto_overrides() {
        with_env(
            &[
                ("TERM_PROGRAM", Some("ghostty")),
                ("RPI_HYPERLINKS", Some("auto")),
                ("RPI_IMAGE_PROTOCOL", Some("auto")),
                ("RPI_TRUE_COLOR", Some("auto")),
            ],
            || {
                assert_eq!(
                    detect_capabilities(),
                    TerminalCapabilities {
                        images: Some(ImageProtocol::Kitty),
                        true_color: true,
                        hyperlinks: true,
                    }
                );
            },
        );
    }

    /// "applies and clears programmatic overrides"
    /// (terminal-image.test.ts:256-268).
    #[test]
    fn test_capability_overrides_apply_and_clear() {
        // `with_env` alone serializes against the other capability tests via
        // `TEST_STATE_LOCK` (nesting `with_globals` inside would deadlock on
        // the same non-reentrant lock).
        with_env(
            &[
                ("RPI_HYPERLINKS", Some("1")),
                ("RPI_IMAGE_PROTOCOL", Some("kitty")),
                ("RPI_TRUE_COLOR", Some("1")),
            ],
            || {
                set_capability_overrides(TerminalCapabilityOverrides {
                    images: Some(None),
                    true_color: Some(false),
                    hyperlinks: Some(false),
                });
                assert_eq!(
                    get_capabilities(),
                    TerminalCapabilities {
                        images: None,
                        true_color: false,
                        hyperlinks: false,
                    }
                );
                set_capability_overrides(TerminalCapabilityOverrides::default());
                assert_eq!(
                    get_capabilities(),
                    TerminalCapabilities {
                        images: Some(ImageProtocol::Kitty),
                        true_color: true,
                        hyperlinks: true,
                    }
                );
                // Cleanup mirrors the upstream `finally` block.
                set_capability_overrides(TerminalCapabilityOverrides::default());
                reset_capabilities_cache();
            },
        );
    }

    /// "bypasses the tmux probe when hyperlinks are overridden"
    /// (terminal-image.test.ts:270-284): the constant closure replaces the
    /// probe so it is never spawned.
    #[test]
    fn test_detect_capabilities_bypasses_tmux_probe_when_hyperlinks_overridden() {
        let probed = std::sync::atomic::AtomicBool::new(false);
        with_env(
            &[
                ("TMUX", Some("/tmp/tmux-1000/default,1234,0")),
                ("RPI_HYPERLINKS", Some("1")),
                ("RPI_IMAGE_PROTOCOL", Some("kitty")),
            ],
            || {
                let caps = detect_capabilities_with(|| {
                    probed.store(true, std::sync::atomic::Ordering::SeqCst);
                    false
                });
                assert!(!probed.load(std::sync::atomic::Ordering::SeqCst));
                assert!(caps.hyperlinks);
                assert_eq!(caps.images, Some(ImageProtocol::Kitty));
            },
        );
    }

    /// `setCapabilityOverrides` no-ops (keeps the cache) when the overrides
    /// are unchanged (terminal-image.ts:171-177).
    #[test]
    fn test_set_capability_overrides_noop_when_unchanged() {
        with_globals(|| {
            set_capability_overrides(TerminalCapabilityOverrides {
                images: Some(None),
                true_color: None,
                hyperlinks: None,
            });
            // Prime the cache with the override applied.
            let cached = get_capabilities();
            assert_eq!(cached.images, None);
            // Same overrides again: the cache must stay populated (the
            // identity check via an env that would change detection).
            set_capability_overrides(TerminalCapabilityOverrides {
                images: Some(None),
                true_color: None,
                hyperlinks: None,
            });
            assert_eq!(get_capabilities(), cached);
            // Cleanup.
            set_capability_overrides(TerminalCapabilityOverrides::default());
            reset_capabilities_cache();
        });
    }

    #[test]
    fn test_detect_capabilities_enables_truecolor_and_hyperlinks_for_windows_terminal_outside_multiplexers()
     {
        with_env(
            &[
                ("WT_SESSION", Some("session")),
                ("TERM", Some("xterm-256color")),
            ],
            || {
                let caps = detect_capabilities();
                assert!(caps.true_color);
                assert!(caps.hyperlinks);
                assert_eq!(caps.images, None);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_enables_truecolor_without_hyperlinks_for_jetbrains_terminal() {
        with_env(
            &[
                ("TERMINAL_EMULATOR", Some("JetBrains-JediTerm")),
                ("TERM", Some("xterm-256color")),
            ],
            || {
                let caps = detect_capabilities();
                assert!(caps.true_color);
                assert!(!caps.hyperlinks);
                assert_eq!(caps.images, None);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_does_not_inherit_windows_terminal_truecolor_through_tmux() {
        with_env(
            &[
                ("WT_SESSION", Some("session")),
                ("TMUX", Some("/tmp/tmux-1000/default,1234,0")),
                ("TERM", Some("tmux-256color")),
            ],
            || {
                let caps = detect_capabilities_with(|| false);
                assert!(!caps.true_color);
                assert!(!caps.hyperlinks);
                assert_eq!(caps.images, None);
            },
        );
    }

    #[test]
    fn test_detect_capabilities_trusts_explicit_truecolor_hints_through_tmux() {
        with_env(
            &[
                ("COLORTERM", Some("truecolor")),
                ("TMUX", Some("/tmp/tmux-1000/default,1234,0")),
                ("TERM", Some("tmux-256color")),
            ],
            || {
                let caps = detect_capabilities_with(|| false);
                assert!(caps.true_color);
                assert!(!caps.hyperlinks);
                assert_eq!(caps.images, None);
            },
        );
    }

    // ── Kitty image cursor movement / renderImage ──────────────────────────

    #[test]
    fn test_encode_kitty_can_request_no_terminal_side_cursor_movement() {
        let sequence = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(2),
                move_cursor: Some(false),
                ..Default::default()
            },
        );
        assert!(sequence.starts_with("\x1b_Ga=T,f=100,q=2,C=1,c=2,r=2;"));
    }

    #[test]
    fn test_encode_kitty_suppresses_replies_for_delete_commands() {
        assert_eq!(delete_kitty_image(42), "\x1b_Ga=d,d=I,i=42,q=2\x1b\\");
        assert_eq!(delete_all_kitty_images(), "\x1b_Ga=d,d=A,q=2\x1b\\");
        assert_eq!(delete_all_kitty_placements(), "\x1b_Ga=d,d=a,q=2\x1b\\");
    }

    #[test]
    fn test_render_image_preserves_default_terminal_side_cursor_movement() {
        with_globals(|| {
            set_capabilities(KITTY_CAPS);
            set_cell_dimensions(CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            });
            let result = render_image(
                "AAAA",
                ImageDimensions {
                    width_px: 20.0,
                    height_px: 20.0,
                },
                &ImageRenderOptions {
                    max_width_cells: Some(2.0),
                    ..Default::default()
                },
            )
            .expect("renderImage should produce a sequence");
            assert!(!result.sequence.contains(",C=1,"));
            assert_eq!(result.rows, 2);
            reset_capabilities_cache();
            set_cell_dimensions(CellDimensions::default());
        });
    }

    #[test]
    fn test_render_image_can_opt_into_no_terminal_side_cursor_movement() {
        with_globals(|| {
            set_capabilities(KITTY_CAPS);
            set_cell_dimensions(CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            });
            let result = render_image(
                "AAAA",
                ImageDimensions {
                    width_px: 20.0,
                    height_px: 20.0,
                },
                &ImageRenderOptions {
                    max_width_cells: Some(2.0),
                    move_cursor: Some(false),
                    ..Default::default()
                },
            )
            .expect("renderImage should produce a sequence");
            assert!(result.sequence.contains(",C=1,"));
            assert_eq!(result.rows, 2);
            reset_capabilities_cache();
            set_cell_dimensions(CellDimensions::default());
        });
    }

    #[test]
    fn test_render_image_honors_max_height_cells_by_reducing_rendered_width() {
        with_globals(|| {
            set_capabilities(KITTY_CAPS);
            set_cell_dimensions(CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            });
            let result = render_image(
                "AAAA",
                ImageDimensions {
                    width_px: 10.0,
                    height_px: 100.0,
                },
                &ImageRenderOptions {
                    max_width_cells: Some(10.0),
                    max_height_cells: Some(5.0),
                    ..Default::default()
                },
            )
            .expect("renderImage should produce a sequence");
            assert_eq!(result.rows, 5);
            assert!(result.sequence.contains(",c=1,r=5"));
            reset_capabilities_cache();
            set_cell_dimensions(CellDimensions::default());
        });
    }

    #[test]
    fn test_render_image_returns_null_when_terminal_does_not_support_images() {
        with_globals(|| {
            set_capabilities(TerminalCapabilities {
                images: None,
                true_color: true,
                hyperlinks: true,
            });
            let result = render_image(
                "AAAA",
                ImageDimensions {
                    width_px: 20.0,
                    height_px: 20.0,
                },
                &ImageRenderOptions::default(),
            );
            assert!(result.is_none());
            reset_capabilities_cache();
        });
    }

    // ── hyperlink ──────────────────────────────────────────────────────────

    #[test]
    fn test_hyperlink_wraps_text_in_osc8_open_and_close_sequences() {
        let result = hyperlink("click me", "https://example.com");
        assert_eq!(
            result,
            "\x1b]8;;https://example.com\x1b\\click me\x1b]8;;\x1b\\"
        );
    }

    /// #12416 (terminal-image.ts:806-815 @ fb0fe823): a bare URL that runs
    /// into a multi-megabyte line is not wrapped in OSC 8 hyperlinks — the
    /// text is returned as is.
    #[test]
    fn test_hyperlink_skips_urls_longer_than_the_limit() {
        let long_url = format!(
            "https://example.com/{}",
            "a".repeat(MAX_HYPERLINK_URL_LENGTH)
        );
        assert_eq!(hyperlink("link", &long_url), "link");
        let at_limit = format!(
            "https://example.com/{}",
            "a".repeat(MAX_HYPERLINK_URL_LENGTH - "https://example.com/".len())
        );
        assert!(hyperlink("link", &at_limit).starts_with("\x1b]8;;"));
    }

    #[test]
    fn test_hyperlink_preserves_ansi_styling_inside_the_hyperlink() {
        let styled = "\x1b[4m\x1b[34mclick me\x1b[0m";
        let result = hyperlink(styled, "https://example.com");
        assert!(result.starts_with("\x1b]8;;https://example.com\x1b\\"));
        assert!(result.contains(styled));
        assert!(result.ends_with("\x1b]8;;\x1b\\"));
    }

    #[test]
    fn test_hyperlink_works_with_empty_text() {
        let result = hyperlink("", "https://example.com");
        assert_eq!(result, "\x1b]8;;https://example.com\x1b\\\x1b]8;;\x1b\\");
    }

    #[test]
    fn test_hyperlink_works_with_file_uris() {
        let result = hyperlink("README.md", "file:///home/user/README.md");
        assert!(result.contains("file:///home/user/README.md"));
        assert!(result.contains("README.md"));
    }

    // ── Supplementary coverage (protocol internals upstream only exercises
    // ── through the Image component / TUI core, ported in later phases) ─────

    #[test]
    fn test_encode_kitty_single_chunk_payload() {
        let sequence = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(2),
                image_id: Some(7),
                ..Default::default()
            },
        );
        assert_eq!(sequence, "\x1b_Ga=T,f=100,q=2,c=2,r=2,i=7;AAAA\x1b\\");
    }

    #[test]
    fn test_encode_kitty_omits_zero_values_like_js_truthiness() {
        // `if (options.columns)` etc. — zero is falsy in JS (terminal-image.ts:180-182).
        let sequence = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(0),
                rows: Some(0),
                image_id: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(sequence, "\x1b_Ga=T,f=100,q=2;AAAA\x1b\\");
    }

    #[test]
    fn test_encode_kitty_chunks_large_payloads() {
        // 3 full chunks + a partial tail (terminal-image.ts:188-208).
        let data = "A".repeat(KITTY_CHUNK_SIZE * 3 + 100);
        let sequence = encode_kitty(&data, &KittyEncodeOptions::default());

        let header = "\x1b_Ga=T,f=100,q=2,m=1;";
        assert!(sequence.starts_with(header));
        let after_header = &sequence[header.len()..];
        assert!(after_header.starts_with(&"A".repeat(KITTY_CHUNK_SIZE)));

        let tail = "\x1b_Gm=0;";
        assert!(sequence.ends_with("\x1b\\"));
        let before_st = &sequence[..sequence.len() - 2];
        assert!(before_st.ends_with(&format!("{tail}{}", "A".repeat(100))));

        // Every chunk is transmitted as its own `ESC _G ... ESC \` sequence:
        // first with params + m=1, middles with m=1, last with m=0.
        let chunks: Vec<&str> = sequence.split("\x1b\\").filter(|c| !c.is_empty()).collect();
        assert_eq!(chunks.len(), 4);
        assert!(chunks[0].starts_with("\x1b_Ga=T,f=100,q=2,m=1;"));
        assert_eq!(
            chunks[0].len(),
            "\x1b_Ga=T,f=100,q=2,m=1;".len() + KITTY_CHUNK_SIZE
        );
        assert!(chunks[1].starts_with("\x1b_Gm=1;"));
        assert_eq!(chunks[1].len(), "\x1b_Gm=1;".len() + KITTY_CHUNK_SIZE);
        assert!(chunks[2].starts_with("\x1b_Gm=1;"));
        assert_eq!(chunks[2].len(), "\x1b_Gm=1;".len() + KITTY_CHUNK_SIZE);
        assert!(chunks[3].starts_with("\x1b_Gm=0;"));
        assert_eq!(chunks[3].len(), "\x1b_Gm=0;".len() + 100);
    }

    #[test]
    fn test_encode_iterm2_encodes_params_and_base64_name() {
        let sequence = encode_iterm2(
            "AA==",
            &ITerm2EncodeOptions {
                width: Some("2".to_string()),
                height: Some("auto".to_string()),
                name: Some("test.png".to_string()),
                preserve_aspect_ratio: Some(false),
                inline: Some(false),
            },
        );
        assert_eq!(
            sequence,
            "\x1b]1337;File=inline=0;width=2;height=auto;name=dGVzdC5wbmc=;preserveAspectRatio=0:AA==\x07"
        );
    }

    #[test]
    fn test_encode_iterm2_defaults_to_inline() {
        let sequence = encode_iterm2("AA==", &ITerm2EncodeOptions::default());
        assert_eq!(sequence, "\x1b]1337;File=inline=1:AA==\x07");
    }

    #[test]
    fn test_calculate_image_cell_size_scales_to_max_width() {
        let size = calculate_image_cell_size(
            ImageDimensions {
                width_px: 20.0,
                height_px: 20.0,
            },
            2.0,
            None,
            CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            },
        );
        assert_eq!(
            size,
            ImageCellSize {
                columns: 2,
                rows: 2
            }
        );
    }

    /// #8938 (`7cf037c21`): Kitty's aspect optimization picks the less
    /// distorted count. Ports of the upstream `image cell sizing` cases.
    #[test]
    fn test_kitty_aspect_optimization_reserves_a_row_for_thin_images() {
        let size = calculate_image_cell_size_with_aspect(
            ImageDimensions {
                width_px: 1200.0,
                height_px: 12.0,
            },
            60.0,
            None,
            CellDimensions {
                width_px: 9.0,
                height_px: 18.0,
            },
            true,
        );
        assert_eq!(size.columns, 60);
        assert_eq!(size.rows, 1);
    }

    #[test]
    fn test_kitty_aspect_optimization_keeps_the_ceiling_when_rounding_down_is_worse() {
        let size = calculate_image_cell_size_with_aspect(
            ImageDimensions {
                width_px: 615.0,
                height_px: 86.0,
            },
            60.0,
            None,
            CellDimensions {
                width_px: 15.0,
                height_px: 28.0,
            },
            true,
        );
        assert_eq!(size.columns, 60);
        assert_eq!(size.rows, 5);
    }

    #[test]
    fn test_kitty_aspect_optimization_picks_proportional_thin_widths() {
        for (width_px, expected_columns) in [(1.0, 1), (140.0, 1), (149.0, 2)] {
            let size = calculate_image_cell_size_with_aspect(
                ImageDimensions {
                    width_px,
                    height_px: 1000.0,
                },
                30.0,
                Some(10.0),
                CellDimensions {
                    width_px: 1.0,
                    height_px: 1.0,
                },
                true,
            );
            assert_eq!(size.columns, expected_columns, "width {width_px}");
            assert_eq!(size.rows, 10, "width {width_px}");
        }
    }

    #[test]
    fn test_iterm2_keeps_the_ceiling_without_aspect_optimization() {
        let size = calculate_image_cell_size(
            ImageDimensions {
                width_px: 400.0,
                height_px: 900.0,
            },
            30.0,
            Some(15.0),
            CellDimensions {
                width_px: 14.0,
                height_px: 28.0,
            },
        );
        assert_eq!(size.columns, 14);
        assert_eq!(size.rows, 15);
    }

    #[test]
    fn test_calculate_image_cell_size_caps_height_and_reduces_width() {
        let size = calculate_image_cell_size(
            ImageDimensions {
                width_px: 10.0,
                height_px: 100.0,
            },
            10.0,
            Some(5.0),
            CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            },
        );
        assert_eq!(
            size,
            ImageCellSize {
                columns: 1,
                rows: 5
            }
        );
    }

    #[test]
    fn test_calculate_image_cell_size_clamps_to_at_least_one_cell() {
        let size = calculate_image_cell_size(
            ImageDimensions {
                width_px: 10.0,
                height_px: 10.0,
            },
            0.0,
            None,
            CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            },
        );
        assert_eq!(
            size,
            ImageCellSize {
                columns: 1,
                rows: 1
            }
        );
    }

    #[test]
    fn test_calculate_image_rows_returns_rows_for_target_width() {
        // scale = 4 cells * 10px / 20px = 2 → rows = ceil(40 * 2 / 10) = 8.
        let rows = calculate_image_rows(
            ImageDimensions {
                width_px: 20.0,
                height_px: 40.0,
            },
            4.0,
            CellDimensions {
                width_px: 10.0,
                height_px: 10.0,
            },
        );
        assert_eq!(rows, 8);
    }

    #[test]
    fn test_get_png_dimensions_parses_ihdr() {
        let mut bytes = vec![0u8; 24];
        bytes[0..4].copy_from_slice(&[0x89, 0x50, 0x4e, 0x47]);
        bytes[16..20].copy_from_slice(&800u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&600u32.to_be_bytes());
        assert_eq!(
            get_png_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 800.0,
                height_px: 600.0
            })
        );
    }

    #[test]
    fn test_get_png_dimensions_rejects_short_or_mismatched_data() {
        assert_eq!(get_png_dimensions(&b64(&[0x89, 0x50, 0x4e])), None);
        assert_eq!(get_png_dimensions(&b64(&[0u8; 24])), None);
    }

    #[test]
    fn test_get_jpeg_dimensions_parses_sof0() {
        // SOI + SOF0 (FF C0, length 0x0011, precision 8, 120x75).
        let bytes: Vec<u8> = vec![
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x78, 0x00, 0x4b, 0x00, 0x03,
        ];
        assert_eq!(
            get_jpeg_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 75.0,
                height_px: 120.0
            })
        );
    }

    #[test]
    fn test_get_jpeg_dimensions_skips_segments_before_sof() {
        // SOI + DQT (length 4) + SOF0 — the scanner must skip the DQT segment.
        let bytes: Vec<u8> = vec![
            0xff, 0xd8, 0xff, 0xdb, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00,
            0x78, 0x00, 0x4b, 0x00,
        ];
        assert_eq!(
            get_jpeg_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 75.0,
                height_px: 120.0
            })
        );
    }

    #[test]
    fn test_get_jpeg_dimensions_rejects_missing_sof_marker() {
        // SOI + DQT only — the scanner runs off the end of the buffer.
        let bytes: Vec<u8> = vec![0xff, 0xd8, 0xff, 0xdb, 0x00, 0x04, 0x00];
        assert_eq!(get_jpeg_dimensions(&b64(&bytes)), None);
        assert_eq!(get_jpeg_dimensions(&b64(&[0xff, 0xd8])), None);
    }

    #[test]
    fn test_get_gif_dimensions_parses_logical_screen_descriptor() {
        let mut bytes = vec![0u8; 10];
        bytes[0..6].copy_from_slice(b"GIF89a");
        bytes[6..8].copy_from_slice(&320u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&240u16.to_le_bytes());
        assert_eq!(
            get_gif_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 320.0,
                height_px: 240.0
            })
        );
        bytes[0..6].copy_from_slice(b"GIF87a");
        assert_eq!(
            get_gif_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 320.0,
                height_px: 240.0
            })
        );
    }

    #[test]
    fn test_get_webp_dimensions_parses_vp8() {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8 ");
        bytes[26] = 0x3f;
        bytes[27] = 0x02; // 0x023f & 0x3fff = 575
        bytes[28] = 0x40;
        bytes[29] = 0x01; // 0x0140 & 0x3fff = 320
        assert_eq!(
            get_webp_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 575.0,
                height_px: 320.0
            })
        );
    }

    #[test]
    fn test_get_webp_dimensions_parses_vp8l() {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8L");
        // width = (bits & 0x3fff) + 1, height = ((bits >> 14) & 0x3fff) + 1
        bytes[21..25].copy_from_slice(&0x0002_0001u32.to_le_bytes());
        assert_eq!(
            get_webp_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 2.0,
                height_px: 9.0
            })
        );
    }

    #[test]
    fn test_get_webp_dimensions_parses_vp8x() {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8X");
        bytes[24] = 0x2f;
        bytes[25] = 0x03; // 0x032f + 1 = 816
        bytes[27] = 0x10;
        bytes[28] = 0x02; // 0x0210 + 1 = 529
        assert_eq!(
            get_webp_dimensions(&b64(&bytes)),
            Some(ImageDimensions {
                width_px: 816.0,
                height_px: 529.0
            })
        );
    }

    #[test]
    fn test_get_webp_dimensions_rejects_other_chunks_and_bad_magic() {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"ANIM");
        assert_eq!(get_webp_dimensions(&b64(&bytes)), None);

        let mut bad = vec![0u8; 30];
        bad[0..4].copy_from_slice(b"RIFF");
        bad[8..12].copy_from_slice(b"JPEG");
        assert_eq!(get_webp_dimensions(&b64(&bad)), None);
    }

    #[test]
    fn test_get_image_dimensions_dispatches_on_mime_type() {
        let mut png = vec![0u8; 24];
        png[0..4].copy_from_slice(&[0x89, 0x50, 0x4e, 0x47]);
        png[16..20].copy_from_slice(&100u32.to_be_bytes());
        png[20..24].copy_from_slice(&50u32.to_be_bytes());
        let encoded = b64(&png);

        assert_eq!(
            get_image_dimensions(&encoded, "image/png"),
            Some(ImageDimensions {
                width_px: 100.0,
                height_px: 50.0
            })
        );
        assert_eq!(get_image_dimensions(&encoded, "image/jpeg"), None);
        assert_eq!(get_image_dimensions(&encoded, "image/gif"), None);
        assert_eq!(get_image_dimensions(&encoded, "image/webp"), None);
        assert_eq!(get_image_dimensions(&encoded, "application/pdf"), None);
        assert_eq!(
            get_image_dimensions("!!! not base64 !!!", "image/png"),
            None
        );
    }

    #[test]
    fn test_image_fallback_formats_placeholder() {
        assert_eq!(
            image_fallback("image/png", None, None),
            "[Image: [image/png]]"
        );
        assert_eq!(
            image_fallback(
                "image/jpeg",
                Some(ImageDimensions {
                    width_px: 800.0,
                    height_px: 600.0
                }),
                Some("photo.jpg"),
            ),
            "[Image: photo.jpg [image/jpeg] 800x600]"
        );
        // An empty filename is falsy upstream and must be skipped like `None`.
        assert_eq!(
            image_fallback("image/png", None, Some("")),
            "[Image: [image/png]]"
        );
    }

    /// #12548 (terminal-image.ts:280-289 @ fb0fe823): IDs fit a signed
    /// 32-bit integer, which Konsole requires.
    #[test]
    fn test_allocate_image_id_returns_ids_in_range() {
        for _ in 0..1000 {
            let id = allocate_image_id();
            assert!(id >= 1);
            assert!(id <= 0x7fff_ffff, "signed 32-bit range: {id}");
        }
    }

    #[test]
    fn test_get_set_cell_dimensions_round_trip() {
        with_globals(|| {
            set_cell_dimensions(CellDimensions {
                width_px: 12.0,
                height_px: 24.0,
            });
            assert_eq!(
                get_cell_dimensions(),
                CellDimensions {
                    width_px: 12.0,
                    height_px: 24.0
                }
            );
            set_cell_dimensions(CellDimensions::default());
        });
    }

    // ── Kitty image metadata registry (terminal-image.ts:295-394 @ 4181f66) ──

    /// Build a single-command Kitty image line carrying `i=<id>`.
    fn kitty_line(image_id: u32) -> String {
        format!("\x1b_Ga=T,f=100,i={image_id},c=10,r=34;QUJD\x1b\\")
    }

    fn metadata(image_id: u32) -> KittyImageMetadata {
        KittyImageMetadata {
            image_id,
            columns: 10,
            rows: 34,
            width_px: 90.0,
            height_px: 612.0,
        }
    }

    #[test]
    fn test_register_and_get_kitty_image_metadata_round_trip() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        assert_eq!(
            get_kitty_image_metadata(&kitty_line(id)),
            Some(metadata(id))
        );
    }

    #[test]
    fn test_get_kitty_image_metadata_returns_none_without_command_or_id() {
        assert_eq!(get_kitty_image_metadata("plain text"), None);
        assert_eq!(get_kitty_image_metadata("\x1b_Ga=T,f=100;QUJD\x1b\\"), None);
        // `ai=5` must not parse as `i=5` (upstream `(?:^|,)i=` boundary).
        assert_eq!(get_kitty_image_metadata("\x1b_Gai=5;QUJD\x1b\\"), None);
        // Unknown id: well-formed command, nothing registered.
        assert_eq!(get_kitty_image_metadata(&kitty_line(0xffff_ff00)), None);
    }

    #[test]
    fn test_registry_evicts_oldest_beyond_1000_entries() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_kitty_image_metadata();
        let base = 0x7000_0000u32;
        for offset in 0..=1000u32 {
            register_kitty_image_metadata(metadata(base + offset));
        }
        let guard = lock_kitty_image_metadata();
        let registry = guard.as_ref().unwrap_or_else(|| unreachable!());
        assert_eq!(registry.map.len(), KITTY_IMAGE_METADATA_LIMIT);
        assert!(!registry.map.contains_key(&base));
        assert!(registry.map.contains_key(&(base + 1)));
        assert!(registry.map.contains_key(&(base + 1000)));
    }

    #[test]
    fn test_registry_re_registration_refreshes_eviction_order() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_kitty_image_metadata();
        let base = 0x6000_0000u32;
        register_kitty_image_metadata(metadata(base));
        for offset in 1..1000u32 {
            register_kitty_image_metadata(metadata(base + offset));
        }
        // Re-registering `base` moves it to the newest position.
        register_kitty_image_metadata(metadata(base));
        // One more entry pushes the registry over the cap: the oldest entry
        // (`base + 1`) is evicted, not the refreshed `base`.
        register_kitty_image_metadata(metadata(base + 1000));
        let guard = lock_kitty_image_metadata();
        let registry = guard.as_ref().unwrap_or_else(|| unreachable!());
        assert!(registry.map.contains_key(&base));
        assert!(!registry.map.contains_key(&(base + 1)));
        assert!(registry.map.contains_key(&(base + 1000)));
    }

    #[test]
    fn test_crop_kitty_image_line_rewrites_yhr_controls() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        // hidden 10, visible 5 of 34 rows at 612px: sourceY = floor(612*10/34)
        // = 180, sourceEnd = ceil(612*15/34) = 270, sourceHeight = 90.
        let cropped = crop_kitty_image_line(&kitty_line(id), 10, 5);
        assert_eq!(
            cropped,
            format!("\x1b_Ga=T,f=100,i={id},c=10,y=180,h=90,r=5;QUJD\x1b\\")
        );
    }

    #[test]
    fn test_crop_kitty_image_line_preserves_prefix_and_suffix() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        let line = format!("pre\x1b_Gi={id};QUJD\x1b\\post");
        let cropped = crop_kitty_image_line(&line, 17, 17);
        assert_eq!(
            cropped,
            format!("pre\x1b_Gi={id},y=306,h=306,r=17;QUJD\x1b\\post")
        );
    }

    #[test]
    fn test_crop_kitty_image_line_noop_cases() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        let line = kitty_line(id);
        // Full image: no crop needed.
        assert_eq!(crop_kitty_image_line(&line, 0, 34), line);
        // visible_rows larger than the remainder is clamped to the full image.
        assert_eq!(crop_kitty_image_line(&line, 0, 100), line);
        // hidden_rows out of range / zero visible rows: unchanged.
        assert_eq!(crop_kitty_image_line(&line, 34, 5), line);
        assert_eq!(crop_kitty_image_line(&line, 10, 0), line);
        // No metadata / no command: unchanged.
        let unknown = kitty_line(0xffff_ff01);
        assert_eq!(crop_kitty_image_line(&unknown, 1, 1), unknown);
        assert_eq!(crop_kitty_image_line("plain", 1, 1), "plain");
    }

    // ── Kitty image placement (terminal-image.ts:348-380 @ 4181f66) ────────

    #[test]
    fn test_creates_placement_only_commands_for_uploaded_and_cropped_images() {
        // terminal-image.test.ts:450-466.
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        register_kitty_image_metadata(KittyImageMetadata {
            image_id: 42,
            columns: 3,
            rows: 3,
            width_px: 100.0,
            height_px: 100.0,
        });
        let transmission = encode_kitty(
            &"A".repeat(8192),
            &KittyEncodeOptions {
                columns: Some(3),
                rows: Some(3),
                image_id: Some(42),
                move_cursor: Some(false),
            },
        );
        let line = format!("left {} right", crop_kitty_image_line(&transmission, 2, 1));
        let placement = get_kitty_image_placement(&line).unwrap_or_else(|| unreachable!());
        assert_eq!(
            placement.transmission_bytes,
            line.len() - "left ".len() - " right".len()
        );
        assert_eq!(placement.estimated_decoded_bytes, 100.0 * 100.0 * 4.0);
        assert_eq!(
            placement.sequence,
            "\x1b_Ga=p,q=2,C=1,c=3,i=42,y=66,h=34,r=1\x1b\\"
        );
        assert_eq!(
            placement.replacement_line,
            format!("left {} right", placement.sequence)
        );
        assert!(!placement.replacement_line.contains("AAAA"));
    }

    #[test]
    fn test_get_kitty_image_placement_tracks_transmission_generation() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_kitty_image_metadata();
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        register_kitty_image_metadata(metadata(id));
        let placement =
            get_kitty_image_placement(&kitty_line(id)).unwrap_or_else(|| unreachable!());
        assert_eq!(placement.image_id, id);
        // The counter is process-global and was reset above: two registrations.
        assert_eq!(placement.transmission_generation, 2);
        assert_eq!(placement.estimated_decoded_bytes, 90.0 * 612.0 * 4.0);
        assert_eq!(
            placement.sequence,
            format!("\x1b_Ga=p,q=2,i={id},c=10,r=34\x1b\\")
        );
        assert_eq!(placement.replacement_line, placement.sequence);
    }

    #[test]
    fn test_get_kitty_image_placement_measures_all_transmission_chunks() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        // 3 chunks: m=1 first, m=1 middle, m=0 last (terminal-image.ts:188-208).
        let data = "A".repeat(KITTY_CHUNK_SIZE * 2 + 10);
        let transmission = encode_kitty(
            &data,
            &KittyEncodeOptions {
                image_id: Some(id),
                ..Default::default()
            },
        );
        let line = format!("pre {transmission} post");
        let placement = get_kitty_image_placement(&line).unwrap_or_else(|| unreachable!());
        assert_eq!(placement.transmission_bytes, transmission.len());
        assert_eq!(
            placement.replacement_line,
            format!("pre {} post", placement.sequence)
        );
        assert!(!placement.replacement_line.contains('A'));
        // Only first-chunk controls are whitelisted into the sequence.
        assert_eq!(placement.sequence, format!("\x1b_Ga=p,q=2,i={id}\x1b\\"));
    }

    #[test]
    fn test_get_kitty_image_placement_returns_none_for_unknown_or_malformed_lines() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(get_kitty_image_placement("plain text"), None);
        // Well-formed command, unregistered id.
        assert_eq!(get_kitty_image_placement(&kitty_line(0xffff_ff02)), None);
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        // Missing chunk terminator.
        assert_eq!(
            get_kitty_image_placement(&format!("\x1b_Gi={id};AAAA")),
            None
        );
        // m=1 chunk not followed by a Kitty command.
        assert_eq!(
            get_kitty_image_placement(&format!("\x1b_Gi={id},m=1;AAAA\x1b\\oops")),
            None
        );
        // m=1 chunk whose follow-up chunk has no `;` after the controls.
        assert_eq!(
            get_kitty_image_placement(&format!("\x1b_Gi={id},m=1;AAAA\x1b\\\x1b_Gm=0")),
            None
        );
    }

    #[test]
    fn test_get_kitty_image_placement_preserves_prefix_and_suffix() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        let line = format!("pre\x1b_Gi={id};QUJD\x1b\\post");
        let placement = get_kitty_image_placement(&line).unwrap_or_else(|| unreachable!());
        assert_eq!(
            placement.replacement_line,
            format!("pre{}post", placement.sequence)
        );
        assert_eq!(
            placement.transmission_bytes,
            format!("\x1b_Gi={id};QUJD\x1b\\").len()
        );
        // No `r=` control: the registered metadata rows win.
        assert_eq!(placement.rows, 34);
    }

    // terminal-image.test.ts: "reads explicit placement rows without
    // registered metadata" (#10319, 672000c80).
    #[test]
    fn test_get_kitty_image_placement_rows_reads_explicit_rows_without_metadata() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let sequence = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(3),
                move_cursor: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(get_kitty_image_placement_rows(&sequence), Some(3));
    }

    #[test]
    fn test_get_kitty_image_placement_rows_falls_back_to_registered_metadata() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let id = allocate_image_id();
        register_kitty_image_metadata(metadata(id));
        // No explicit `r=` control.
        let line = format!("\x1b_Ga=T,f=100,i={id},c=10;QUJD\x1b\\");
        assert_eq!(get_kitty_image_placement_rows(&line), Some(34));
        // Unknown line / no metadata / no explicit rows → None.
        assert_eq!(get_kitty_image_placement_rows("plain text"), None);
        assert_eq!(
            get_kitty_image_placement_rows("\x1b_Ga=T,f=100,i=999999;QUJD\x1b\\"),
            None
        );
    }

    #[test]
    fn test_render_image_registers_kitty_metadata() {
        with_globals(|| {
            set_capabilities(KITTY_CAPS);
            let id = allocate_image_id();
            // 1x1 white PNG pixel.
            let png = b64(&[
                0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
                0x00, 0x1f, 0x15, 0xc4, 0x89,
            ]);
            let result = render_image(
                &png,
                ImageDimensions {
                    width_px: 1.0,
                    height_px: 1.0,
                },
                &ImageRenderOptions {
                    image_id: Some(id),
                    ..Default::default()
                },
            );
            let result = result.unwrap_or_else(|| unreachable!());
            // 1x1 px at the default 80-column cap scales up to 80x40 cells
            // (calculate_image_cell_size, terminal-image.ts:396-420).
            let expected = KittyImageMetadata {
                image_id: id,
                columns: 80,
                rows: result.rows,
                width_px: 1.0,
                height_px: 1.0,
            };
            assert_eq!(
                get_kitty_image_metadata(&format!("\x1b_Gi={id};\x1b\\")),
                Some(expected)
            );
            reset_capabilities_cache();
        });
    }
}
