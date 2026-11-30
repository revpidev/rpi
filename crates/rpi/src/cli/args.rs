//! CLI argument parsing and help display.
//!
//! Port of `packages/coding-agent/src/cli/args.ts` @ pi 0.82.1 (2efa728).
//!
//! The parser is hand-rolled (like upstream) rather than clap-based: the
//! pinned semantics — `-p` value swallowing, unknown `--flag` collection into
//! `unknown_flags`, `=` splitting, and diagnostic-graded errors — do not map
//! onto clap's declarative model (deviation from the task-file "clap" note;
//! behavior is the parity contract).
//!
//! Intentional differences (ADR-0001): `APP_NAME` is `rpi`, config dir
//! `.rpi`, env prefix `RPI_`.

use rpi_agent::types::ThinkingLevel;
use rpi_tui::tui::TuiMode;

use crate::cli::diagnostics::Diagnostic;
use crate::config::{APP_NAME, CONFIG_DIR_NAME, ENV_AGENT_DIR, ENV_SESSION_DIR};

/// `Mode = "text" | "json" | "rpc"` (args.ts:10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Text,
    Json,
    Rpc,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Text => "text",
            Mode::Json => "json",
            Mode::Rpc => "rpc",
        }
    }
}

/// `--list-models` value: bare flag (`true` upstream) or a search pattern
/// (args.ts:46, :171-177).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListModels {
    All,
    Search(String),
}

/// Value collected for an unknown `--flag` (args.ts:53).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownFlagValue {
    Boolean(bool),
    String(String),
}

/// `Args` (args.ts:12-55). `Option` fields mirror upstream `undefined`.
#[derive(Debug, Default, Clone)]
pub struct Args {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<Vec<String>>,
    pub thinking: Option<ThinkingLevel>,
    pub continue_: bool,
    pub resume: bool,
    pub help: bool,
    pub version: bool,
    pub mode: Option<Mode>,
    pub name: Option<String>,
    pub no_session: bool,
    pub session: Option<String>,
    pub session_id: Option<String>,
    pub fork: Option<String>,
    pub session_dir: Option<String>,
    pub models: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub exclude_tools: Option<Vec<String>>,
    pub no_tools: bool,
    pub no_builtin_tools: bool,
    pub extensions: Option<Vec<String>>,
    pub no_extensions: bool,
    /// `--no-mcp` (v1.0.4 `04b97ef00`): disable the built-in MCP extension
    /// for one run. The option is consumed by the runtime ([`crate::extensions::without_disabled_builtins`]);
    /// the `--no-mcp` parse, help, and CLI matrix land with V17-04.
    pub no_mcp: bool,
    pub print: bool,
    pub export: Option<String>,
    pub no_skills: bool,
    pub skills: Option<Vec<String>>,
    pub prompt_templates: Option<Vec<String>>,
    pub no_prompt_templates: bool,
    pub themes: Option<Vec<String>>,
    /// `--use-theme <name[/name]>` (args.ts:45, :180-187 @ 9795d6023):
    /// the initial interactive theme for this run — not persisted back to
    /// settings; an in-run explicit theme selection overrides it.
    pub use_theme: Option<String>,
    pub no_themes: bool,
    pub no_context_files: bool,
    pub list_models: Option<ListModels>,
    pub offline: bool,
    pub verbose: bool,
    /// `--tui-mode <regular|fullscreen>` (args.ts:49, :180-192 @ f074efd92).
    /// `--alt` is a hidden compatibility alias that maps to `fullscreen`
    /// (rpi deviation G4: upstream removed `--alt`, rpi keeps the mapping).
    pub tui_mode: Option<TuiMode>,
    pub project_trust_override: Option<bool>,
    pub messages: Vec<String>,
    pub file_args: Vec<String>,
    /// Unknown flags (potentially extension flags) in first-insertion order,
    /// like the upstream `Map<string, boolean | string>` (args.ts:53).
    pub unknown_flags: Vec<(String, UnknownFlagValue)>,
    pub diagnostics: Vec<Diagnostic>,
    /// `resumeFlags` (args.ts:63 @ fb0fe823): the restriction and resource
    /// flags (tools, extensions, skills, context files, project trust,
    /// scoped models) with their values, as typed and in order. rpi repeats
    /// them in the command a terminal resumes it with (OSC 7577).
    pub resume_flags: Vec<String>,
}

/// `RESUME_FLAGS` (args.ts:81-111 @ fb0fe823): the flags a resumed process
/// must receive unchanged so a terminal cannot resume a session with other
/// tools or instructions than it had. rpi names the theme flag `--use-theme`
/// (upstream `--theme`); `-ne`/`-ns` aliases follow the rpi spellings.
const RESUME_FLAGS: &[&str] = &[
    "--tools",
    "-t",
    "--exclude-tools",
    "-xt",
    "--no-tools",
    "-nt",
    "--no-builtin-tools",
    "-nbt",
    "--extension",
    "-e",
    "--no-extensions",
    "--no-mcp",
    "--skill",
    "--no-skills",
    "--prompt-template",
    "--no-prompt-templates",
    "--use-theme",
    "--no-themes",
    "--no-context-files",
    "--system-prompt",
    "--append-system-prompt",
    "--approve",
    "--no-approve",
    "--models",
];

/// `applyAgentDirArg` (cli/agent-dir-arg.ts @ fb0fe823): take
/// `--agent-dir <dir>` out of the arguments (the last one wins; arguments
/// after `--` are messages and are left alone). Returns the remaining
/// arguments and the directory it named; a missing value is an error. The
/// caller applies the directory to the environment
/// ([`crate::core::environment::set_agent_dir_override`]) — never cached at
/// module load, because rpi, extensions and child processes all read the
/// agent dir from `RPI_CODING_AGENT_DIR`.
pub fn take_agent_dir_arg(args: &[String]) -> Result<(Vec<String>, Option<String>), String> {
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut agent_dir: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            rest.extend(args[i..].iter().cloned());
            break;
        }
        if arg != "--agent-dir" {
            rest.push(arg.clone());
            i += 1;
            continue;
        }
        i += 1;
        let Some(dir) = args.get(i) else {
            return Err("--agent-dir requires a directory".to_owned());
        };
        agent_dir = Some(dir.clone());
        i += 1;
    }
    Ok((rest, agent_dir))
}

impl Args {
    /// `Map.set` semantics: overwrite in place when the flag repeats.
    fn set_unknown_flag(&mut self, name: &str, value: UnknownFlagValue) {
        if let Some(entry) = self.unknown_flags.iter_mut().find(|(n, _)| n == name) {
            entry.1 = value;
        } else {
            self.unknown_flags.push((name.to_owned(), value));
        }
    }

    /// Lookup helper mirroring `Map.get`.
    pub fn unknown_flag(&self, name: &str) -> Option<&UnknownFlagValue> {
        self.unknown_flags
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
    }
}

/// `VALID_THINKING_LEVELS` (args.ts:57).
pub const VALID_THINKING_LEVELS: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `isValidThinkingLevel` (args.ts:59-61): parse, `None` when invalid.
pub fn parse_thinking_level(level: &str) -> Option<ThinkingLevel> {
    match level {
        "off" => Some(ThinkingLevel::Off),
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

/// `parseArgs` (args.ts:63-210).
pub fn parse_args(args: &[String]) -> Args {
    let mut result = Args::default();

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let flag_start = i;

        if arg == "--" {
            // First bare `--` terminates option parsing (args.ts:82-92 @
            // 74786a748): every remaining argument is a positional — `@`
            // prefixes still become fileArgs, everything else (including
            // `-x`/`--flag`-shaped strings) goes to messages verbatim.
            // Only the FIRST `--` has this meaning; later ones land in
            // messages like any other positional.
            for positional in &args[i + 1..] {
                if let Some(file_arg) = positional.strip_prefix('@') {
                    result.file_args.push(file_arg.to_owned());
                } else {
                    result.messages.push(positional.clone());
                }
            }
            break;
        } else if arg == "--help" || arg == "-h" {
            result.help = true;
        } else if arg == "--version" || arg == "-v" {
            result.version = true;
        } else if arg == "--mode" {
            // #9045 (args.ts:95-109 @ e40126f57): missing / option-shaped
            // values are rejected without consuming the next argument;
            // invalid values consume their token and report the exact
            // upstream message.
            let next = args.get(i + 1);
            if next.is_none_or(|mode| mode.starts_with('-')) {
                result
                    .diagnostics
                    .push(Diagnostic::error("--mode requires text, json, or rpc"));
            } else {
                i += 1;
                let mode = &args[i];
                if mode == "text" || mode == "json" || mode == "rpc" {
                    result.mode = Some(match mode.as_str() {
                        "text" => Mode::Text,
                        "json" => Mode::Json,
                        _ => Mode::Rpc,
                    });
                } else {
                    result.diagnostics.push(Diagnostic::error(format!(
                        "Invalid mode \"{mode}\". Valid values: text, json, rpc"
                    )));
                }
            }
        } else if arg == "--continue" || arg == "-c" {
            result.continue_ = true;
        } else if arg == "--resume" || arg == "-r" {
            result.resume = true;
        } else if arg == "--provider" && i + 1 < args.len() {
            i += 1;
            result.provider = Some(args[i].clone());
        } else if arg == "--model" && i + 1 < args.len() {
            i += 1;
            result.model = Some(args[i].clone());
        } else if arg == "--api-key" && i + 1 < args.len() {
            i += 1;
            result.api_key = Some(args[i].clone());
        } else if arg == "--system-prompt" && i + 1 < args.len() {
            i += 1;
            result.system_prompt = Some(args[i].clone());
        } else if arg == "--append-system-prompt" && i + 1 < args.len() {
            i += 1;
            result
                .append_system_prompt
                .get_or_insert_with(Vec::new)
                .push(args[i].clone());
        } else if arg == "--name" || arg == "-n" {
            if i + 1 < args.len() {
                i += 1;
                result.name = Some(args[i].clone());
            } else {
                result
                    .diagnostics
                    .push(Diagnostic::error("--name requires a value"));
            }
        } else if arg == "--no-session" {
            result.no_session = true;
        } else if arg == "--session" && i + 1 < args.len() {
            i += 1;
            result.session = Some(args[i].clone());
        } else if arg == "--session-id" && i + 1 < args.len() {
            i += 1;
            result.session_id = Some(args[i].clone());
        } else if arg == "--fork" && i + 1 < args.len() {
            i += 1;
            result.fork = Some(args[i].clone());
        } else if arg == "--session-dir" && i + 1 < args.len() {
            i += 1;
            result.session_dir = Some(args[i].clone());
        } else if arg == "--models" && i + 1 < args.len() {
            i += 1;
            // #10334 (`9b3c19da5`): empty entries (trailing or repeated
            // commas) are ignored.
            result.models = Some(
                args[i]
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|pattern| !pattern.is_empty())
                    .collect(),
            );
        } else if arg == "--no-tools" || arg == "-nt" {
            result.no_tools = true;
        } else if arg == "--no-builtin-tools" || arg == "-nbt" {
            result.no_builtin_tools = true;
        } else if (arg == "--tools" || arg == "-t") && i + 1 < args.len() {
            i += 1;
            let tools: Vec<String> = args[i]
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|name| !name.is_empty())
                .collect();
            // `getToolListError` (cli/args.ts:151-161 @ 04b97ef00): a list is
            // either an allowlist of plain names/patterns or only
            // `+name`/`-name` modifiers with exact names. An invalid list
            // reports the diagnostic and leaves `tools` unset.
            match crate::core::tool_names::get_tool_list_error(&tools) {
                Some(error) => result
                    .diagnostics
                    .push(Diagnostic::error(format!("{arg}: {error}"))),
                None => result.tools = Some(tools),
            }
        } else if (arg == "--exclude-tools" || arg == "-xt") && i + 1 < args.len() {
            i += 1;
            result.exclude_tools = Some(
                args[i]
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect(),
            );
        } else if arg == "--thinking" && i + 1 < args.len() {
            i += 1;
            let level = &args[i];
            if let Some(level) = parse_thinking_level(level) {
                result.thinking = Some(level);
            } else {
                result.diagnostics.push(Diagnostic::warning(format!(
                    "Invalid thinking level \"{level}\". Valid values: {}",
                    VALID_THINKING_LEVELS.join(", ")
                )));
            }
        } else if arg == "--print" || arg == "-p" {
            result.print = true;
            if let Some(next) = args.get(i + 1)
                && !next.starts_with('@')
                && (!next.starts_with('-') || next.starts_with("---"))
            {
                result.messages.push(next.clone());
                i += 1;
            }
        } else if arg == "--export" && i + 1 < args.len() {
            i += 1;
            result.export = Some(args[i].clone());
        } else if (arg == "--extension" || arg == "-e") && i + 1 < args.len() {
            i += 1;
            result
                .extensions
                .get_or_insert_with(Vec::new)
                .push(args[i].clone());
        } else if arg == "--no-extensions" || arg == "-ne" {
            result.no_extensions = true;
        } else if arg == "--no-mcp" {
            // `--no-mcp` (cli/args.ts:191-192 @ 04b97ef00): disable the built-in
            // MCP support for one run (consumed by
            // `crate::extensions::without_disabled_builtins`).
            result.no_mcp = true;
        } else if arg == "--skill" && i + 1 < args.len() {
            i += 1;
            result
                .skills
                .get_or_insert_with(Vec::new)
                .push(args[i].clone());
        } else if arg == "--prompt-template" && i + 1 < args.len() {
            i += 1;
            result
                .prompt_templates
                .get_or_insert_with(Vec::new)
                .push(args[i].clone());
        } else if arg == "--theme" && i + 1 < args.len() {
            i += 1;
            result
                .themes
                .get_or_insert_with(Vec::new)
                .push(args[i].clone());
        } else if arg == "--use-theme" {
            // `--use-theme <name[/name]>` (args.ts:180-187 @ 9795d6023):
            // a missing value or a `-`-prefixed next token is a diagnostic
            // error (the value is NOT consumed in that case).
            let theme_name = args.get(i + 1);
            match theme_name {
                Some(name) if !name.starts_with('-') => {
                    result.use_theme = Some(name.clone());
                    i += 1;
                }
                _ => result
                    .diagnostics
                    .push(Diagnostic::error("--use-theme requires a theme name")),
            }
        } else if arg == "--no-skills" || arg == "-ns" {
            result.no_skills = true;
        } else if arg == "--no-prompt-templates" || arg == "-np" {
            result.no_prompt_templates = true;
        } else if arg == "--no-themes" {
            result.no_themes = true;
        } else if arg == "--no-context-files" || arg == "-nc" {
            result.no_context_files = true;
        } else if arg == "--list-models" {
            // Check if next arg is a search pattern (not a flag or file arg).
            if i + 1 < args.len() && !args[i + 1].starts_with('-') && !args[i + 1].starts_with('@')
            {
                i += 1;
                result.list_models = Some(ListModels::Search(args[i].clone()));
            } else {
                result.list_models = Some(ListModels::All);
            }
        } else if arg == "--verbose" {
            result.verbose = true;
        } else if arg == "--tui-mode" {
            // --tui-mode <regular|fullscreen> (args.ts:180-192 @ f074efd92).
            match args.get(i + 1) {
                Some(mode) if mode == "regular" || mode == "fullscreen" => {
                    result.tui_mode = Some(if mode == "regular" {
                        TuiMode::Regular
                    } else {
                        TuiMode::Fullscreen
                    });
                    i += 1;
                }
                None => {
                    // Missing value (args.ts:185-186).
                    result.diagnostics.push(Diagnostic::error(
                        "--tui-mode requires regular or fullscreen",
                    ));
                }
                Some(mode) if mode.starts_with('-') => {
                    // Next arg is a flag, not a value (args.ts:185-186).
                    result.diagnostics.push(Diagnostic::error(
                        "--tui-mode requires regular or fullscreen",
                    ));
                }
                Some(mode) => {
                    // Invalid value: consume it, then report (args.ts:188-192).
                    i += 1;
                    result.diagnostics.push(Diagnostic::error(format!(
                        "Invalid TUI mode \"{mode}\". Valid values: regular, fullscreen"
                    )));
                }
            }
        } else if arg == "--alt" {
            // rpi deviation G4: hidden compatibility alias -> fullscreen
            // (upstream removed --alt; kept here per task file / gate G4).
            result.tui_mode = Some(TuiMode::Fullscreen);
        } else if arg == "--approve" || arg == "-a" {
            result.project_trust_override = Some(true);
        } else if arg == "--no-approve" || arg == "-na" {
            result.project_trust_override = Some(false);
        } else if arg == "--offline" {
            result.offline = true;
        } else if let Some(file_arg) = arg.strip_prefix('@') {
            result.file_args.push(file_arg.to_owned());
        } else if let Some(long_flag) = arg.strip_prefix("--") {
            match long_flag.find('=') {
                Some(eq_index) => {
                    result.set_unknown_flag(
                        &long_flag[..eq_index],
                        UnknownFlagValue::String(long_flag[eq_index + 1..].to_owned()),
                    );
                }
                None => {
                    let next = args.get(i + 1);
                    match next {
                        Some(next) if !next.starts_with('-') && !next.starts_with('@') => {
                            result.set_unknown_flag(
                                long_flag,
                                UnknownFlagValue::String(next.clone()),
                            );
                            i += 1;
                        }
                        _ => {
                            result.set_unknown_flag(long_flag, UnknownFlagValue::Boolean(true));
                        }
                    }
                }
            }
        } else if arg.starts_with('-') {
            // Unknown short option (single `-` prefix).
            result
                .diagnostics
                .push(Diagnostic::error(format!("Unknown option: {arg}")));
        } else {
            result.messages.push(arg.clone());
        }

        // As typed, with the value the branch above consumed: a terminal
        // compares the resume command with rpi's command line, so
        // `-t read` must stay `-t read` and `./ext.ts` must stay relative
        // (args.ts:313-317 @ fb0fe823).
        if RESUME_FLAGS.contains(&arg.as_str()) {
            result
                .resume_flags
                .extend(args[flag_start..=i].iter().cloned());
        }

        i += 1;
    }

    // JS truthiness at every use site (`if (parsed.fork)` etc.,
    // main.ts:274/297/705): an empty-string value behaves as if the flag was
    // never passed — scripts interpolating empty env vars must not fork /
    // resume / set an empty key.
    for slot in [&mut result.api_key, &mut result.session, &mut result.fork] {
        if slot.as_deref() == Some("") {
            *slot = None;
        }
    }

    // #10236 (`0c453048b`): `--provider` without `--model` used to be
    // silently ignored and ran the default model from another provider; it
    // now fails with an error (same diagnostic family as the `--mode`
    // checks, R3.12.7).
    if let Some(provider) = result.provider.as_deref()
        && result.model.is_none()
    {
        result.diagnostics.push(Diagnostic::error(format!(
            "--provider requires --model (for example: --provider {provider} --model <pattern>)"
        )));
    }

    result
}

/// `ExtensionFlag` (core/extensions/types.ts) — flags registered by
/// extensions for the dynamic help section. Populated by the extension host
/// (T15); the type lives here because help rendering needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionFlag {
    pub name: String,
    /// `"boolean" | "string"`.
    pub flag_type: String,
    pub description: Option<String>,
    pub extension_path: String,
}

fn bold(text: &str, use_ansi: bool) -> String {
    if use_ansi {
        format!("\x1b[1m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

/// `printHelp` (args.ts:212-393). Returns the help text; the caller prints
/// it. `use_ansi` mirrors chalk's TTY auto-detection (bold headings only on a
/// terminal).
pub fn print_help(extension_flags: &[ExtensionFlag], use_ansi: bool) -> String {
    let extension_flags_text = if extension_flags.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = extension_flags
            .iter()
            .map(|flag| {
                let value = if flag.flag_type == "string" {
                    " <value>"
                } else {
                    ""
                };
                let description = flag
                    .description
                    .clone()
                    .unwrap_or_else(|| format!("Registered by {}", flag.extension_path));
                // Upstream pads the whole `  --name<value>` to column 30
                // (args.ts:219).
                let left = format!("  --{}{}", flag.name, value);
                format!("{left:<30}{description}")
            })
            .collect();
        format!(
            "\n{}\n{}\n",
            bold("Extension CLI Flags:", use_ansi),
            lines.join("\n")
        )
    };

    format!(
        r#"{app_bold} - AI coding assistant with read, bash, edit, write tools

{usage_bold}
  {APP_NAME} [options] [@files...] [messages...]

{commands_bold}
  {APP_NAME} install <source> [-l]     Install extension source (registry name, github:, npm:, git:, path)
  {APP_NAME} remove <source> [-l]      Remove an installed extension
  {APP_NAME} uninstall <source> [-l]   Alias for remove
  {APP_NAME} update [source|self|rpi]  Update rpi, extensions, or model catalogs
  {APP_NAME} self-uninstall [--purge]  Uninstall this rpi binary installation
  {APP_NAME} list                      List installed extensions
  {APP_NAME} config [-l]               Open TUI to enable/disable package resources (Tab switches scope)
  {APP_NAME} auth <command>            Print credentials or check provider readiness
  {APP_NAME} <command> --help          Show help for install/remove/uninstall/update/self-uninstall/list/config/auth

{options_bold}
  --provider <name>              Provider to search for --model (requires --model)
  --model <pattern>              Model pattern or ID (supports "provider/id" and optional ":<thinking>")
  --api-key <key>                API key (defaults to env vars)
  --system-prompt <text>         System prompt (default: coding assistant prompt)
  --append-system-prompt <text>  Append text or file contents to the system prompt (can be used multiple times)
  --mode <mode>                  Output mode: text (default), json, or rpc
  --print, -p                    Non-interactive mode: process prompt and exit
  --continue, -c                 Continue previous session
  --resume, -r                   Select a session to resume
  --session <path|id>            Use specific session file or partial UUID
  --session-id <id>              Use exact project session ID, creating it if missing
  --fork <path|id>               Fork specific session file or partial UUID into a new session
  --session-dir <dir>            Directory for session storage and lookup
  --agent-dir <dir>              Config directory for settings, auth, and resources (overrides {ENV_AGENT_DIR})
  --no-session                   Don't save session (ephemeral)
  --name, -n <name>              Set session display name
  --models <patterns>            Comma-separated model patterns for Ctrl+P cycling
                                 Supports globs (anthropic/*, *sonnet*) and fuzzy matching
  --no-tools, -nt                Disable all tools by default (built-in and extension)
  --no-builtin-tools, -nbt       Disable built-in tools by default but keep extension/custom tools enabled
  --tools, -t <tools>            Comma-separated allowlist of tool names or patterns (*) to enable
                                 Keeps MCP tools unless an entry starts with mcp__
  --exclude-tools, -xt <tools>   Comma-separated denylist of tool names or patterns (*) to disable
                                 Applies to all tools, MCP tools included
  --thinking <level>             Set thinking level: off, minimal, low, medium, high, xhigh, max
  --extension, -e <path>         Load an extension file (can be used multiple times)
  --no-extensions, -ne           Disable extension discovery (explicit -e paths still work)
  --no-mcp                       Disable built-in MCP support: no servers connect and no MCP tools
  --skill <path>                 Load a skill file or directory (can be used multiple times)
  --no-skills, -ns               Disable skills discovery and loading
  --prompt-template <path>       Load a prompt template file or directory (can be used multiple times)
  --no-prompt-templates, -np     Disable prompt template discovery and loading
  --theme <path>                 Load a theme file or directory (can be used multiple times)
  --use-theme <name[/name]>      Set the initial interactive theme for this run
  --no-themes                    Disable theme discovery and loading
  --no-context-files, -nc        Disable AGENTS.md and CLAUDE.md discovery and loading
  --export <file>                Export session file to HTML and exit
  --list-models [search]         List available models (with optional fuzzy search)
  --verbose                      Force verbose startup (overrides quietStartup setting)
  --tui-mode <mode>              TUI mode: fullscreen (default) or regular
  --approve, -a                  Trust project-local files for this run
  --no-approve, -na              Ignore project-local files for this run
  --offline                      Disable startup network operations (same as RPI_OFFLINE=1)
  --                             End option parsing; treat remaining arguments as messages/files
  --help, -h                     Show this help
  --version, -v                  Show version number

Extensions can register additional flags (e.g., --plan from plan-mode extension).{extension_flags_text}

{examples_bold}
  # Print a provider API key for an external client
  {APP_NAME} auth print-api-key --provider openai

  # Print an OAuth bearer token for an external client (refreshes if expired)
  {APP_NAME} auth print-bearer-token --provider openai-codex

  # Interactive mode
  {APP_NAME}

  # Interactive mode with initial prompt
  {APP_NAME} "List all .ts files in src/"

  # Include files in initial message
  {APP_NAME} @prompt.md @image.png "What color is the sky?"

  # Non-interactive mode (process and exit)
  {APP_NAME} -p "List all .ts files in src/"

  # Multiple messages (interactive)
  {APP_NAME} "Read package.json" "What dependencies do we have?"

  # Continue previous session
  {APP_NAME} --continue "What did we discuss?"

  # Start a named session
  {APP_NAME} --name "Refactor auth module"

  # Use different model
  {APP_NAME} --provider openai --model gpt-4o-mini "Help me refactor this code"

  # Use model with provider prefix (no --provider needed)
  {APP_NAME} --model openai/gpt-4o "Help me refactor this code"

  # Use model with thinking level shorthand
  {APP_NAME} --model sonnet:high "Solve this complex problem"

  # Limit model cycling to specific models
  {APP_NAME} --models claude-sonnet,claude-haiku,gpt-4o

  # Limit to a specific provider with glob pattern
  {APP_NAME} --models "github-copilot/*"

  # Cycle models with fixed thinking levels
  {APP_NAME} --models sonnet:high,haiku:low

  # Start with a specific thinking level
  {APP_NAME} --thinking high "Solve this complex problem"

  # Read-only mode (no file modifications possible)
  {APP_NAME} --tools read,grep,find,ls -p "Review the code in src/"

  # Codemode with only the tools of one MCP server
  {APP_NAME} --tools read,bash,codemode,'mcp__radius__*'

  # Disable one tool while keeping the rest available
  {APP_NAME} --exclude-tools ask_question

  # Export a session file to HTML
  {APP_NAME} --export ~/{CONFIG_DIR_NAME}/agent/sessions/--path--/session.jsonl
  {APP_NAME} --export session.jsonl output.html

{env_bold}
  ANTHROPIC_AUTH_TOKEN             - Anthropic bearer auth token
  ANTHROPIC_API_KEY                - Anthropic Claude API key
  ANTHROPIC_OAUTH_TOKEN            - Anthropic OAuth token (alternative to API key)
  ANT_LING_API_KEY                 - Ant Ling API key
  OPENAI_API_KEY                   - OpenAI GPT API key
  AZURE_OPENAI_API_KEY             - Azure OpenAI API key
  AZURE_OPENAI_BASE_URL            - Azure OpenAI/Cognitive Services base URL (e.g. https://{{resource}}.openai.azure.com)
  AZURE_OPENAI_RESOURCE_NAME       - Azure OpenAI resource name (alternative to base URL)
  AZURE_OPENAI_API_VERSION         - Azure OpenAI API version (default: v1)
  AZURE_OPENAI_DEPLOYMENT_NAME_MAP - Azure OpenAI model=deployment map (comma-separated)
  DEEPSEEK_API_KEY                 - DeepSeek API key
  NVIDIA_API_KEY                   - NVIDIA NIM API key
  GEMINI_API_KEY                   - Google Gemini API key
  GROQ_API_KEY                     - Groq API key
  CEREBRAS_API_KEY                 - Cerebras API key
  XAI_API_KEY                      - xAI Grok API key
  FIREWORKS_API_KEY                - Fireworks API key
  TOGETHER_API_KEY                 - Together AI API key
  OPENROUTER_API_KEY               - OpenRouter API key
  AI_GATEWAY_API_KEY               - Vercel AI Gateway API key
  ZAI_API_KEY                      - ZAI Coding Plan API key (Global)
  ZAI_CODING_CN_API_KEY            - ZAI Coding Plan API key (China)
  MISTRAL_API_KEY                  - Mistral API key
  MINIMAX_API_KEY                  - MiniMax API key
  MOONSHOT_API_KEY                 - Moonshot AI API key
  OPENCODE_API_KEY                 - OpenCode Zen/OpenCode Go API key
  KIMI_API_KEY                     - Kimi For Coding API key
  META_API_KEY                     - Meta Model API key
  CLOUDFLARE_API_KEY               - Cloudflare API token (Workers AI and AI Gateway)
  CLOUDFLARE_ACCOUNT_ID            - Cloudflare account id (required for both)
  CLOUDFLARE_GATEWAY_ID            - Cloudflare AI Gateway slug (required for AI Gateway)
  QWEN_TOKEN_PLAN_API_KEY          - Qwen Token Plan API key (international region)
  QWEN_TOKEN_PLAN_CN_API_KEY       - Qwen Token Plan API key (China region)
  XIAOMI_API_KEY                   - Xiaomi MiMo API key (api.xiaomimimo.com billing)
  XIAOMI_TOKEN_PLAN_CN_API_KEY     - Xiaomi MiMo Token Plan API key (China region)
  XIAOMI_TOKEN_PLAN_AMS_API_KEY    - Xiaomi MiMo Token Plan API key (Amsterdam region)
  XIAOMI_TOKEN_PLAN_SGP_API_KEY    - Xiaomi MiMo Token Plan API key (Singapore region)
  AWS_PROFILE                      - AWS profile for Amazon Bedrock
  AWS_ACCESS_KEY_ID                - AWS access key for Amazon Bedrock
  AWS_SECRET_ACCESS_KEY            - AWS secret key for Amazon Bedrock
  AWS_BEARER_TOKEN_BEDROCK         - Bedrock API key (bearer token)
  AWS_REGION                       - AWS region for Amazon Bedrock (e.g., us-east-1)
  {ENV_AGENT_DIR:<32} - Config directory (default: ~/{CONFIG_DIR_NAME}/agent, overridden by --agent-dir)
  {ENV_SESSION_DIR:<32} - Session storage directory (overridden by --session-dir)
  RPI_PACKAGE_DIR                  - Override package directory (for Nix/Guix store paths)
  RPI_OFFLINE                      - Disable startup network operations when set to 1/true/yes
  RPI_SKIP_VERSION_CHECK           - Disable the version update check when set to any non-empty value
  RPI_SHARE_VIEWER_URL             - Base URL for /share command (default: https://revpi.dev/session/)
  RPI_VERSION_CHECK_URL            - Version check endpoint (default: https://revpi.dev/api/latest-version; "off" disables)
  RPI_MODEL_CATALOG_URL            - Remote model catalog base URL (default: https://revpi.dev; "off" disables)
  RPI_REGISTRY_URL                 - Extension registry base URL (default: https://revpi.dev; "off" disables)

{tools_bold}
  read   - Read file contents
  bash   - Execute bash commands
  edit   - Edit files with find/replace
  write  - Write files (creates/overwrites)
  grep   - Search file contents (read-only, off by default)
  find   - Find files by glob pattern (read-only, off by default)
  ls     - List directory contents (read-only, off by default)
"#,
        app_bold = bold(APP_NAME, use_ansi),
        usage_bold = bold("Usage:", use_ansi),
        commands_bold = bold("Commands:", use_ansi),
        options_bold = bold("Options:", use_ansi),
        examples_bold = bold("Examples:", use_ansi),
        env_bold = bold("Environment Variables:", use_ansi),
        tools_bold = bold("Built-in Tool Names:", use_ansi),
        extension_flags_text = extension_flags_text,
    )
}

#[cfg(test)]
mod tests {
    //! Port of `packages/coding-agent/test/args.test.ts`.

    use super::*;

    fn args(input: &[&str]) -> Args {
        parse_args(&input.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    // `--` option separator (args.ts:82-92 @ 74786a748 + bcad846f9)

    #[test]
    fn test_double_dash_terminates_option_parsing() {
        let result = args(&["--", "-x", "--flag"]);
        assert_eq!(result.messages, vec!["-x", "--flag"]);
        assert!(result.unknown_flags.is_empty());
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn test_double_dash_preserves_file_args() {
        let result = args(&["--", "@prompt.md", "hello"]);
        assert_eq!(result.file_args, vec!["prompt.md"]);
        assert_eq!(result.messages, vec!["hello"]);
    }

    #[test]
    fn test_only_first_double_dash_acts_as_separator() {
        let result = args(&["--", "a", "--", "b"]);
        assert_eq!(result.messages, vec!["a", "--", "b"]);
    }

    #[test]
    fn test_double_dash_does_not_stop_preceding_option_values() {
        let result = args(&["--model", "gpt", "--", "-p"]);
        assert_eq!(result.model.as_deref(), Some("gpt"));
        assert_eq!(result.messages, vec!["-p"]);
    }

    #[test]
    fn test_bare_double_dash_alone_is_not_an_empty_long_flag() {
        // Regression shape: the old `strip_prefix("--")` path swallowed a
        // bare `--` as an empty-name unknown boolean flag.
        let result = args(&["--"]);
        assert!(result.unknown_flags.is_empty());
        assert!(result.messages.is_empty());
    }

    // --use-theme (args.ts:180-187 @ 9795d6023)

    #[test]
    fn test_parses_use_theme() {
        let result = args(&["--use-theme", "dark"]);
        assert_eq!(result.use_theme.as_deref(), Some("dark"));
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn test_parses_use_theme_dark_light_pair() {
        let result = args(&["--use-theme", "light-theme/dark-theme"]);
        assert_eq!(result.use_theme.as_deref(), Some("light-theme/dark-theme"));
    }

    #[test]
    fn test_use_theme_missing_value_is_error() {
        let result = args(&["--use-theme"]);
        assert_eq!(result.use_theme, None);
        assert_eq!(result.diagnostics.len(), 1);
        assert!(
            result.diagnostics[0]
                .message
                .contains("--use-theme requires a theme name")
        );
    }

    #[test]
    fn test_use_theme_dash_prefixed_value_is_error() {
        let result = args(&["--use-theme", "-other-flag"]);
        assert_eq!(result.use_theme, None);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("--use-theme requires a theme name"))
        );
    }

    // --version flag

    #[test]
    fn test_parses_version_flag() {
        assert!(args(&["--version"]).version);
    }

    #[test]
    fn test_parses_v_shorthand() {
        assert!(args(&["-v"]).version);
    }

    #[test]
    fn test_version_takes_precedence_over_other_args() {
        let result = args(&["--version", "--help", "some message"]);
        assert!(result.version);
        assert!(result.help);
        assert!(result.messages.contains(&"some message".to_owned()));
    }

    // --help flag

    #[test]
    fn test_parses_help_flag() {
        assert!(args(&["--help"]).help);
    }

    #[test]
    fn test_parses_h_shorthand() {
        assert!(args(&["-h"]).help);
    }

    // --print flag

    #[test]
    fn test_parses_print_flag() {
        assert!(args(&["--print"]).print);
    }

    #[test]
    fn test_parses_p_shorthand() {
        assert!(args(&["-p"]).print);
    }

    #[test]
    fn test_parses_prompt_after_p_even_when_it_starts_with_yaml_frontmatter() {
        let prompt = "---\ntitle: hello\n---\nSay hi.";
        let result = args(&["-p", prompt]);
        assert!(result.print);
        assert_eq!(result.messages, vec![prompt.to_owned()]);
        assert!(result.unknown_flags.is_empty());
    }

    #[test]
    fn test_does_not_consume_options_after_p_as_prompts() {
        let result = args(&["-p", "--provider", "openai", "Say hi."]);
        assert!(result.print);
        assert_eq!(result.provider.as_deref(), Some("openai"));
        assert_eq!(result.messages, vec!["Say hi.".to_owned()]);
    }

    #[test]
    fn test_p_swallows_triple_dash_value() {
        // `---foo` is swallowed; `-foo` / `--foo` are not (args.ts:143).
        let result = args(&["-p", "---foo"]);
        assert_eq!(result.messages, vec!["---foo".to_owned()]);

        let result = args(&["-p", "-foo"]);
        assert!(result.messages.is_empty());
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error("Unknown option: -foo")]
        );

        let result = args(&["-p", "--foo"]);
        assert!(result.messages.is_empty());
        assert_eq!(
            result.unknown_flag("foo"),
            Some(&UnknownFlagValue::Boolean(true))
        );
    }

    // --continue flag

    #[test]
    fn test_parses_continue_flag() {
        assert!(args(&["--continue"]).continue_);
    }

    #[test]
    fn test_parses_c_shorthand() {
        assert!(args(&["-c"]).continue_);
    }

    // --resume flag

    #[test]
    fn test_parses_resume_flag() {
        assert!(args(&["--resume"]).resume);
    }

    #[test]
    fn test_parses_r_shorthand() {
        assert!(args(&["-r"]).resume);
    }

    // flags with values

    #[test]
    fn test_parses_provider() {
        assert_eq!(
            args(&["--provider", "openai"]).provider.as_deref(),
            Some("openai")
        );
    }

    /// #10236 (`0c453048b`): `--provider` requires `--model`.
    #[test]
    fn test_provider_without_model_is_an_error() {
        let result = args(&["--provider", "openai"]);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "--provider requires --model (for example: --provider openai --model <pattern>)"
            )]
        );
        // With a model the pair is accepted.
        let result = args(&["--provider", "openai", "--model", "gpt-4o"]);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    }

    #[test]
    fn test_parses_model() {
        assert_eq!(
            args(&["--model", "gpt-4o"]).model.as_deref(),
            Some("gpt-4o")
        );
    }

    #[test]
    fn test_parses_api_key() {
        assert_eq!(
            args(&["--api-key", "sk-test-key"]).api_key.as_deref(),
            Some("sk-test-key")
        );
    }

    #[test]
    fn test_parses_system_prompt() {
        assert_eq!(
            args(&["--system-prompt", "You are a helpful assistant"])
                .system_prompt
                .as_deref(),
            Some("You are a helpful assistant")
        );
    }

    #[test]
    fn test_parses_append_system_prompt() {
        assert_eq!(
            args(&["--append-system-prompt", "Additional context"]).append_system_prompt,
            Some(vec!["Additional context".to_owned()])
        );
    }

    #[test]
    fn test_parses_multiple_append_system_prompt_flags() {
        assert_eq!(
            args(&[
                "--append-system-prompt",
                "Context A",
                "--append-system-prompt",
                "Context B"
            ])
            .append_system_prompt,
            Some(vec!["Context A".to_owned(), "Context B".to_owned()])
        );
    }

    // Issue #9045 (args.test.ts:150-188 @ e40126f57)

    #[test]
    fn test_parses_mode_values() {
        for (raw, expected) in [
            ("text", Mode::Text),
            ("json", Mode::Json),
            ("rpc", Mode::Rpc),
        ] {
            let result = args(&["--mode", raw]);
            assert_eq!(result.mode, Some(expected));
            assert!(result.diagnostics.is_empty());
        }
    }

    #[test]
    fn test_rejects_invalid_mode_values() {
        for raw in ["yaml", ""] {
            let result = args(&["--mode", raw, "--version"]);
            assert_eq!(result.mode, None);
            assert!(result.version);
            assert!(result.messages.is_empty());
            assert!(result.unknown_flags.is_empty());
            assert_eq!(
                result.diagnostics,
                vec![Diagnostic::error(format!(
                    "Invalid mode \"{raw}\". Valid values: text, json, rpc"
                ))]
            );
        }
    }

    #[test]
    fn test_reports_missing_mode_value() {
        let result = args(&["--mode"]);
        assert_eq!(result.mode, None);
        assert!(result.unknown_flags.is_empty());
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error("--mode requires text, json, or rpc")]
        );
    }

    #[test]
    fn test_does_not_consume_another_option_as_mode_value() {
        let result = args(&["--mode", "--version"]);
        assert_eq!(result.mode, None);
        assert!(result.version);
        assert!(result.unknown_flags.is_empty());
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error("--mode requires text, json, or rpc")]
        );
    }

    #[test]
    fn test_reports_invalid_mode_value_after_a_valid_one() {
        let result = args(&["--mode", "json", "--mode", "yaml"]);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "Invalid mode \"yaml\". Valid values: text, json, rpc"
            )]
        );
    }

    #[test]
    fn test_parses_session() {
        assert_eq!(
            args(&["--session", "/path/to/session.jsonl"])
                .session
                .as_deref(),
            Some("/path/to/session.jsonl")
        );
    }

    #[test]
    fn test_parses_session_id() {
        assert_eq!(
            args(&["--session-id", "orchestrated-session"])
                .session_id
                .as_deref(),
            Some("orchestrated-session")
        );
    }

    #[test]
    fn test_parses_fork() {
        let result = args(&["--fork", "1234abcd"]);
        assert_eq!(result.fork.as_deref(), Some("1234abcd"));
        assert!(result.messages.is_empty());
    }

    #[test]
    fn test_empty_string_values_are_falsy() {
        // JS truthiness: `--fork ""` / `--session ""` / `--api-key ""`
        // behave as if the flag was never passed (main.ts:206/274/297/705).
        let result = args(&["--fork", ""]);
        assert_eq!(result.fork, None);
        let result = args(&["--session", ""]);
        assert_eq!(result.session, None);
        let result = args(&["--api-key", ""]);
        assert_eq!(result.api_key, None);
    }

    #[test]
    fn test_parses_export() {
        assert_eq!(
            args(&["--export", "session.jsonl"]).export.as_deref(),
            Some("session.jsonl")
        );
    }

    #[test]
    fn test_parses_thinking() {
        assert_eq!(
            args(&["--thinking", "high"]).thinking,
            Some(ThinkingLevel::High)
        );
    }

    #[test]
    fn test_invalid_thinking_level_is_warning_only() {
        let result = args(&["--thinking", "bogus"]);
        assert_eq!(result.thinking, None);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::warning(
                "Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max"
            )]
        );
    }

    #[test]
    fn test_parses_models_as_comma_separated_list() {
        assert_eq!(
            args(&["--models", "gpt-4o,claude-sonnet,gemini-pro"]).models,
            Some(vec![
                "gpt-4o".to_owned(),
                "claude-sonnet".to_owned(),
                "gemini-pro".to_owned()
            ])
        );
    }

    /// Issue #10334 (`9b3c19da5`): empty entries are ignored.
    #[test]
    fn test_ignores_empty_models_entries() {
        let result = args(&["--models", "gpt-4o, ,claude-sonnet,"]);
        assert_eq!(
            result.models,
            Some(vec!["gpt-4o".to_owned(), "claude-sonnet".to_owned()])
        );
        // Consecutive commas and a whitespace-only payload.
        let result = args(&["--models", ",,"]);
        assert_eq!(result.models, Some(Vec::new()));
    }

    // --name flag

    #[test]
    fn test_parses_name_flag_with_value() {
        assert_eq!(
            args(&["--name", "my-session"]).name.as_deref(),
            Some("my-session")
        );
    }

    #[test]
    fn test_parses_n_shorthand() {
        assert_eq!(
            args(&["-n", "quick-session"]).name.as_deref(),
            Some("quick-session")
        );
    }

    #[test]
    fn test_preserves_empty_values_for_main_validation() {
        assert_eq!(args(&["--name", ""]).name.as_deref(), Some(""));
    }

    #[test]
    fn test_reports_missing_value() {
        assert_eq!(
            args(&["--name"]).diagnostics,
            vec![Diagnostic::error("--name requires a value")]
        );
    }

    #[test]
    fn test_name_works_alongside_other_flags() {
        let result = args(&[
            "--name",
            "named-run",
            "--print",
            "--model",
            "gpt-4o",
            "hello",
        ]);
        assert_eq!(result.name.as_deref(), Some("named-run"));
        assert!(result.print);
        assert_eq!(result.model.as_deref(), Some("gpt-4o"));
        assert_eq!(result.messages, vec!["hello".to_owned()]);
    }

    // --no-session flag

    #[test]
    fn test_parses_no_session_flag() {
        assert!(args(&["--no-session"]).no_session);
    }

    // `--no-mcp` (cli/args.ts:191-192 @ 04b97ef00)

    #[test]
    fn test_parses_no_mcp_flag() {
        let result = args(&["--no-mcp"]);
        assert!(result.no_mcp);
        assert!(result.unknown_flags.is_empty());
    }

    #[test]
    fn test_help_contains_no_mcp_and_tool_pattern_lines() {
        let help = print_help(&[], false);
        assert!(
            help.contains(
                "--no-mcp                       Disable built-in MCP support: no servers connect and no MCP tools"
            ),
            "help text must contain the --no-mcp line"
        );
        assert!(
            help.contains(
                "--tools, -t <tools>            Comma-separated allowlist of tool names or patterns (*) to enable"
            ),
            "help text must describe --tools patterns"
        );
        assert!(
            help.contains("Keeps MCP tools unless an entry starts with mcp__"),
            "help text must describe the MCP retention rule"
        );
    }

    // `--tools`/`--exclude-tools` patterns and modifiers
    // (args.test.ts:458-490 @ 04b97ef00)

    #[test]
    fn test_parses_tool_modifiers() {
        let result = args(&["-t", "+codemode,-write"]);
        assert_eq!(
            result.tools,
            Some(vec!["+codemode".to_owned(), "-write".to_owned()])
        );
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn test_rejects_tool_names_mixed_with_modifiers() {
        let result = args(&["--tools", "read,+codemode"]);
        assert_eq!(result.tools, None);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "--tools: tool names cannot be mixed with +name or -name entries"
            )]
        );
    }

    #[test]
    fn test_rejects_patterns_in_tool_modifiers() {
        let result = args(&["-t", "+mcp__radius__*"]);
        assert_eq!(result.tools, None);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "-t: +name and -name entries take exact tool names, not patterns: +mcp__radius__*"
            )]
        );
    }

    #[test]
    fn test_parses_tool_patterns_and_empty_entries() {
        let result = args(&["--tools", "read, ,mcp__radius__*"]);
        assert_eq!(
            result.tools,
            Some(vec!["read".to_owned(), "mcp__radius__*".to_owned()])
        );
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn test_parses_exclude_tool_patterns() {
        assert_eq!(
            args(&["--exclude-tools", "mcp__*,"]).exclude_tools,
            Some(vec!["mcp__*".to_owned()])
        );
    }

    // --extension flag

    #[test]
    fn test_parses_single_extension() {
        assert_eq!(
            args(&["--extension", "./my-extension.ts"]).extensions,
            Some(vec!["./my-extension.ts".to_owned()])
        );
    }

    #[test]
    fn test_parses_e_shorthand() {
        assert_eq!(
            args(&["-e", "./my-extension.ts"]).extensions,
            Some(vec!["./my-extension.ts".to_owned()])
        );
    }

    #[test]
    fn test_parses_multiple_extension_flags() {
        assert_eq!(
            args(&["--extension", "./ext1.ts", "-e", "./ext2.ts"]).extensions,
            Some(vec!["./ext1.ts".to_owned(), "./ext2.ts".to_owned()])
        );
    }

    // --no-extensions flag

    #[test]
    fn test_parses_no_extensions_flag() {
        assert!(args(&["--no-extensions"]).no_extensions);
    }

    #[test]
    fn test_parses_no_extensions_with_explicit_e_flags() {
        let result = args(&["--no-extensions", "-e", "foo.ts", "-e", "bar.ts"]);
        assert!(result.no_extensions);
        assert_eq!(
            result.extensions,
            Some(vec!["foo.ts".to_owned(), "bar.ts".to_owned()])
        );
    }

    // --skill flag

    #[test]
    fn test_parses_single_skill() {
        assert_eq!(
            args(&["--skill", "./skill-dir"]).skills,
            Some(vec!["./skill-dir".to_owned()])
        );
    }

    #[test]
    fn test_parses_multiple_skill_flags() {
        assert_eq!(
            args(&["--skill", "./skill-a", "--skill", "./skill-b"]).skills,
            Some(vec!["./skill-a".to_owned(), "./skill-b".to_owned()])
        );
    }

    // --prompt-template flag

    #[test]
    fn test_parses_single_prompt_template() {
        assert_eq!(
            args(&["--prompt-template", "./prompts"]).prompt_templates,
            Some(vec!["./prompts".to_owned()])
        );
    }

    #[test]
    fn test_parses_multiple_prompt_template_flags() {
        assert_eq!(
            args(&["--prompt-template", "./one", "--prompt-template", "./two"]).prompt_templates,
            Some(vec!["./one".to_owned(), "./two".to_owned()])
        );
    }

    // --theme flag

    #[test]
    fn test_parses_single_theme() {
        assert_eq!(
            args(&["--theme", "./theme.json"]).themes,
            Some(vec!["./theme.json".to_owned()])
        );
    }

    #[test]
    fn test_parses_multiple_theme_flags() {
        assert_eq!(
            args(&["--theme", "./dark.json", "--theme", "./light.json"]).themes,
            Some(vec!["./dark.json".to_owned(), "./light.json".to_owned()])
        );
    }

    // --no-skills flag

    #[test]
    fn test_parses_no_skills_flag() {
        assert!(args(&["--no-skills"]).no_skills);
    }

    // --no-prompt-templates flag

    #[test]
    fn test_parses_no_prompt_templates_flag() {
        assert!(args(&["--no-prompt-templates"]).no_prompt_templates);
    }

    // --no-themes flag

    #[test]
    fn test_parses_no_themes_flag() {
        assert!(args(&["--no-themes"]).no_themes);
    }

    // --no-context-files flag

    #[test]
    fn test_parses_no_context_files_flag() {
        assert!(args(&["--no-context-files"]).no_context_files);
    }

    #[test]
    fn test_parses_nc_shorthand() {
        assert!(args(&["-nc"]).no_context_files);
    }

    // project approval flags

    #[test]
    fn test_parses_approve() {
        assert_eq!(args(&["--approve"]).project_trust_override, Some(true));
    }

    #[test]
    fn test_parses_a_shorthand() {
        assert_eq!(args(&["-a"]).project_trust_override, Some(true));
    }

    #[test]
    fn test_parses_no_approve() {
        assert_eq!(args(&["--no-approve"]).project_trust_override, Some(false));
    }

    #[test]
    fn test_parses_na_shorthand() {
        assert_eq!(args(&["-na"]).project_trust_override, Some(false));
    }

    // --verbose flag

    #[test]
    fn test_parses_verbose_flag() {
        assert!(args(&["--verbose"]).verbose);
    }

    // --offline flag

    #[test]
    fn test_parses_offline_flag() {
        assert!(args(&["--offline"]).offline);
    }

    // --tui-mode flag (args.ts:180-192 @ f074efd92, test/args.test.ts:332-355)

    #[test]
    fn test_parses_tui_mode_regular() {
        assert_eq!(
            args(&["--tui-mode", "regular"]).tui_mode,
            Some(TuiMode::Regular)
        );
    }

    #[test]
    fn test_parses_tui_mode_fullscreen() {
        assert_eq!(
            args(&["--tui-mode", "fullscreen"]).tui_mode,
            Some(TuiMode::Fullscreen)
        );
    }

    #[test]
    fn test_tui_mode_rejects_invalid_modes() {
        let result = args(&["--tui-mode", "other"]);
        assert_eq!(result.tui_mode, None);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "Invalid TUI mode \"other\". Valid values: regular, fullscreen"
            )]
        );
    }

    #[test]
    fn test_tui_mode_requires_a_mode() {
        let result = args(&["--tui-mode"]);
        assert_eq!(result.tui_mode, None);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "--tui-mode requires regular or fullscreen"
            )]
        );
    }

    #[test]
    fn test_tui_mode_requires_value_when_next_is_flag() {
        let result = args(&["--tui-mode", "--verbose"]);
        assert_eq!(result.tui_mode, None);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error(
                "--tui-mode requires regular or fullscreen"
            )]
        );
    }

    #[test]
    fn test_tui_mode_does_not_recognize_old_ui_mode_flag() {
        let result = args(&["--ui-mode", "fullscreen"]);
        assert_eq!(result.tui_mode, None);
        assert_eq!(
            result.unknown_flag("ui-mode"),
            Some(&UnknownFlagValue::String("fullscreen".to_owned()))
        );
    }

    #[test]
    fn test_alt_maps_to_fullscreen() {
        // rpi deviation G4: --alt is a hidden compatibility alias.
        assert_eq!(args(&["--alt"]).tui_mode, Some(TuiMode::Fullscreen));
    }

    #[test]
    fn test_alt_not_in_unknown_flags() {
        let result = args(&["--alt"]);
        assert!(result.unknown_flags.is_empty());
    }

    #[test]
    fn test_help_contains_tui_mode_line() {
        let help = print_help(&[], false);
        assert!(
            help.contains(
                "--tui-mode <mode>              TUI mode: fullscreen (default) or regular"
            ),
            "help text must contain --tui-mode line"
        );
    }

    #[test]
    fn test_help_contains_meta_api_key_line() {
        // `META_API_KEY` env line (cli/args.ts @ b73412a37, V15-15).
        let help = print_help(&[], false);
        assert!(
            help.contains("META_API_KEY                     - Meta Model API key"),
            "help text must contain META_API_KEY line"
        );
    }

    #[test]
    fn test_help_does_not_contain_alt() {
        let help = print_help(&[], false);
        assert!(
            !help.contains("--alt"),
            "help text must not contain --alt (hidden alias)"
        );
    }

    // tool flags

    #[test]
    fn test_parses_no_tools_flag() {
        assert!(args(&["--no-tools"]).no_tools);
    }

    #[test]
    fn test_parses_nt_shorthand() {
        assert!(args(&["-nt"]).no_tools);
    }

    #[test]
    fn test_parses_no_builtin_tools_flag() {
        assert!(args(&["--no-builtin-tools"]).no_builtin_tools);
    }

    #[test]
    fn test_parses_nbt_shorthand() {
        assert!(args(&["-nbt"]).no_builtin_tools);
    }

    #[test]
    fn test_parses_tools_flag() {
        assert_eq!(
            args(&["--tools", "read,bash"]).tools,
            Some(vec!["read".to_owned(), "bash".to_owned()])
        );
    }

    #[test]
    fn test_parses_t_shorthand() {
        assert_eq!(
            args(&["-t", "read,bash"]).tools,
            Some(vec!["read".to_owned(), "bash".to_owned()])
        );
    }

    #[test]
    fn test_parses_exclude_tools_flag() {
        assert_eq!(
            args(&["--exclude-tools", "read,bash"]).exclude_tools,
            Some(vec!["read".to_owned(), "bash".to_owned()])
        );
    }

    #[test]
    fn test_parses_xt_shorthand() {
        assert_eq!(
            args(&["-xt", "read,bash"]).exclude_tools,
            Some(vec!["read".to_owned(), "bash".to_owned()])
        );
    }

    #[test]
    fn test_parses_no_tools_with_explicit_tools_flags() {
        let result = args(&["--no-tools", "--tools", "read,bash"]);
        assert!(result.no_tools);
        assert_eq!(
            result.tools,
            Some(vec!["read".to_owned(), "bash".to_owned()])
        );
    }

    #[test]
    fn test_parses_no_builtin_tools_with_explicit_tools_flags() {
        let result = args(&["--no-builtin-tools", "--tools", "read,bash"]);
        assert!(result.no_builtin_tools);
        assert_eq!(
            result.tools,
            Some(vec!["read".to_owned(), "bash".to_owned()])
        );
    }

    // messages and file args

    #[test]
    fn test_parses_plain_text_messages() {
        assert_eq!(
            args(&["hello", "world"]).messages,
            vec!["hello".to_owned(), "world".to_owned()]
        );
    }

    #[test]
    fn test_parses_file_arguments() {
        assert_eq!(
            args(&["@README.md", "@src/main.ts"]).file_args,
            vec!["README.md".to_owned(), "src/main.ts".to_owned()]
        );
    }

    #[test]
    fn test_parses_mixed_messages_and_file_args() {
        let result = args(&["@file.txt", "explain this", "@image.png"]);
        assert_eq!(
            result.file_args,
            vec!["file.txt".to_owned(), "image.png".to_owned()]
        );
        assert_eq!(result.messages, vec!["explain this".to_owned()]);
    }

    #[test]
    fn test_captures_unknown_long_flags_with_string_values() {
        let result = args(&["--unknown-flag", "message"]);
        assert!(result.messages.is_empty());
        assert_eq!(
            result.unknown_flag("unknown-flag"),
            Some(&UnknownFlagValue::String("message".to_owned()))
        );
    }

    #[test]
    fn test_captures_unknown_boolean_long_flags() {
        let result = args(&["--unknown-flag"]);
        assert_eq!(
            result.unknown_flag("unknown-flag"),
            Some(&UnknownFlagValue::Boolean(true))
        );
    }

    #[test]
    fn test_captures_unknown_long_flags_with_equals_syntax() {
        let result = args(&["--unknown-flag=value"]);
        assert_eq!(
            result.unknown_flag("unknown-flag"),
            Some(&UnknownFlagValue::String("value".to_owned()))
        );
    }

    #[test]
    fn test_unknown_short_option_is_error_diagnostic() {
        let result = args(&["-x"]);
        assert_eq!(
            result.diagnostics,
            vec![Diagnostic::error("Unknown option: -x")]
        );
    }

    // complex combinations

    #[test]
    fn test_parses_multiple_flags_together() {
        let result = args(&[
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet",
            "--print",
            "--thinking",
            "high",
            "@prompt.md",
            "Do the task",
        ]);
        assert_eq!(result.provider.as_deref(), Some("anthropic"));
        assert_eq!(result.model.as_deref(), Some("claude-sonnet"));
        assert!(result.print);
        assert_eq!(result.thinking, Some(ThinkingLevel::High));
        assert_eq!(result.file_args, vec!["prompt.md".to_owned()]);
        assert_eq!(result.messages, vec!["Do the task".to_owned()]);
    }

    // `--agent-dir` (cli/agent-dir-arg.ts @ fb0fe823, V110-02 FR-B R2)

    fn strings(input: &[&str]) -> Vec<String> {
        input.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn test_take_agent_dir_arg_removes_the_flag_and_keeps_the_rest() {
        let (rest, agent_dir) =
            take_agent_dir_arg(&strings(&["--agent-dir", "~/profiles/work", "-p", "hi"]))
                .expect("ok");
        assert_eq!(agent_dir.as_deref(), Some("~/profiles/work"));
        assert_eq!(rest, strings(&["-p", "hi"]));
        // The last one wins.
        let (_, agent_dir) =
            take_agent_dir_arg(&strings(&["--agent-dir", "/a", "--agent-dir", "/b"])).expect("ok");
        assert_eq!(agent_dir.as_deref(), Some("/b"));
        // Nothing after `--` is touched.
        let (rest, agent_dir) =
            take_agent_dir_arg(&strings(&["--", "--agent-dir", "/x"])).expect("ok");
        assert_eq!(agent_dir, None);
        assert_eq!(rest, strings(&["--", "--agent-dir", "/x"]));
        // A missing value is an error with the upstream message.
        let error = take_agent_dir_arg(&strings(&["--agent-dir"])).expect_err("error");
        assert_eq!(error, "--agent-dir requires a directory");
        // `parse_args` itself no longer sees the flag (it is applied before).
        let result = args(&["--session", "abc"]);
        assert!(result.resume_flags.is_empty());
    }

    /// `resumeFlags` (args.ts:313-317 @ fb0fe823): restriction and resource
    /// flags with their values, as typed and in order; everything else is
    /// left out.
    #[test]
    fn test_resume_flags_collect_restriction_and_resource_flags_as_typed() {
        let result = args(&[
            "-t",
            "read",
            "./ext.ts",
            "-e",
            "./other.ts",
            "--no-tools",
            "--models",
            "anthropic/*",
            "--session",
            "abc",
            "--use-theme",
            "dark",
            "--skill",
            "review",
        ]);
        assert_eq!(
            result.resume_flags,
            vec![
                "-t",
                "read",
                "-e",
                "./other.ts",
                "--no-tools",
                "--models",
                "anthropic/*",
                "--use-theme",
                "dark",
                "--skill",
                "review",
            ]
        );
        // `./ext.ts` is a positional message (it does not start with `-`).
        assert_eq!(result.messages, vec!["./ext.ts"]);
        // No restriction flags → nothing to repeat.
        assert!(args(&["--session", "abc", "hello"]).resume_flags.is_empty());
    }
}
