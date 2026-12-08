//! Port of the package-command branches of `packages/coding-agent/src/
//! package-manager-cli.ts` (`parsePackageCommand` + `handlePackageCommand`)
//! @ pi 0.82.1 (2efa728) — W6-C landed the `update --models` target (remote
//! model catalog refresh); T14-W2 landed `install` / `remove`
//! (`uninstall`) / `list`; T14-W3 lands the remaining `update` targets
//! (self / extensions / all / single-source) with the self-update plan and
//! release-note rendering (the upstream install-method command construction
//! was dropped with the ADR-0011 revision, 2026-08-10, D-055: rpi is
//! distributed only as a GitHub Releases binary). T18 adds the rpi-specific
//! binary lifecycle (ADR-0011, D-054): Binary installs self-update for real
//! (no more "print + exit 1"), and `self-uninstall` removes the binary
//! install. The `config` command lives in `cli::config_command`.
//!
//! Intentional differences (D-037, D-041):
//! - `--force` is inert for the models target (the refresh always runs with
//!   `force: true`, upstream `refreshModelCatalogs`).
//! - Project trust on the update path resolves through the stored
//!   trust.json decision only (`useSavedProjectTrustOnly: true`,
//!   package-manager-cli.ts:565-569): no UI prompt, no `project_trust`
//!   extension event (W4/T15); `-a`/`-na` override.
//! - Output is plain text (headless stdout); upstream chalk styling is
//!   TTY-only. The release note renders through the rpi-tui Markdown
//!   component with the identity theme.

use std::time::Duration;

use rpi_ai::models::ModelsRefreshOptions;
use rpi_tui::components::markdown::{Markdown, MarkdownTheme};
use rpi_tui::tui::Component;
use tokio_util::sync::CancellationToken;

use crate::config::{APP_NAME, PACKAGE_NAME, VERSION};
use crate::core::extension_registry::ExtensionInstallInfo;
use crate::core::model_runtime::{
    CreateModelRuntimeOptions, DEFAULT_MODEL_REFRESH_TIMEOUT_MS, ModelRuntime, ModelsPathInput,
};
use crate::core::package_manager::{
    ConfiguredPackage, DefaultPackageManager, InstallConfirmCallback, PackageCommandRunner,
    SystemPackageCommandRunner, UpdateApplySummary, UpdatePlan, UpdatePlanAction,
};
use crate::core::self_update::{BinarySelfUpdateRequest, BinarySelfUpdateSeam};
use crate::core::settings_manager::{SettingsManager, SettingsManagerCreateOptions};
use crate::core::skills::SourceScope;
use crate::core::trust_manager::{
    ProjectTrustContext, ProjectTrustStore, default_project_trust_from_settings,
    resolve_project_trusted,
};
use crate::core::version_check::{
    DEFAULT_UPDATE_VERSION_CHECK_TIMEOUT, LatestVersionTransport, ReqwestLatestVersionTransport,
    UpdateChannel, channel_probe_url, get_latest_rpi_release_with, is_newer_package_version,
    release_channel_label, version_check_endpoint, version_transition,
};
use crate::core::windows_update::fs::UpdateFs as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `getPackageCommandUsage("update")` (package-manager-cli.ts:86). The
/// literal `rpi` mirrors `APP_NAME` (config.rs); the
/// `usage_lines_start_with_app_name` test binds the two so a rename cannot
/// silently leave the help text stale (T14 review N-1).
pub const UPDATE_USAGE: &str = "rpi update [source|self|rpi] [--self|--extensions|--models|--all] [--extension <source>] [--version <ver>] [--rc] [--cleanup] [--approve|--no-approve] [--force] [--yes]";

/// V19-09 (ADR-0050, R7.6.2): the hidden preflight flag. `rpi
/// --verify-extension <path>` loads the extension at `<path>` in a
/// throwaway process and exits 0 when it loads; `rpi update` starts it as
/// a short-lived child. It never appears in a help text.
pub const VERIFY_EXTENSION_USAGE: &str = "rpi --verify-extension <path>";

/// V18-12 exact version grammar: a full semver version, optional leading
/// `v`, no range operators. Returns the canonical string without the `v`.
pub fn parse_exact_version(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
    semver::Version::parse(trimmed)
        .ok()
        .map(|parsed| parsed.to_string())
}

/// `UpdateTarget` (package-manager-cli.ts:35).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateTarget {
    All,
    Self_,
    Extensions { source: Option<String> },
    Models,
}

/// Parsed `update` command (the `PackageCommandOptions` subset the update
/// branch produces, package-manager-cli.ts:189-387).
#[derive(Debug, Default)]
pub struct ParsedUpdate {
    pub help: bool,
    pub invalid_option: Option<String>,
    pub invalid_argument: Option<String>,
    pub missing_option_value: Option<String>,
    pub conflicting_options: Option<String>,
    /// V18-12 FR-G/FR-H: exact version pin (`--version <ver>`) — rpi, one
    /// extension source, or every registry/`github:` row of an
    /// `--extensions` batch.
    pub version: Option<String>,
    pub invalid_version: Option<String>,
    pub target: Option<UpdateTarget>,
    /// `--force` — reinstall rpi even when the current version is latest
    /// (self target only; inert for the models target, see module docs).
    pub force: bool,
    /// `--yes` — rpi-specific (extension-distribution design §7.2 step 5):
    /// skip the native-extension confirmation prompt on registry/`github:`
    /// updates.
    pub yes: bool,
    /// `-a`/`--approve` / `-na`/`--no-approve`.
    pub project_trust_override: Option<bool>,
    /// Bare `rpi update` prints the extensions-skipped note
    /// (package-manager-cli.ts:368-369).
    pub show_extensions_skipped_note: bool,
    /// `--rc` — V14-19 (rpi-specific, no upstream counterpart): selects the
    /// pre-release (RC) update channel. Orthogonal to every target flag,
    /// adds no mutual exclusion (R6.1.2); no effect on `--models` (the model
    /// catalog has no channels, R6.5.4).
    pub rc: bool,
    /// V19-09 (rpi-specific, ADR-0050 R7.6.1): run the old-version cleanup
    /// scan instead of updating. Orthogonal to every target flag in the
    /// parser; when no target flag is given nothing is updated.
    pub cleanup: bool,
}

/// `parsePackageCommand` restricted to `update` (package-manager-cli.ts:
/// 216-371). Non-update package commands are not handled here.
pub fn parse_update_args(args: &[String]) -> ParsedUpdate {
    let rest = &args[1..];
    let mut parsed = ParsedUpdate::default();
    let mut source: Option<String> = None;
    let mut self_flag = false;
    let mut extensions_flag = false;
    let mut models_flag = false;
    let mut all_flag = false;
    let mut extension_flag_source: Option<String> = None;
    let mut version_flag: Option<String> = None;
    let mut version_seen = false;

    let mut index = 0;
    while index < rest.len() {
        let arg = &rest[index];
        if arg == "-h" || arg == "--help" {
            parsed.help = true;
        } else if arg == "-l" || arg == "--local" {
            // Valid for install/remove only (package-manager-cli.ts:223-230).
            parsed.invalid_option.get_or_insert_with(|| arg.clone());
        } else if arg == "--self" {
            self_flag = true;
        } else if arg == "--extensions" {
            extensions_flag = true;
        } else if arg == "--models" {
            models_flag = true;
        } else if arg == "--all" {
            all_flag = true;
        } else if arg == "--approve" || arg == "-a" {
            parsed.project_trust_override = Some(true);
        } else if arg == "--no-approve" || arg == "-na" {
            parsed.project_trust_override = Some(false);
        } else if arg == "--force" {
            // Only consumed by the self target (the models refresh always
            // forces; see module docs).
            parsed.force = true;
        } else if arg == "--yes" {
            // Rpi-specific: consumed by registry/`github:` extension
            // updates (the L0 confirmation gate).
            parsed.yes = true;
        } else if arg == "--rc" {
            // V14-19 (rpi-specific): pre-release channel selector for the
            // self and extensions targets; orthogonal to every target
            // flag — no new conflicts (FR-A R1).
            parsed.rc = true;
        } else if arg == "--cleanup" {
            // V19-09 (rpi-specific): retry the old-version cleanup instead
            // of updating; orthogonal to the target flags like `--rc`.
            parsed.cleanup = true;
        } else if arg == "--version" {
            // V18-12 FR-G/FR-H: exact version pin; consumes one value.
            if version_seen {
                parsed
                    .conflicting_options
                    .get_or_insert_with(|| "--version can only be provided once".to_owned());
            }
            version_seen = true;
            match rest.get(index + 1) {
                Some(value) if !value.starts_with('-') => {
                    match parse_exact_version(value) {
                        Some(version) => version_flag = Some(version),
                        None => {
                            parsed.invalid_version.get_or_insert_with(|| value.clone());
                        }
                    }
                    index += 1;
                }
                _ => {
                    parsed
                        .missing_option_value
                        .get_or_insert_with(|| arg.clone());
                }
            }
        } else if arg == "--extension" {
            let value = rest.get(index + 1);
            match value {
                Some(value) if !value.starts_with('-') => {
                    if extension_flag_source.is_some() {
                        parsed.conflicting_options.get_or_insert_with(|| {
                            "--extension can only be provided once".to_owned()
                        });
                    } else {
                        extension_flag_source = Some(value.clone());
                    }
                    index += 1;
                }
                _ => {
                    parsed
                        .missing_option_value
                        .get_or_insert_with(|| arg.clone());
                }
            }
        } else if arg.starts_with('-') {
            parsed.invalid_option.get_or_insert_with(|| arg.clone());
        } else if source.is_none() {
            source = Some(arg.clone());
        } else {
            parsed.invalid_argument.get_or_insert_with(|| arg.clone());
        }
        index += 1;
    }

    // V18-12: `--version` conflicts are resolved before any network call.
    // `--extensions --version <ver>` is allowed: it pins every registry and
    // `github:` source of the batch to that version (the lockstep set after
    // `rpi update --version <ver>`); npm and git rows are skipped with their
    // own pinning syntax in the note, local rows stay unmanaged as before.
    parsed.version = version_flag;
    if parsed.version.is_some() {
        if parsed.rc {
            parsed.conflicting_options.get_or_insert_with(|| {
                "--version cannot be combined with --rc (a prerelease version already selects the RC channel)"
                    .to_owned()
            });
        }
        if all_flag {
            parsed.conflicting_options.get_or_insert_with(|| {
                "--version cannot be combined with --all; pin rpi or the extensions at a time"
                    .to_owned()
            });
        }
        if models_flag {
            parsed
                .conflicting_options
                .get_or_insert_with(|| "--version cannot be combined with --models".to_owned());
        }
    }

    // Update target resolution + conflicts (package-manager-cli.ts:320-370).
    if all_flag && (self_flag || extensions_flag || models_flag || extension_flag_source.is_some())
    {
        parsed.conflicting_options.get_or_insert_with(|| {
            "--all cannot be combined with --self, --extensions, --models, or --extension"
                .to_owned()
        });
    }
    if all_flag && source.is_some() {
        parsed
            .conflicting_options
            .get_or_insert_with(|| "--all cannot be combined with a positional source".to_owned());
    }

    if models_flag {
        if self_flag || extensions_flag || all_flag || extension_flag_source.is_some() {
            parsed.conflicting_options.get_or_insert_with(|| {
                "--models cannot be combined with --self, --extensions, --all, or --extension"
                    .to_owned()
            });
        }
        if source.is_some() {
            parsed.conflicting_options.get_or_insert_with(|| {
                "--models cannot be combined with a positional source".to_owned()
            });
        }
        parsed.target = Some(UpdateTarget::Models);
    } else if let Some(extension_source) = extension_flag_source {
        if self_flag || extensions_flag || all_flag {
            parsed.conflicting_options.get_or_insert_with(|| {
                "--extension cannot be combined with --self, --extensions, or --all".to_owned()
            });
        }
        if source.is_some() {
            parsed.conflicting_options.get_or_insert_with(|| {
                "--extension cannot be combined with a positional source".to_owned()
            });
        }
        parsed.target = Some(UpdateTarget::Extensions {
            source: Some(extension_source),
        });
    } else if let Some(positional) = source {
        if positional == "self" || positional == "rpi" {
            parsed.target = Some(if extensions_flag {
                UpdateTarget::All
            } else {
                UpdateTarget::Self_
            });
        } else {
            if extensions_flag || self_flag || all_flag {
                parsed.conflicting_options.get_or_insert_with(|| {
                    "positional update targets cannot be combined with --self, --extensions, or --all"
                        .to_owned()
                });
            }
            parsed.target = Some(UpdateTarget::Extensions {
                source: Some(positional),
            });
        }
    } else if all_flag || (self_flag && extensions_flag) {
        parsed.target = Some(UpdateTarget::All);
    } else if self_flag {
        parsed.target = Some(UpdateTarget::Self_);
    } else if extensions_flag {
        parsed.target = Some(UpdateTarget::Extensions { source: None });
    } else {
        parsed.target = Some(UpdateTarget::Self_);
        parsed.show_extensions_skipped_note = true;
    }
    parsed
}

/// `printPackageCommandHelp("update")` (package-manager-cli.ts:150-173),
/// plain text (headless stdout; upstream chalk bold is TTY-only).
pub fn update_help() -> String {
    format!(
        r#"Usage:
  {UPDATE_USAGE}

Update rpi, installed packages, or model catalogs.

Options:
  --self                  Update rpi only (default when no target is given)
  --extensions            Update installed packages only
  --models                Refresh model catalogs only
  --all                   Update rpi and installed packages
  --extension <source>    Update one package only
  --version <ver>         Install an exact version: rpi itself, one extension
                          (update <source> --version <ver>) or every registry/github:
                          extension of --extensions; stable or RC, allows
                          downgrade/reinstall; npm/git/local rows are skipped;
                          conflicts with --rc/--all/--models
  --rc                    Update to the latest pre-release (RC) version;
                          applies to --self/--extensions/--all, no effect on
                          --models
  -a, --approve           Trust project-local files for this command
  -na, --no-approve       Ignore project-local files for this command
  --force                 Reinstall rpi even if the current version is latest
  --yes                   Skip the native (L0) extension confirmation prompt
                          (registry/github: extension installs and updates)
  --cleanup               Retry removing old-version files instead of
                          updating (Windows: leftover executables and
                          extension generations; exits 1 when some remain)

Short forms:
  {APP_NAME} update                Update rpi only
  {APP_NAME} update --all          Update rpi and all extensions
  {APP_NAME} update --rc           Update rpi to the latest RC version
  {APP_NAME} update --models       Refresh model catalogs only
  {APP_NAME} update <source>       Update one package
  {APP_NAME} update rpi            Update rpi only (self works as alias to rpi)
  {APP_NAME} update --version 0.1.8-rc.3
                                   Reinstall/pin rpi to an exact version
  {APP_NAME} update subagents --version 0.1.8-rc.3
                                   Install one extension at an exact version
                                   (npm/git/local sources use their own
                                   @version/@ref syntax instead)
  {APP_NAME} update --extensions --version 0.1.8-rc.3
                                   Pin every registry/github: extension to that
                                   version (the lockstep set after
                                   `update --version`)
"#
    )
}

/// Parse the hidden preflight invocation `rpi --verify-extension <path>`
/// (V19-09). `args` is the full argument vector after the program name;
/// `None` when the first argument is anything else.
pub fn parse_verify_extension(args: &[String]) -> Option<Result<PathBuf, String>> {
    if args.first().map(String::as_str) != Some(crate::core::windows_update::VERIFY_EXTENSION_FLAG)
    {
        return None;
    }
    Some(match args.get(1) {
        Some(path) if !path.starts_with('-') && args.len() == 2 => Ok(PathBuf::from(path)),
        Some(path) => Err(format!(
            "Usage: {VERIFY_EXTENSION_USAGE} (got {path} and {} more argument(s))",
            args.len().saturating_sub(2)
        )),
        None => Err(format!(
            "Missing value for --verify-extension. Usage: {VERIFY_EXTENSION_USAGE}"
        )),
    })
}

/// `refreshModelCatalogs` (package-manager-cli.ts:397-421): create the
/// runtime offline (cache restore only), then force-refresh model catalogs
/// over the network with a 15s timeout.
async fn refresh_model_catalogs() -> Result<(), String> {
    let agent_dir = crate::config::get_agent_dir();
    let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
        auth_path: Some(agent_dir.join("auth.json")),
        models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
        allow_model_network: false,
        ..Default::default()
    })
    .await;
    let token = CancellationToken::new();
    let abort = token.clone();
    let timeout = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(DEFAULT_MODEL_REFRESH_TIMEOUT_MS)).await;
        abort.cancel();
    });
    let result = runtime
        .refresh(Some(ModelsRefreshOptions {
            allow_network: Some(true),
            force: Some(true),
            signal: Some(token),
            ..Default::default()
        }))
        .await;
    timeout.abort();
    if result.aborted {
        return Err("Model catalog refresh timed out.".to_owned());
    }
    for (provider, message) in &result.warnings {
        eprintln!("Warning: could not refresh model catalog for {provider}: {message}");
    }
    if !result.errors.is_empty() {
        let details: Vec<String> = result
            .errors
            .iter()
            .map(|(provider, message)| format!("{provider}: {message}"))
            .collect();
        return Err(format!(
            "Could not refresh model catalogs: {}",
            details.join("; ")
        ));
    }
    Ok(())
}

/// `SelfUpdatePlan` (package-manager-cli.ts:467-473).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfUpdatePlan {
    pub package_name: String,
    pub version: String,
    pub should_run: bool,
    pub note: Option<String>,
}

/// `getSelfUpdatePlan` (package-manager-cli.ts:475-501). `endpoint` is the
/// resolved version-check URL (T14-W6a, ADR-0002 §8): `None` disables the
/// probe entirely (no request), surfacing the same error as an
/// unreachable/empty upstream response. `channel` (V14-19, rpi-specific)
/// selects which endpoint the probe hits: [`UpdateChannel::PreRelease`]
/// derives the RC endpoint from the same `endpoint` resolution
/// ([`channel_probe_url`]) — no separate RC configuration (R6.2.3).
async fn get_self_update_plan(
    force: bool,
    transport: &dyn LatestVersionTransport,
    endpoint: Option<&str>,
    channel: UpdateChannel,
) -> Result<SelfUpdatePlan, String> {
    let Some(url) = channel_probe_url(channel, endpoint) else {
        return Err(format!("Could not determine latest {APP_NAME} version."));
    };
    let latest_release = get_latest_rpi_release_with(
        VERSION,
        transport,
        &url,
        DEFAULT_UPDATE_VERSION_CHECK_TIMEOUT,
        crate::core::package_manager::is_offline_mode_enabled(),
        // The update path retries (package-manager-cli.ts:479 passes
        // `{ retry: true }`), unlike the startup check.
        true,
    )
    .await
    .map_err(|message| format!("Could not determine latest {APP_NAME} version: {message}"))?;
    let Some(latest_release) = latest_release else {
        return Err(format!("Could not determine latest {APP_NAME} version."));
    };

    let package_name = latest_release
        .package_name
        .unwrap_or_else(|| PACKAGE_NAME.to_string());
    if force
        || package_name != PACKAGE_NAME
        || is_newer_package_version(&latest_release.version, VERSION)
    {
        return Ok(SelfUpdatePlan {
            package_name,
            version: latest_release.version,
            should_run: true,
            note: latest_release.note,
        });
    }

    // V18-12 FR-C: the no-op line carries the current version and the
    // target release's channel (R3.10.8).
    println!(
        "{APP_NAME} {VERSION} is up to date ({})",
        release_channel_label(&latest_release.version)
    );
    Ok(SelfUpdatePlan {
        package_name,
        version: latest_release.version,
        should_run: false,
        note: None,
    })
}

/// Production resolves the current executable, the built-in release base
/// URLs (GitHub + official-site mirror) and the reqwest transport.
fn production_binary_seam() -> Result<BinarySelfUpdateSeam, String> {
    let exe_path = std::env::current_exe()
        .map_err(|error| format!("could not locate the {APP_NAME} executable: {error}"))?;
    Ok(BinarySelfUpdateSeam {
        exe_path,
        base_urls: vec![
            crate::core::self_update::RELEASE_DOWNLOAD_BASE_URL.to_string(),
            crate::core::self_update::SITE_DOWNLOAD_BASE_URL.to_string(),
        ],
        transport: Arc::new(crate::core::self_update::ReqwestBinaryDownloadTransport),
        stage_for_next_start: None,
    })
}

fn resolve_binary_seam(seam: Option<BinarySelfUpdateSeam>) -> Result<BinarySelfUpdateSeam, String> {
    seam.map(Ok).unwrap_or_else(production_binary_seam)
}

/// The plan lines shared by both landings: the transition, the downgrade
/// and channel warnings, the asset name.
fn print_self_update_plan(plan: &SelfUpdatePlan, extensions_skipped: bool) {
    let target = crate::config::build_target();
    let channel = release_channel_label(&plan.version);
    let mut plan_line = format!("{} · {channel}", version_transition(VERSION, &plan.version));
    if extensions_skipped {
        plan_line.push_str(" · plugins skipped (use --all)");
    }
    println!("{plan_line}");
    if crate::core::version_check::is_newer_package_version(VERSION, &plan.version) {
        eprintln!(
            "Warning: downgrading {APP_NAME} from {VERSION} to {}. Newer sessions/settings may \
             not be understood after the downgrade.",
            plan.version
        );
    }
    if !crate::core::version_check::is_prerelease_version(&plan.version)
        && crate::core::version_check::is_prerelease_version(VERSION)
    {
        eprintln!(
            "Warning: moving from a pre-release build ({VERSION}) to {channel} {}; settings and \
             extension ABIs are checked on the next start.",
            plan.version
        );
    }
    if let Some(target) = target {
        println!(
            "Asset: {}",
            crate::core::self_update::asset_file_name(&plan.version, target)
        );
    }
}

/// The Binary branch of the self target (T18, ADR-0011 §4) on Unix:
/// download + sha256 integrity check + atomic replace via
/// [`crate::core::self_update::run_binary_self_update`]. `seam` is the
/// test injection; production (`None`) uses [`production_binary_seam`].
async fn run_binary_self_update_branch(
    plan: &SelfUpdatePlan,
    seam: Option<BinarySelfUpdateSeam>,
    observer: &dyn crate::core::download::DownloadObserver,
    all_targets: bool,
    extensions_skipped: bool,
) -> i32 {
    let seam = match resolve_binary_seam(seam) {
        Ok(seam) => seam,
        Err(message) => {
            eprintln!("Error: {message}");
            return 1;
        }
    };
    print_self_update_plan(plan, extensions_skipped);
    let target = crate::config::build_target();
    let request = BinarySelfUpdateRequest {
        exe_path: &seam.exe_path,
        version: &plan.version,
        target,
    };
    match crate::core::self_update::run_binary_self_update_observed(
        &request,
        seam.transport.as_ref(),
        &seam.base_urls,
        observer,
    )
    .await
    {
        Ok(outcome) => {
            if let Some(warning) = &outcome.manifest_warning {
                eprintln!("Warning: {warning}");
            }
            // Release note after the replace (ADR-0011 §4 order: replace →
            // manifest → note).
            if let Some(note) = &plan.note {
                print_self_update_note(note);
            }
            println!("{}", success_line(&plan.version));
            println!("Installed: {}", seam.exe_path.display());
            println!("Restart {APP_NAME} to use the new version.");
            println!("Changelog: https://revpi.dev/changelog");
            0
        }
        Err(message) => {
            eprintln!("Error: {message}");
            eprintln!("{}", failure_line(all_targets));
            eprintln!("Retry: {APP_NAME} update --self");
            let asset_name = target
                .map(|target| crate::core::self_update::asset_file_name(&plan.version, target));
            let kept = asset_name.is_some_and(|asset_name| {
                crate::core::self_update::self_update_download_dir(&seam.exe_path)
                    .join(format!("{asset_name}.part"))
                    .exists()
            });
            if let Some(hint) = partial_resume_hint(&message, kept) {
                eprintln!("{hint}");
            }
            eprintln!(
                "Manual: {}",
                crate::core::self_update::manual_download_instruction(&plan.version, target)
            );
            eprintln!("Releases: {}", crate::config::SELF_UPDATE_DOWNLOAD_URL);
            1
        }
    }
}

/// The inputs of the Windows staging branch of the self target.
struct StageBranch<'a> {
    plan: &'a SelfUpdatePlan,
    seam: Option<BinarySelfUpdateSeam>,
    observer: &'a dyn crate::core::download::DownloadObserver,
    extensions: Vec<crate::core::windows_update::records::StagedExtension>,
    channel: UpdateChannel,
    force: bool,
    pinned: bool,
    all_targets: bool,
    extensions_skipped: bool,
}

/// The self branch on Windows (V19-09, ADR-0050 P0): download, verify and
/// stage the executable — and the extensions of the same `--all` batch —
/// without touching anything in place; the next start applies them. The
/// installed executable is only replaced by the startup transaction.
async fn run_binary_stage_branch(branch: StageBranch<'_>) -> i32 {
    use crate::core::windows_update::records::StagedExtension;
    use crate::core::windows_update::staging::{self, PendingState, StageOutcome, StageRequest};
    let StageBranch {
        plan,
        seam,
        observer,
        extensions,
        channel,
        force,
        pinned,
        all_targets,
        extensions_skipped,
    } = branch;
    let seam = match resolve_binary_seam(seam) {
        Ok(seam) => seam,
        Err(message) => {
            eprintln!("Error: {message}");
            return 1;
        }
    };
    print_self_update_plan(plan, extensions_skipped);
    let target = crate::config::build_target();
    let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
        &seam.exe_path,
        &crate::config::get_agent_dir(),
        std::env::current_dir().ok().as_deref(),
    );
    let fs = crate::core::windows_update::fs::RealFs;
    let log = |message: &str| {
        let (event, detail) = message.split_once(": ").unwrap_or((message, ""));
        crate::core::windows_update::update_log::log_event(
            &fs,
            Some(paths.log_path.as_path()),
            event,
            detail,
        );
    };
    let drop_staged_extensions = |extensions: &[StagedExtension]| {
        for extension in extensions {
            let _ = fs.remove_dir_all(&extension.staged_path);
        }
    };
    // The extensions of the batch apply right away when the executable is
    // not staged (`update --extensions` semantics).
    let land_staged_extensions = |extensions: &[StagedExtension]| {
        let probe = crate::core::windows_update::boot::SystemProcessProbe::new();
        let (placed, failed) = crate::core::windows_update::generations::land_staged_extensions(
            &fs,
            &paths.pins_dir(),
            &probe,
            extensions,
        );
        for name in &placed {
            println!("Extension update applied now: {name}");
        }
        for (name, error) in &failed {
            eprintln!("Warning: the {name} update could not be applied: {error}");
        }
        if !placed.is_empty() {
            println!("The extension updates take effect the next time rpi starts.");
        }
    };
    // An applied update waits for its first start: nothing new is staged
    // on top of it, and nothing is downloaded (R7.2.6).
    match staging::pending_state(&fs, &paths) {
        PendingState::Applied { version } => {
            land_staged_extensions(&extensions);
            println!("{}", staging::awaiting_first_boot_line(&version));
            return 0;
        }
        PendingState::Staged { version } if version == plan.version && extensions.is_empty() => {
            // The same version is already staged and complete: idempotent,
            // nothing is downloaded again.
            // The same completeness criterion as `stage_update`'s own
            // idempotency check, extensions included.
            let complete = crate::core::windows_update::records::read_record::<
                crate::core::windows_update::records::PendingUpdate,
            >(&fs, &paths.pending_path())
            .is_some_and(|pending| {
                crate::core::windows_update::staging::staged_update_is_complete(&fs, &pending)
            });
            if complete {
                land_staged_extensions(&extensions);
                println!(
                    "rpi {} is already downloaded. It takes effect the next time rpi starts.",
                    plan.version
                );
                return 0;
            }
        }
        _ => {}
    }
    let request = BinarySelfUpdateRequest {
        exe_path: &seam.exe_path,
        version: &plan.version,
        target,
    };
    let verified = match crate::core::self_update::download_release_asset(
        &request,
        seam.transport.as_ref(),
        &seam.base_urls,
        observer,
    )
    .await
    {
        Ok(verified) => verified,
        Err(message) => {
            drop_staged_extensions(&extensions);
            eprintln!("Error: {message}");
            eprintln!("{}", stage_failure_line(all_targets, extensions.len()));
            eprintln!("Retry: {APP_NAME} update --self");
            eprintln!(
                "Manual: {}",
                crate::core::self_update::manual_download_instruction(&plan.version, target)
            );
            return 1;
        }
    };
    let exe = match target {
        Some(target) => crate::core::self_update::extract_release_binary(target, &verified.archive),
        None => Err(
            "This build does not know its target triple, so the release archive cannot be read."
                .to_owned(),
        ),
    };
    let exe = match exe {
        Ok(exe) => exe,
        Err(message) => {
            drop_staged_extensions(&extensions);
            eprintln!("Error: {message}");
            eprintln!("{}", stage_failure_line(all_targets, extensions.len()));
            return 1;
        }
    };
    let stage = StageRequest {
        target_version: &plan.version,
        channel,
        force,
        pinned,
        running_version: VERSION,
        release: &verified,
        exe: &exe,
        target: target.unwrap_or_default(),
        extensions,
    };
    let staged_extensions = stage.extensions.clone();
    match staging::stage_update(&fs, &paths, &stage, &log) {
        Ok(StageOutcome::Staged {
            version,
            extensions,
            replaced_previous,
        }) => {
            if replaced_previous {
                eprintln!("Replaced the previously staged update.");
            }
            println!("{}", staging::staged_success_line(&version, &extensions));
            if let Some(note) = &plan.note {
                print_self_update_note(note);
            }
            println!("Staged: {}", paths.binary_staging_dir(&version).display());
            println!("Changelog: https://revpi.dev/changelog");
            0
        }
        Ok(StageOutcome::AlreadyStaged { version, .. }) => {
            land_staged_extensions(&staged_extensions);
            println!(
                "rpi {version} is already downloaded. It takes effect the next time rpi starts."
            );
            0
        }
        Ok(StageOutcome::AwaitingFirstBoot { version }) => {
            land_staged_extensions(&staged_extensions);
            println!("{}", staging::awaiting_first_boot_line(&version));
            0
        }
        Err(message) => {
            drop_staged_extensions(&staged_extensions);
            eprintln!("Error: {message}");
            eprintln!(
                "{}",
                stage_failure_line(all_targets, staged_extensions.len())
            );
            eprintln!(
                "{}",
                crate::core::self_update::windows_manual_update_instructions(
                    &plan.version,
                    &seam.exe_path
                )
            );
            1
        }
    }
}

/// V18-12 B2: only advertise resume when the error did not discard the
/// download (integrity failures delete it and say so).
pub(crate) fn partial_resume_hint(error: &str, kept: bool) -> Option<&'static str> {
    if !kept || error.contains("Integrity check failed") || error.contains("discarded") {
        None
    } else {
        Some("Partial downloads are kept; re-running resumes where possible.")
    }
}

/// V18-12 FR-C: success line shared by the CLI and tests.
pub(crate) fn success_line(target: &str) -> String {
    format!("Updated {}", version_transition(VERSION, target))
}

/// V18-12 FR-C R2: an `--all` failure must not claim extension work was
/// untouched; a self-only failure states that nothing changed.
pub(crate) fn failure_line(all_targets: bool) -> String {
    if all_targets {
        format!(
            "Nothing changed for {APP_NAME} — {APP_NAME} {VERSION} is still installed. \
             Extension updates above (if any) remain applied."
        )
    } else {
        format!("Nothing changed — {APP_NAME} {VERSION} is still installed.")
    }
}

/// The terminal width for the update-note render (`process.stdout.columns
/// ?? 80`, package-manager-cli.ts:456).
fn stdout_columns() -> usize {
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            let mut size: libc::winsize = unsafe { std::mem::zeroed() };
            if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0
                && size.ws_col > 0
            {
                return usize::from(size.ws_col);
            }
        }
    }
    80
}

/// `printSelfUpdateNote` (package-manager-cli.ts:447-465): Markdown
/// rendered at the terminal width; parse/render failures fall back to the
/// raw note. Headless stdout is plain text (identity theme; upstream chalk
/// styling is TTY-only).
pub fn print_self_update_note(note: &str) {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return;
    }
    println!();
    println!("Update note");
    let width = stdout_columns().max(20);
    let markdown = Markdown::new(
        trimmed,
        0,
        0,
        Arc::new(MarkdownTheme::identity()),
        None,
        None,
    );
    let rendered = markdown.render(width);
    if rendered.is_empty() {
        println!("{trimmed}");
    } else {
        for line in &rendered {
            println!("{}", line.trim_end());
        }
    }
    println!();
}

/// Rpi-specific (extension-distribution design §7.2 step 5): interactive
/// confirmation for a native (L0) extension install/update. The default
/// answer is no — only an explicit `y`/`yes` confirms (same convention as
/// the self-uninstall data-dir prompt).
fn confirm_native_extension_install(info: &ExtensionInstallInfo) -> bool {
    use std::io::Write;
    print!("Install {} {}? [y/N] ", info.name, info.version);
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        Err(_) => false,
    }
}

/// Rpi-specific: the install-confirmation callback for package commands.
/// `--yes` auto-confirms (scripts); an interactive terminal prompts; a
/// non-interactive run without `--yes` gets `None`, which refuses native
/// extension installs (design §7.2 step 5).
fn build_install_confirm(yes: bool) -> Option<InstallConfirmCallback> {
    use std::io::IsTerminal;
    if yes {
        Some(Box::new(|_| true))
    } else if std::io::stdin().is_terminal() {
        Some(Box::new(confirm_native_extension_install))
    } else {
        None
    }
}

/// `handlePackageCommand` for `rpi update` (package-manager-cli.ts:702-735
/// and the update branch at :818-879). Returns the process exit code.
/// `args[0]` must be `"update"`.
pub async fn run_update(args: &[String]) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let agent_dir = crate::config::get_agent_dir();
    run_update_in(args, &cwd, &agent_dir, None, None, None, None).await
}

/// V18-12 FR-D: plan table printed before any download/confirmation.
pub(crate) fn update_plan_output(plan: &UpdatePlan, channel: UpdateChannel) -> String {
    if plan.is_empty() {
        return String::new();
    }
    let channel_label = if channel == UpdateChannel::PreRelease {
        " (RC)"
    } else {
        ""
    };
    let mut output = format!("Extension updates{channel_label}:\n");
    for entry in plan
        .entries
        .iter()
        .filter(|entry| entry.action != UpdatePlanAction::UpToDate)
    {
        output.push_str(&entry.plan_line());
        output.push('\n');
    }

    let up_to_date: Vec<&str> = plan
        .entries
        .iter()
        .filter(|entry| entry.action == UpdatePlanAction::UpToDate)
        .map(|entry| entry.source.as_str())
        .collect();
    if !up_to_date.is_empty() {
        let mut line = "  Up to date: ".to_string();
        let mut first_on_line = true;
        for source in up_to_date {
            let separator = if first_on_line { "" } else { ", " };
            if !first_on_line && line.len() + separator.len() + source.len() > 88 {
                output.push_str(&line);
                output.push('\n');
                line = "              ".to_string();
                first_on_line = true;
            }
            let separator = if first_on_line { "" } else { ", " };
            line.push_str(separator);
            line.push_str(source);
            first_on_line = false;
        }
        output.push_str(&line);
        output.push('\n');
    }
    output
}

fn print_update_plan(plan: &UpdatePlan, channel: UpdateChannel) {
    print!("{}", update_plan_output(plan, channel));
    for entry in &plan.entries {
        if let Some(warning) = entry.downgrade_warning() {
            eprintln!("{warning}");
        }
    }
}

/// V18-12 FR-D: closing counts (R3.10.9). `staged` is the Windows `--all`
/// landing, where the extensions wait in staging for the startup
/// transaction and the line must not claim they were updated (V19-09).
pub(crate) fn update_summary_output(summary: &UpdateApplySummary, staged: bool) -> String {
    let noun = if summary.updated == 1 {
        "extension"
    } else {
        "extensions"
    };
    let verb = if staged { "Staged" } else { "Updated" };
    let mut line = format!("{verb} {} {noun}", summary.updated);
    if staged {
        line.push_str(" for the next start");
    }
    if summary.up_to_date > 0 {
        line.push_str(&format!(" · {} already up to date", summary.up_to_date));
    }
    if summary.skipped > 0 {
        line.push_str(&format!(" · {} skipped", summary.skipped));
    }
    if summary.failed > 0 {
        line.push_str(&format!(" · {} failed", summary.failed));
    }
    line.push('\n');
    if summary.updated > 0 {
        let update_noun = if summary.updated == 1 {
            "update"
        } else {
            "updates"
        };
        if staged {
            line.push_str(&format!(
                "They take effect together with the {APP_NAME} {update_noun} at the next start.\n"
            ));
        } else {
            line.push_str(&format!("Restart {APP_NAME} to load the {update_noun}.\n"));
        }
    }
    line
}

/// The line `update --extensions` prints when there is nothing to plan
/// (offline mode, or neither a `packages` entry in the settings nor an
/// installed registry/GitHub extension). The exit is never silent: an empty
/// agent directory used to return to the prompt without a byte, which reads
/// as a crash. The online branch names the extensions root that was scanned,
/// so a `HOME` / `RPI_CODING_AGENT_DIR` / `--agent-dir` mismatch is visible
/// at once.
pub(crate) fn empty_plan_output(offline: bool, agent_dir: &Path) -> String {
    if offline {
        "No extensions updated (offline mode).\n".to_owned()
    } else {
        format!(
            "No extensions to update: the settings list no packages and no registry or GitHub \
             extension is installed under {}.\n",
            agent_dir.join("extensions").display()
        )
    }
}

fn print_update_summary(summary: &UpdateApplySummary, staged: bool) {
    print!("{}", update_summary_output(summary, staged));
}

/// The load preflight a package command runs before an extension lands
/// (tests inject one so no process is spawned; production takes the platform
/// default — a child `rpi --verify-extension` on Windows, which inside a
/// lib test would be the test harness, KI-22).
pub type ExtensionPreflight = Option<crate::core::windows_update::preflight::Preflight>;

/// [`run_update`] against explicit directories with injectable command
/// runner, release transport, binary self-update seam and extension load
/// preflight (tests inject fakes so no real `~/.rpi`, process, network, or
/// running executable is touched).
pub async fn run_update_in(
    args: &[String],
    cwd: &Path,
    agent_dir: &Path,
    runner: Option<Arc<dyn PackageCommandRunner>>,
    transport: Option<Arc<dyn LatestVersionTransport>>,
    binary_seam: Option<BinarySelfUpdateSeam>,
    preflight: ExtensionPreflight,
) -> i32 {
    let parsed = parse_update_args(args);
    if parsed.help {
        print!("{}", update_help());
        return 0;
    }
    if let Some(option) = &parsed.invalid_option {
        eprintln!("Unknown option {option} for \"update\".");
        eprintln!("Use \"{APP_NAME} --help\" or \"{UPDATE_USAGE}\".");
        return 1;
    }
    if let Some(option) = &parsed.missing_option_value {
        eprintln!("Missing value for {option}.");
        eprintln!("Usage: {UPDATE_USAGE}");
        return 1;
    }
    if let Some(version) = &parsed.invalid_version {
        eprintln!(
            "Invalid version \"{version}\" for --version; expected a full semver version such as 0.1.8 or 0.1.8-rc.3."
        );
        eprintln!("Usage: {UPDATE_USAGE}");
        return 1;
    }
    if let Some(argument) = &parsed.invalid_argument {
        eprintln!("Unexpected argument {argument}.");
        eprintln!("Usage: {UPDATE_USAGE}");
        return 1;
    }
    if let Some(conflict) = &parsed.conflicting_options {
        eprintln!("{conflict}");
        eprintln!("Usage: {UPDATE_USAGE}");
        return 1;
    }
    if parsed.cleanup {
        return run_update_cleanup();
    }
    let Some(target) = parsed.target else {
        return 1;
    };
    if target == UpdateTarget::Models {
        return match refresh_model_catalogs().await {
            Ok(()) => {
                println!("Model catalogs refreshed");
                0
            }
            Err(message) => {
                eprintln!("Error: {message}");
                1
            }
        };
    }

    // `createCommandSettingsManager` with `useSavedProjectTrustOnly: true`
    // (package-manager-cli.ts:555-569, 740-746): no prompt, no extension
    // event — the override, else the stored trust.json decision.
    let mut settings_manager = SettingsManager::create(
        cwd,
        Some(agent_dir),
        SettingsManagerCreateOptions {
            project_trusted: false,
        },
    );
    let trust_store = ProjectTrustStore::new(agent_dir);
    let saved_project_trusted = match trust_store.get(cwd) {
        Ok(decision) => decision == Some(true),
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    };
    settings_manager.set_project_trusted(
        parsed
            .project_trust_override
            .unwrap_or(saved_project_trusted),
    );

    // `reportSettingsErrors` (package-manager-cli.ts:69-77, 753).
    for error in settings_manager.drain_errors() {
        eprintln!(
            "Warning (package command, {} settings): {}",
            error.scope.as_str(),
            error.error
        );
    }
    // T14-W6a (ADR-0002 §8): resolve the version-check endpoint before the
    // settings manager moves into the package manager below.
    let version_check_endpoint =
        version_check_endpoint(settings_manager.get_version_check_url().as_deref());
    // V14-19: the `--rc` channel selection (rpi-specific), shared by the
    // self and extensions branches; `--models` has no channels (it refreshes
    // as usual, R6.5.4).
    let update_channel = if parsed.rc {
        UpdateChannel::PreRelease
    } else {
        UpdateChannel::Stable
    };

    let runner = runner.unwrap_or_else(|| Arc::new(SystemPackageCommandRunner));
    let transport = transport.unwrap_or_else(|| Arc::new(ReqwestLatestVersionTransport));
    #[cfg(test)]
    let progress: Arc<dyn crate::core::download::DownloadObserver> =
        Arc::new(crate::core::download::NoopDownloadObserver);
    #[cfg(not(test))]
    let progress: Arc<dyn crate::core::download::DownloadObserver> =
        Arc::new(crate::cli::progress::ProgressRenderer::new());

    let mut staged_extensions: Vec<crate::core::windows_update::records::StagedExtension> =
        Vec::new();
    if matches!(target, UpdateTarget::All | UpdateTarget::Extensions { .. }) {
        let update_source = match &target {
            UpdateTarget::Extensions { source } => source.clone(),
            _ => None,
        };
        let mut manager = DefaultPackageManager::with_options(
            crate::core::package_manager::PackageManagerOptions {
                cwd: cwd.to_path_buf(),
                agent_dir: agent_dir.to_path_buf(),
                settings_manager,
                runner: Some(runner.clone()),
                offline: None,
                registry: None,
                builtin_extensions: Vec::new(),
            },
        );
        let update_results = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reported_results = Arc::clone(&update_results);
        manager.set_progress_callback(Some(Box::new(move |event| {
            if event.kind == crate::core::package_manager::ProgressKind::Start
                && let Some(message) = &event.message
            {
                println!("{message}");
            }
            if event.kind == crate::core::package_manager::ProgressKind::Progress
                && let Some(message) = &event.message
            {
                println!("{message}");
            }
            if event.kind == crate::core::package_manager::ProgressKind::Result
                && let Some(message) = &event.message
            {
                reported_results
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(message.clone());
            }
            // Rpi-specific: a multi-extension batch continues past a
            // failing source (per-extension errors surface here, not
            // only as the run's final error line).
            if event.kind == crate::core::package_manager::ProgressKind::Error
                && let Some(message) = &event.message
            {
                eprintln!("Error: {message}");
            }
        })));
        manager.set_install_confirm_callback(build_install_confirm(parsed.yes));
        manager.set_download_observer(Some(progress.clone()));
        if let Some(preflight) = preflight {
            manager.set_extension_preflight(preflight);
        }
        // V19-09 (ADR-0050): on Windows an extension lands as a new
        // generation; with `--all` it waits in staging for the startup
        // transaction together with the executable.
        let generational = binary_seam
            .as_ref()
            .map(|seam| seam.stage_for_next_start.unwrap_or(cfg!(windows)))
            .unwrap_or(cfg!(windows));
        if generational {
            manager.set_extension_activation(if target == UpdateTarget::All {
                crate::core::windows_update::generations::ExtensionActivation::Stage
            } else {
                crate::core::windows_update::generations::ExtensionActivation::Generational
            });
        }
        if let (Some(version), Some(extension_source)) = (&parsed.version, &update_source)
            && let Some(error) = DefaultPackageManager::exact_version_source_error(extension_source)
        {
            let _ = version;
            eprintln!("Error: {error}");
            return 1;
        }
        let plan = match manager.plan_updates(
            update_source.as_deref(),
            update_channel,
            parsed.version.as_deref(),
        ) {
            Ok(plan) => plan,
            Err(message) => {
                eprintln!("Error: {message}");
                return 1;
            }
        };
        if plan.is_empty() {
            print!(
                "{}",
                empty_plan_output(
                    crate::core::package_manager::is_offline_mode_enabled(),
                    agent_dir,
                )
            );
            return 0;
        }
        print_update_plan(&plan, update_channel);
        let (summary, error) = manager.apply_update_plan(&plan);
        for result in update_results
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
        {
            println!("  {result}");
        }
        let staged = manager.extension_activation()
            == crate::core::windows_update::generations::ExtensionActivation::Stage;
        print_update_summary(&summary, staged);
        if let Some(message) = error {
            // A partial batch: the extensions that did stage apply right
            // now (as on Unix, where successful extension updates stay
            // applied); the executable is not staged on top of it.
            if manager.extension_activation()
                == crate::core::windows_update::generations::ExtensionActivation::Stage
            {
                let staged = manager.take_staged_extensions();
                if !staged.is_empty() {
                    let exe = binary_seam
                        .as_ref()
                        .map(|seam| seam.exe_path.clone())
                        .or_else(|| std::env::current_exe().ok())
                        .unwrap_or_else(|| PathBuf::from(format!("{APP_NAME}.exe")));
                    let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
                        &exe,
                        agent_dir,
                        std::env::current_dir().ok().as_deref(),
                    );
                    land_staged_extensions_now(&paths, &staged);
                }
            }
            eprintln!("Error: {message}");
            return 1;
        }
        staged_extensions = manager.take_staged_extensions();
    }

    if matches!(target, UpdateTarget::All | UpdateTarget::Self_) {
        // The extension batch staged for this `--all` (Windows landing).
        // Whenever the executable cannot be staged as part of the batch,
        // the extensions are applied right away — the outcome of
        // `update --extensions` — instead of being dropped in silence. The
        // paths are those of this run's agent directory (the extensions
        // were staged there), not of the global configuration.
        let stage_paths = |seam: Option<&BinarySelfUpdateSeam>| {
            let exe = seam
                .map(|seam| seam.exe_path.clone())
                .or_else(|| std::env::current_exe().ok())
                .unwrap_or_else(|| PathBuf::from(format!("{APP_NAME}.exe")));
            crate::core::windows_update::layout::UpdatePaths::for_exe(
                &exe,
                agent_dir,
                std::env::current_dir().ok().as_deref(),
            )
        };
        let land_or_exit =
            |staged_extensions: &mut Vec<crate::core::windows_update::records::StagedExtension>,
             message: String|
             -> i32 {
                if !staged_extensions.is_empty() {
                    let paths = stage_paths(binary_seam.as_ref());
                    land_staged_extensions_now(&paths, staged_extensions);
                    staged_extensions.clear();
                }
                eprintln!("Error: {message}");
                1
            };
        // V18-12 FR-G: a pinned version bypasses the version endpoint
        // entirely (endpoint `off`/offline detection still applies to the
        // network download itself).
        let plan = if let Some(version) = &parsed.version {
            if crate::core::package_manager::is_offline_mode_enabled() {
                return land_or_exit(
                    &mut staged_extensions,
                    format!(
                        "Cannot update in offline mode (RPI_OFFLINE is set). Unset it to install \
                         {APP_NAME} {version}."
                    ),
                );
            }
            SelfUpdatePlan {
                package_name: PACKAGE_NAME.to_string(),
                version: version.clone(),
                should_run: true,
                note: None,
            }
        } else {
            if crate::core::package_manager::is_offline_mode_enabled() {
                return land_or_exit(
                    &mut staged_extensions,
                    format!(
                        "Cannot check for updates in offline mode (RPI_OFFLINE is set). Use \
                         `{APP_NAME} update --version <ver>` to install a known version, or unset \
                         RPI_OFFLINE."
                    ),
                );
            }
            if version_check_endpoint.is_none() {
                return land_or_exit(
                    &mut staged_extensions,
                    format!(
                        "The version check endpoint is disabled (versionCheckUrl/RPI_VERSION_CHECK_URL=off), \
                         so the latest version cannot be determined. Use `{APP_NAME} update --version <ver>` \
                         to install a specific version."
                    ),
                );
            }
            match get_self_update_plan(
                parsed.force,
                transport.as_ref(),
                version_check_endpoint.as_deref(),
                update_channel,
            )
            .await
            {
                Ok(plan) => plan,
                Err(message) => return land_or_exit(&mut staged_extensions, message),
            }
        };
        if !plan.should_run {
            if !staged_extensions.is_empty() {
                // Nothing to stage for the executable: the extensions of
                // the batch apply now, like `update --extensions`.
                let paths = stage_paths(binary_seam.as_ref());
                land_staged_extensions_now(&paths, &staged_extensions);
                staged_extensions.clear();
            }
            if parsed.show_extensions_skipped_note {
                println!("plugins skipped (use --all)");
            }
            return 0;
        }
        // T18 (ADR-0011 §4/§7, D-054): a binary install self-updates for
        // real — the upstream "print the releases page + exit 1" outcome is
        // gone. The install method is always Binary (D-055): rpi is
        // distributed only as a GitHub Releases binary, so there is no
        // package-manager branch and no Windows npm/pnpm gate.
        // V19-09 (ADR-0050): Windows stages the executable for the next
        // start instead of replacing it in place.
        let stage = binary_seam
            .as_ref()
            .is_some_and(|seam| seam.stage_for_next_start.unwrap_or(cfg!(windows)))
            || (binary_seam.is_none() && cfg!(windows));
        if stage {
            return run_binary_stage_branch(StageBranch {
                plan: &plan,
                seam: binary_seam,
                observer: progress.as_ref(),
                extensions: staged_extensions,
                // The channel of a pinned target follows the version
                // (R7.2.2: the pending records the channel `--rc` or
                // `--version` selected): a pre-release pin is staged on the
                // pre-release channel without `--rc`, which the parser does
                // not allow next to `--version` (round-5 review).
                channel: if parsed.rc
                    || parsed
                        .version
                        .as_deref()
                        .is_some_and(crate::core::version_check::is_prerelease_version)
                {
                    UpdateChannel::PreRelease
                } else {
                    UpdateChannel::Stable
                },
                force: parsed.force,
                pinned: parsed.version.is_some(),
                all_targets: target == UpdateTarget::All,
                extensions_skipped: parsed.show_extensions_skipped_note,
            })
            .await;
        }
        return run_binary_self_update_branch(
            &plan,
            binary_seam,
            progress.as_ref(),
            target == UpdateTarget::All,
            parsed.show_extensions_skipped_note,
        )
        .await;
    }
    0
}

/// rpi-owned (V19-09): apply the extension updates a Windows `--all` batch
/// staged right away, as generations with flipped pointers. Returns the
/// number of failures. Used whenever the batch cannot be staged as a whole.
fn land_staged_extensions_now(
    paths: &crate::core::windows_update::layout::UpdatePaths,
    extensions: &[crate::core::windows_update::records::StagedExtension],
) -> usize {
    use crate::core::windows_update::fs::RealFs;
    use crate::core::windows_update::generations::land_staged_extensions;
    if extensions.is_empty() {
        return 0;
    }
    let probe = crate::core::windows_update::boot::SystemProcessProbe::new();
    let (placed, failed) = land_staged_extensions(&RealFs, &paths.pins_dir(), &probe, extensions);
    for name in &placed {
        println!("Extension update applied now: {name}");
    }
    for (name, error) in &failed {
        eprintln!("Warning: the {name} update could not be applied: {error}");
    }
    if !placed.is_empty() {
        println!("The extension updates take effect the next time rpi starts.");
    }
    failed.len()
}

/// rpi-owned (V19-09): the failure line of a Windows staging branch whose
/// extension batch could not be kept — the staged extension updates were
/// dropped with the executable, unlike the Unix branch where extension
/// updates that succeeded stay applied.
fn stage_failure_line(all_targets: bool, dropped_extensions: usize) -> String {
    if dropped_extensions == 0 {
        return failure_line(all_targets);
    }
    let (noun, was) = if dropped_extensions == 1 {
        ("update", "was")
    } else {
        ("updates", "were")
    };
    format!(
        "Nothing changed for {APP_NAME} — {APP_NAME} {VERSION} is still installed. The \
         {dropped_extensions} extension {noun} staged with it {was} dropped; run \
         \"{APP_NAME} update --extensions\" to apply them."
    )
}

/// `rpi update --cleanup` (V19-09, R7.6.1): Windows retries the old-version
/// cleanup and exits 1 while something remains; elsewhere it is a no-op.
fn run_update_cleanup() -> i32 {
    #[cfg(windows)]
    {
        crate::core::windows_update::startup::run_cleanup_command()
    }
    #[cfg(not(windows))]
    {
        println!("Nothing to clean up (the startup cleanup only runs on Windows).");
        0
    }
}

// ---------------------------------------------------------------------------
// self-uninstall (T18, ADR-0011 §5) — rpi-specific; no upstream counterpart.
// `uninstall` stays the extension-remove alias (parse_package_command
// below); `self-uninstall` is the binary lifecycle command.
// ---------------------------------------------------------------------------

/// Usage line for the rpi-specific `self-uninstall` command (ADR-0011 §5).
pub const SELF_UNINSTALL_USAGE: &str = "rpi self-uninstall [--purge]";

/// Parsed `self-uninstall` command.
#[derive(Debug, Default)]
pub struct ParsedSelfUninstall {
    pub help: bool,
    /// `--purge` — also delete the `~/.rpi` data root (default: keep).
    pub purge: bool,
    pub invalid_option: Option<String>,
}

/// Parse `self-uninstall` args; `args[0]` must be `"self-uninstall"`.
pub fn parse_self_uninstall_args(args: &[String]) -> ParsedSelfUninstall {
    let mut parsed = ParsedSelfUninstall::default();
    for arg in &args[1..] {
        if arg == "-h" || arg == "--help" {
            parsed.help = true;
        } else if arg == "--purge" {
            parsed.purge = true;
        } else {
            parsed.invalid_option.get_or_insert_with(|| arg.clone());
        }
    }
    parsed
}

/// Help text for `self-uninstall`, plain text (headless stdout).
pub fn self_uninstall_help() -> String {
    format!(
        r#"Usage:
  {SELF_UNINSTALL_USAGE}

Uninstall this {APP_NAME} binary installation: remove the executable and the
install manifest, and report leftover data.

Options:
  --purge    Also delete the rpi data directory (~/.rpi: sessions, auth,
             extensions). Without --purge the data is kept; an interactive
             run asks first (default: keep), a non-interactive run always
             keeps.

An installer-written PATH block in the detected shell profile (the marked
`# rpi` line on Unix) is removed when possible, including symlinked profiles
and symlinked install directories matched through the manifest's logical
`installPath`. Manual PATH lines without the marker are left alone. On
Windows, remove the user PATH entry manually if the installer added it.
"#
    )
}

/// Interactive confirmation for deleting the data root (ADR-0011 §5): the
/// default answer is keep — only an explicit `y`/`yes` deletes.
fn confirm_delete_data_dir(data_dir: &Path) -> bool {
    use std::io::Write;
    print!(
        "Delete {} and all {APP_NAME} data (sessions, auth, extensions)? [y/N] ",
        data_dir.display(),
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        Err(_) => false,
    }
}

/// `rpi self-uninstall [--purge]` (ADR-0011 §5). Returns the exit code.
pub fn run_self_uninstall(args: &[String]) -> i32 {
    let parsed = parse_self_uninstall_args(args);
    if parsed.help {
        print!("{}", self_uninstall_help());
        return 0;
    }
    if let Some(option) = &parsed.invalid_option {
        eprintln!("Unknown option {option} for \"self-uninstall\".");
        eprintln!("Usage: {SELF_UNINSTALL_USAGE}");
        return 1;
    }
    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("Error: could not locate the {APP_NAME} executable: {error}");
            return 1;
        }
    };
    let data_dir = crate::config::get_uninstall_data_dir();
    // Non-interactive stdin never asks and keeps the data (ADR-0011 §5).
    use std::io::IsTerminal;
    let confirm: Option<&dyn Fn(&Path) -> bool> = if std::io::stdin().is_terminal() {
        Some(&confirm_delete_data_dir)
    } else {
        None
    };
    crate::core::self_update::run_self_uninstall_in(
        &crate::core::self_update::SelfUninstallRequest {
            exe_path: &exe_path,
            data_dir: &data_dir,
            purge: parsed.purge,
            confirm_delete_data: confirm,
            cleanup_path: true,
        },
    )
}

// ---------------------------------------------------------------------------
// install / remove (uninstall) / list (package-manager-cli.ts:79-187,
// 189-316 non-update branches, 676-816)
// ---------------------------------------------------------------------------

/// `getPackageCommandUsage("install")` (package-manager-cli.ts:81-82);
/// `--yes` is rpi-specific (extension-distribution design §7.2 step 5).
pub const INSTALL_USAGE: &str = "rpi install <source> [-l] [--rc] [--yes] [--approve|--no-approve]";
/// `getPackageCommandUsage("remove")` (package-manager-cli.ts:83-84).
pub const REMOVE_USAGE: &str = "rpi remove <source> [-l] [--approve|--no-approve]";
/// `getPackageCommandUsage("list")` (package-manager-cli.ts:87-88).
pub const LIST_USAGE: &str = "rpi list [--approve|--no-approve]";

/// `PackageCommand` minus `update` (package-manager-cli.ts:33); the
/// `uninstall` alias normalizes to [`PackageCommandKind::Remove`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageCommandKind {
    Install,
    Remove,
    List,
}

impl PackageCommandKind {
    /// The name used in diagnostics (upstream reports `uninstall` as
    /// `"remove"`, package-manager-cli.ts:192-193).
    pub fn as_str(self) -> &'static str {
        match self {
            PackageCommandKind::Install => "install",
            PackageCommandKind::Remove => "remove",
            PackageCommandKind::List => "list",
        }
    }

    pub fn usage(self) -> &'static str {
        match self {
            PackageCommandKind::Install => INSTALL_USAGE,
            PackageCommandKind::Remove => REMOVE_USAGE,
            PackageCommandKind::List => LIST_USAGE,
        }
    }
}

/// `PackageCommandOptions` for install/remove/list
/// (package-manager-cli.ts:54-67, non-update fields).
#[derive(Debug)]
pub struct ParsedPackageCommand {
    pub command: PackageCommandKind,
    pub source: Option<String>,
    pub local: bool,
    pub project_trust_override: Option<bool>,
    /// `--yes` — rpi-specific (install only): skip the native-extension
    /// confirmation prompt.
    pub yes: bool,
    /// `--rc` — rpi-specific (install only, added by V14-19): resolve registry
    /// sources on the pre-release channel (same semantics as
    /// `rpi update --extensions --rc`).
    pub rc: bool,
    pub help: bool,
    pub invalid_option: Option<String>,
    pub invalid_argument: Option<String>,
    pub missing_option_value: Option<String>,
    pub conflicting_options: Option<String>,
}

/// `parsePackageCommand` (package-manager-cli.ts:189-387) for
/// install/remove/uninstall/list. Returns `None` when `args[0]` is not one
/// of those commands. Update-only flags are `invalidOption` here.
pub fn parse_package_command(args: &[String]) -> Option<ParsedPackageCommand> {
    let raw_command = args.first()?;
    let command = match raw_command.as_str() {
        "install" => PackageCommandKind::Install,
        "remove" | "uninstall" => PackageCommandKind::Remove,
        "list" => PackageCommandKind::List,
        _ => return None,
    };
    let rest = &args[1..];

    let mut local = false;
    let mut project_trust_override: Option<bool> = None;
    let mut source: Option<String> = None;
    let mut parsed = ParsedPackageCommand {
        command,
        source: None,
        local: false,
        project_trust_override: None,
        yes: false,
        rc: false,
        help: false,
        invalid_option: None,
        invalid_argument: None,
        missing_option_value: None,
        conflicting_options: None,
    };

    let mut index = 0;
    while index < rest.len() {
        let arg = &rest[index];
        if arg == "-h" || arg == "--help" {
            parsed.help = true;
        } else if arg == "-l" || arg == "--local" {
            // Valid for install/remove only (package-manager-cli.ts:223-230).
            if command != PackageCommandKind::List {
                local = true;
            } else {
                parsed.invalid_option.get_or_insert_with(|| arg.clone());
            }
        } else if arg == "--yes" {
            // Rpi-specific, valid for install only (the L0 confirmation
            // gate; extension-distribution design §7.2 step 5).
            if command == PackageCommandKind::Install {
                parsed.yes = true;
            } else {
                parsed.invalid_option.get_or_insert_with(|| arg.clone());
            }
        } else if arg == "--rc" {
            // Rpi-specific (added by V14-19, install only): pre-release channel
            // for registry sources — the same selector `rpi update --rc`
            // uses. Invalid for remove/list like every install-only flag.
            if command == PackageCommandKind::Install {
                parsed.rc = true;
            } else {
                parsed.invalid_option.get_or_insert_with(|| arg.clone());
            }
        } else if arg == "--self"
            || arg == "--extensions"
            || arg == "--models"
            || arg == "--all"
            || arg == "--force"
        {
            // Update-only flags (package-manager-cli.ts:232-285).
            parsed.invalid_option.get_or_insert_with(|| arg.clone());
        } else if arg == "--approve" || arg == "-a" {
            project_trust_override = Some(true);
        } else if arg == "--no-approve" || arg == "-na" {
            project_trust_override = Some(false);
        } else if arg == "--extension" {
            // Update-only; upstream does NOT consume a following value
            // (package-manager-cli.ts:287-289).
            parsed.invalid_option.get_or_insert_with(|| arg.clone());
        } else if arg.starts_with('-') {
            parsed.invalid_option.get_or_insert_with(|| arg.clone());
        } else if source.is_none() {
            source = Some(arg.clone());
        } else {
            parsed.invalid_argument.get_or_insert_with(|| arg.clone());
        }
        index += 1;
    }

    parsed.source = source;
    parsed.local = local;
    parsed.project_trust_override = project_trust_override;
    Some(parsed)
}

/// `printPackageCommandHelp` for install/remove/list
/// (package-manager-cli.ts:109-187), plain text.
pub fn package_command_help(command: PackageCommandKind) -> String {
    let config_dir = crate::config::CONFIG_DIR_NAME;
    match command {
        PackageCommandKind::Install => format!(
            r#"Usage:
  {INSTALL_USAGE}

Install a package and add it to settings.

Sources:
  <name>[@<range>]        rpi registry extension (range: *, 1.2.3, ^1.2, ~1.2)
  github:<owner>/<repo>[@<tag>]
                          GitHub Release artifact directly (tag: v1.2.3);
                          integrity is checked against the release's own
                          .sha256 sidecar, not the registry index
  npm:<spec> / git:<url> / https://... / ssh://... / ./local/path
                          upstream package sources

Options:
  -l, --local       Install project-locally ({config_dir}/settings.json)
  --rc              Resolve registry sources on the pre-release channel
                    (rpi-specific; same selector as `rpi update --rc`)
  --yes             Skip the native (L0) extension confirmation prompt
  -a, --approve     Trust project-local files for this command
  -na, --no-approve Ignore project-local files for this command

Examples:
  {APP_NAME} install subagents
  {APP_NAME} install subagents@^0.2
  {APP_NAME} install rpi-ask-user-question --rc
  {APP_NAME} install github:revpidev/rpi-subagents
  {APP_NAME} install npm:@foo/bar
  {APP_NAME} install git:github.com/user/repo
  {APP_NAME} install git:git@github.com:user/repo
  {APP_NAME} install https://github.com/user/repo
  {APP_NAME} install ssh://git@github.com/user/repo
  {APP_NAME} install ./local/path
"#
        ),
        PackageCommandKind::Remove => format!(
            r#"Usage:
  {REMOVE_USAGE}

Remove an installed extension and its settings entry.
Installed files are deleted; local path sources are only removed from settings.
Alias: {APP_NAME} uninstall <source> [-l]

Options:
  -l, --local       Use project scope ({config_dir}/settings.json)
  -a, --approve     Trust project-local files for this command
  -na, --no-approve Ignore project-local files for this command

Examples:
  {APP_NAME} remove rpi-todo
  {APP_NAME} uninstall rpi-subagents
  {APP_NAME} remove rpi-todo --local

To uninstall the rpi binary instead:
  {APP_NAME} self-uninstall [--purge]
"#
        ),
        PackageCommandKind::List => format!(
            r#"Usage:
  {LIST_USAGE}

List installed extensions from user and project scopes.

Options:
  -a, --approve      Trust project-local files for this command
  -na, --no-approve  Ignore project-local files for this command
"#
        ),
    }
}

/// The `list` branch output (package-manager-cli.ts:782-815): User/Project
/// groups, `(filtered)` markers and installed paths; a blank line
/// separates the groups.
pub fn format_package_list(packages: &[ConfiguredPackage]) -> String {
    if packages.is_empty() {
        return "No packages installed.\n".to_string();
    }
    let format_package = |pkg: &ConfiguredPackage| {
        let mut out = String::new();
        if pkg.filtered {
            out.push_str(&format!("  {} (filtered)\n", pkg.source));
        } else if pkg.untracked {
            // Rpi-specific (loader parity): installed without a settings
            // entry; `rpi install <source>` tracks it.
            out.push_str(&format!("  {} (untracked)\n", pkg.source));
        } else {
            out.push_str(&format!("  {}\n", pkg.source));
        }
        if let Some(path) = &pkg.installed_path {
            out.push_str(&format!("    {}\n", path.display()));
        }
        out
    };
    let user: Vec<&ConfiguredPackage> = packages
        .iter()
        .filter(|pkg| pkg.scope == SourceScope::User)
        .collect();
    let project: Vec<&ConfiguredPackage> = packages
        .iter()
        .filter(|pkg| pkg.scope == SourceScope::Project)
        .collect();
    let mut out = String::new();
    if !user.is_empty() {
        out.push_str("User packages:\n");
        for pkg in &user {
            out.push_str(&format_package(pkg));
        }
    }
    if !project.is_empty() {
        if !user.is_empty() {
            out.push('\n');
        }
        out.push_str("Project packages:\n");
        for pkg in &project {
            out.push_str(&format_package(pkg));
        }
    }
    out
}

/// Execute one parsed install/remove/list command against an already
/// trust-resolved manager (the testable core of [`run_package_command`]).
/// Returns the process exit code.
fn execute_package_command(
    parsed: &ParsedPackageCommand,
    manager: &mut DefaultPackageManager,
) -> i32 {
    match parsed.command {
        PackageCommandKind::Install => {
            let Some(source) = &parsed.source else {
                eprintln!("Missing {} source.", parsed.command.as_str());
                eprintln!("Usage: {}", parsed.command.usage());
                return 1;
            };
            match manager.install_and_persist_with_channel(
                source,
                parsed.local,
                if parsed.rc {
                    UpdateChannel::PreRelease
                } else {
                    UpdateChannel::Stable
                },
            ) {
                Ok(()) => {
                    println!("Installed {source}");
                    0
                }
                Err(message) => {
                    eprintln!("Error: {message}");
                    1
                }
            }
        }
        PackageCommandKind::Remove => {
            let Some(source) = &parsed.source else {
                eprintln!("Missing {} source.", parsed.command.as_str());
                eprintln!("Usage: {}", parsed.command.usage());
                return 1;
            };
            match manager.remove_and_persist(source, parsed.local) {
                Ok(true) => {
                    println!("Removed {source}");
                    0
                }
                Ok(false) => {
                    eprintln!("No matching package found for {source}");
                    1
                }
                Err(message) => {
                    eprintln!("Error: {message}");
                    1
                }
            }
        }
        PackageCommandKind::List => {
            print!(
                "{}",
                format_package_list(&manager.list_configured_packages())
            );
            0
        }
    }
}

/// `handlePackageCommand` for install/remove/uninstall/list
/// (package-manager-cli.ts:676-816 minus the update branch).
/// `args[0]` must be one of those commands. Returns the exit code.
pub fn run_package_command(args: &[String]) -> i32 {
    run_package_command_with(args, None)
}

/// [`run_package_command`] with an injectable command runner (tests).
pub fn run_package_command_with(
    args: &[String],
    runner: Option<Arc<dyn PackageCommandRunner>>,
) -> i32 {
    let Some(parsed) = parse_package_command(args) else {
        return 1;
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let agent_dir = crate::config::get_agent_dir();
    run_package_command_in(&parsed, &cwd, &agent_dir, runner, None)
}

/// [`run_package_command`] against explicit directories (tests inject a
/// temporary cwd/agent dir here so no real `~/.rpi` is touched).
pub fn run_package_command_in(
    parsed: &ParsedPackageCommand,
    cwd: &Path,
    agent_dir: &Path,
    runner: Option<Arc<dyn PackageCommandRunner>>,
    preflight: ExtensionPreflight,
) -> i32 {
    if parsed.help {
        print!("{}", package_command_help(parsed.command));
        return 0;
    }
    if let Some(option) = &parsed.invalid_option {
        eprintln!(
            "Unknown option {option} for \"{}\".",
            parsed.command.as_str()
        );
        eprintln!(
            "Use \"{APP_NAME} --help\" or \"{}\".",
            parsed.command.usage()
        );
        return 1;
    }
    if let Some(option) = &parsed.missing_option_value {
        eprintln!("Missing value for {option}.");
        eprintln!("Usage: {}", parsed.command.usage());
        return 1;
    }
    if let Some(argument) = &parsed.invalid_argument {
        eprintln!("Unexpected argument {argument}.");
        eprintln!("Usage: {}", parsed.command.usage());
        return 1;
    }
    if let Some(conflict) = &parsed.conflicting_options {
        eprintln!("{conflict}");
        eprintln!("Usage: {}", parsed.command.usage());
        return 1;
    }
    if parsed.command != PackageCommandKind::List && parsed.source.is_none() {
        eprintln!("Missing {} source.", parsed.command.as_str());
        eprintln!("Usage: {}", parsed.command.usage());
        return 1;
    }

    // `createCommandSettingsManager` (package-manager-cli.ts:555-601),
    // headless: no trust extensions and no UI prompt, so trust comes from
    // the override, trust.json, or `defaultProjectTrust` (ask → false).
    let mut settings_manager = SettingsManager::create(
        cwd,
        Some(agent_dir),
        SettingsManagerCreateOptions {
            project_trusted: false,
        },
    );
    let trust_store = ProjectTrustStore::new(agent_dir);
    let default_project_trust =
        default_project_trust_from_settings(settings_manager.get_default_project_trust());
    let project_trusted = match resolve_project_trusted(
        cwd,
        &trust_store,
        parsed.project_trust_override,
        default_project_trust,
        None,
        &mut ProjectTrustContext::headless(),
    ) {
        Ok(trusted) => trusted,
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    };
    settings_manager.set_project_trusted(project_trusted);

    // `writesProjectPackageConfig` (package-manager-cli.ts:739, 748-752).
    let writes_project_package_config = parsed.command != PackageCommandKind::List && parsed.local;
    if writes_project_package_config && !settings_manager.is_project_trusted() {
        eprintln!("Project is not trusted. Use --approve to modify local package config.");
        return 1;
    }

    // `reportSettingsErrors` (package-manager-cli.ts:69-77, 753).
    for error in settings_manager.drain_errors() {
        eprintln!(
            "Warning (package command, {} settings): {}",
            error.scope.as_str(),
            error.error
        );
    }

    let mut manager =
        DefaultPackageManager::with_options(crate::core::package_manager::PackageManagerOptions {
            cwd: cwd.to_path_buf(),
            agent_dir: agent_dir.to_path_buf(),
            settings_manager,
            runner,
            offline: None,
            registry: None,
            builtin_extensions: Vec::new(),
        });
    manager.set_progress_callback(Some(Box::new(|event| {
        // Upstream prints `start` messages dim to stdout
        // (package-manager-cli.ts:758-762).
        if event.kind == crate::core::package_manager::ProgressKind::Start
            && let Some(message) = &event.message
        {
            println!("{message}");
        }
    })));
    manager.set_install_confirm_callback(build_install_confirm(parsed.yes));
    if let Some(preflight) = preflight {
        manager.set_extension_preflight(preflight);
    }
    #[cfg(test)]
    let install_progress: Arc<dyn crate::core::download::DownloadObserver> =
        Arc::new(crate::core::download::NoopDownloadObserver);
    #[cfg(not(test))]
    let install_progress: Arc<dyn crate::core::download::DownloadObserver> =
        Arc::new(crate::cli::progress::ProgressRenderer::new());
    manager.set_download_observer(Some(install_progress));

    execute_package_command(parsed, &mut manager)
}

#[cfg(test)]
mod tests {
    //! Port of the update-command intent of
    //! `packages/coding-agent/test/package-manager.test.ts` arg validation.

    use super::*;

    #[test]
    fn usage_lines_start_with_app_name() {
        // T14 review N-1: the usage strings carry the literal `rpi`; bind
        // them to `APP_NAME` so a rename cannot leave the help text stale.
        for usage in [UPDATE_USAGE, INSTALL_USAGE, REMOVE_USAGE, LIST_USAGE] {
            assert!(
                usage.starts_with(&format!("{APP_NAME} ")),
                "usage line must start with {{APP_NAME}}: {usage}"
            );
        }
    }

    fn parse(input: &[&str]) -> ParsedUpdate {
        parse_update_args(&input.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn target(input: &[&str]) -> Option<UpdateTarget> {
        parse(input).target
    }

    #[test]
    fn update_models_target_parses() {
        assert_eq!(target(&["update", "--models"]), Some(UpdateTarget::Models));
    }

    #[test]
    fn update_models_rejects_combined_targets() {
        // `--all` conflicts are reported first (package-manager-cli.ts:
        // 321-327 run before the `--models` check at :329-336).
        let parsed = parse(&["update", "--models", "--all"]);
        assert_eq!(parsed.target, Some(UpdateTarget::Models));
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--all cannot be combined with --self, --extensions, --models, or --extension")
        );
        let parsed = parse(&["update", "--models", "--self"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--models cannot be combined with --self, --extensions, --all, or --extension")
        );
        let parsed = parse(&["update", "--models", "my-package"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--models cannot be combined with a positional source")
        );
        let parsed = parse(&["update", "--models", "--extension", "foo"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--models cannot be combined with --self, --extensions, --all, or --extension")
        );
    }

    #[test]
    fn update_defaults_to_self() {
        assert_eq!(target(&["update"]), Some(UpdateTarget::Self_));
        assert_eq!(target(&["update", "rpi"]), Some(UpdateTarget::Self_));
        assert_eq!(target(&["update", "self"]), Some(UpdateTarget::Self_));
    }

    #[test]
    fn update_flag_combinations() {
        assert_eq!(
            target(&["update", "--self", "--extensions"]),
            Some(UpdateTarget::All)
        );
        assert_eq!(target(&["update", "--all"]), Some(UpdateTarget::All));
        assert_eq!(
            target(&["update", "--extensions"]),
            Some(UpdateTarget::Extensions { source: None })
        );
        assert_eq!(
            target(&["update", "--extension", "npm:@foo/bar"]),
            Some(UpdateTarget::Extensions {
                source: Some("npm:@foo/bar".to_owned())
            })
        );
        assert_eq!(
            target(&["update", "my-package"]),
            Some(UpdateTarget::Extensions {
                source: Some("my-package".to_owned())
            })
        );
    }

    #[test]
    fn update_reports_invalid_options_and_arguments() {
        // `-l` is install/remove-only (package-manager-cli.ts:223-230).
        let parsed = parse(&["update", "-l"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("-l"));
        // Unknown flag.
        let parsed = parse(&["update", "--bogus"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--bogus"));
        // Second positional is an invalid argument.
        let parsed = parse(&["update", "a", "b"]);
        assert_eq!(parsed.invalid_argument.as_deref(), Some("b"));
        // --extension without a value.
        let parsed = parse(&["update", "--extension"]);
        assert_eq!(parsed.missing_option_value.as_deref(), Some("--extension"));
        let parsed = parse(&["update", "--extension", "--models"]);
        assert_eq!(parsed.missing_option_value.as_deref(), Some("--extension"));
    }

    #[test]
    fn update_accepts_help_and_trust_flags() {
        assert!(parse(&["update", "--help"]).help);
        assert!(parse(&["update", "-h"]).help);
        // --approve/--no-approve/--force are accepted on update.
        let parsed = parse(&["update", "--models", "--approve", "--force"]);
        assert_eq!(parsed.target, Some(UpdateTarget::Models));
        assert!(parsed.conflicting_options.is_none());
    }

    #[test]
    fn update_help_text_mentions_models() {
        let help = update_help();
        assert!(help.contains("--models                Refresh model catalogs only"));
        assert!(help.contains("rpi update --models       Refresh model catalogs only"));
    }

    // ---- V18-12 FR-G/FR-H: --version parsing and conflicts ----

    #[test]
    fn update_version_accepts_stable_rc_and_bare_v() {
        assert_eq!(
            parse(&["update", "--version", "0.1.8"]).version.as_deref(),
            Some("0.1.8")
        );
        assert_eq!(
            parse(&["update", "--version", "0.1.8-rc.3"])
                .version
                .as_deref(),
            Some("0.1.8-rc.3")
        );
        assert_eq!(
            parse(&["update", "--version", "v0.1.8"]).version.as_deref(),
            Some("0.1.8")
        );
        let parsed = parse(&["update", "subagents", "--version", "0.1.8"]);
        assert_eq!(
            parsed.target,
            Some(UpdateTarget::Extensions {
                source: Some("subagents".to_string())
            })
        );
        assert_eq!(parsed.version.as_deref(), Some("0.1.8"));
        let parsed = parse(&["update", "--extension", "subagents", "--version", "0.1.8"]);
        assert_eq!(
            parsed.target,
            Some(UpdateTarget::Extensions {
                source: Some("subagents".to_string())
            })
        );
    }

    #[test]
    fn update_version_rejects_invalid_missing_and_duplicate_values() {
        assert_eq!(
            parse(&["update", "--version", "not-a-version"])
                .invalid_version
                .as_deref(),
            Some("not-a-version")
        );
        assert_eq!(
            parse(&["update", "--version"])
                .missing_option_value
                .as_deref(),
            Some("--version")
        );
        let parsed = parse(&["update", "--version", "0.1.8", "--version", "0.1.9"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--version can only be provided once")
        );
    }

    #[test]
    fn update_version_conflicts_are_zero_network_parse_errors() {
        for (input, expected) in [
            (
                vec!["update", "--rc", "--version", "0.1.8-rc.3"],
                "--version cannot be combined with --rc (a prerelease version already selects the RC channel)",
            ),
            (
                vec!["update", "--all", "--version", "0.1.8"],
                "--version cannot be combined with --all; pin rpi or the extensions at a time",
            ),
            (
                vec!["update", "--models", "--version", "0.1.8"],
                "--version cannot be combined with --models",
            ),
        ] {
            let parsed = parse(&input);
            assert_eq!(
                parsed.conflicting_options.as_deref(),
                Some(expected),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn update_extensions_batch_takes_an_exact_version() {
        // The lockstep set after `rpi update --version <ver>`: the batch pin
        // is a parse-level combination (no conflict, no network), while
        // `--rc` and `--all` stay refused beside `--version`.
        let parsed = parse(&["update", "--extensions", "--version", "0.1.8-rc.3", "--yes"]);
        assert_eq!(
            parsed.target,
            Some(UpdateTarget::Extensions { source: None })
        );
        assert_eq!(parsed.version.as_deref(), Some("0.1.8-rc.3"));
        assert!(parsed.yes);
        assert!(parsed.conflicting_options.is_none(), "{parsed:?}");
        assert!(parsed.invalid_option.is_none());
    }

    #[test]
    fn update_help_documents_exact_versions() {
        let help = update_help();
        assert!(help.contains("--version <ver>"), "{help}");
        assert!(help.contains("rpi update --version 0.1.8-rc.3"), "{help}");
        assert!(
            help.contains("rpi update subagents --version 0.1.8-rc.3"),
            "{help}"
        );
        assert!(
            help.contains("rpi update --extensions --version 0.1.8-rc.3"),
            "{help}"
        );
        assert!(UPDATE_USAGE.contains("--version <ver>"));
    }

    // ---- self-uninstall parsing (T18, ADR-0011 §5) ----

    #[test]
    fn test_self_uninstall_parses_purge_and_help() {
        let parsed = parse_self_uninstall_args(&["self-uninstall".to_string()]);
        assert!(!parsed.purge && !parsed.help && parsed.invalid_option.is_none());
        let parsed =
            parse_self_uninstall_args(&["self-uninstall".to_string(), "--purge".to_string()]);
        assert!(parsed.purge);
        let parsed =
            parse_self_uninstall_args(&["self-uninstall".to_string(), "--help".to_string()]);
        assert!(parsed.help);
        let parsed =
            parse_self_uninstall_args(&["self-uninstall".to_string(), "--bogus".to_string()]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--bogus"));
        // Usage/help text sanity.
        assert!(self_uninstall_help().contains(SELF_UNINSTALL_USAGE));
        assert!(self_uninstall_help().contains("--purge"));
    }
}

#[cfg(test)]
mod package_command_tests {
    //! Port of the install/remove/list intent of
    //! `packages/coding-agent/test/package-command-paths.test.ts` and the
    //! non-update branches of `parsePackageCommand` arg validation.

    use super::*;
    use crate::core::package_manager::CommandRequest;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirs {
        root: PathBuf,
        cwd: PathBuf,
        agent_dir: PathBuf,
    }

    impl TestDirs {
        fn new() -> Self {
            let unique = format!(
                "rpi-pkg-cmd-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let root = std::env::temp_dir().join(unique);
            let cwd = root.join("cwd");
            let agent_dir = root.join("agent");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&agent_dir).unwrap();
            TestDirs {
                root,
                cwd,
                agent_dir,
            }
        }
    }

    impl Drop for TestDirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The extension load preflight these tests assume (KI-22): nothing is
    /// spawned. On Windows the production preflight starts `rpi
    /// --verify-extension` as a child of `current_exe()`, which inside a lib
    /// test is the test harness; the real child is exercised by the Windows
    /// test leg's carrier probe against the built binary.
    fn test_preflight() -> ExtensionPreflight {
        Some(crate::core::windows_update::preflight::accept_all())
    }

    /// Any command execution is a bug in these tests (local sources never
    /// spawn); captures fail loudly.
    struct NoSpawnRunner {
        calls: Mutex<Vec<String>>,
    }

    impl PackageCommandRunner for NoSpawnRunner {
        fn run(&self, request: &CommandRequest) -> Result<(), String> {
            self.calls.lock().unwrap().push(request.display());
            Err("unexpected command".to_string())
        }
        fn run_capture(&self, request: &CommandRequest) -> Result<String, String> {
            self.calls.lock().unwrap().push(request.display());
            Ok(String::new())
        }
    }

    fn parse(input: &[&str]) -> ParsedPackageCommand {
        parse_package_command(&input.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    // ---- parse (parsePackageCommand non-update branches) ----

    #[test]
    fn test_parse_install_source_and_flags() {
        let parsed = parse(&["install", "npm:@foo/bar"]);
        assert_eq!(parsed.command, PackageCommandKind::Install);
        assert_eq!(parsed.source.as_deref(), Some("npm:@foo/bar"));
        assert!(!parsed.local);

        let parsed = parse(&["install", "./pkg", "-l", "-a"]);
        assert!(parsed.local);
        assert_eq!(parsed.project_trust_override, Some(true));

        let parsed = parse(&["install", "./pkg", "--local", "--no-approve"]);
        assert!(parsed.local);
        assert_eq!(parsed.project_trust_override, Some(false));

        let parsed = parse(&["install", "./pkg", "-na"]);
        assert_eq!(parsed.project_trust_override, Some(false));
    }

    // Added by V14-19 (R6.7): the `--rc` install channel selector —
    // accepted by install only.
    #[test]
    fn test_parse_install_rc_flag() {
        let parsed = parse(&["install", "rpi-ask-user-question", "--rc"]);
        assert!(parsed.rc);
        assert_eq!(parsed.source.as_deref(), Some("rpi-ask-user-question"));
        assert!(parsed.invalid_option.is_none());

        // Orthogonal to the other install flags.
        let parsed = parse(&["install", "ext", "--rc", "-l", "--yes"]);
        assert!(parsed.rc && parsed.local && parsed.yes);

        // remove/list reject it like every install-only flag.
        let parsed = parse(&["remove", "ext", "--rc"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--rc"));
        let parsed = parse(&["list", "--rc"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--rc"));
    }

    #[test]
    fn test_parse_uninstall_alias_maps_to_remove() {
        let parsed = parse(&["uninstall", "npm:@foo/bar"]);
        assert_eq!(parsed.command, PackageCommandKind::Remove);
        assert_eq!(parsed.source.as_deref(), Some("npm:@foo/bar"));
    }

    #[test]
    fn test_parse_list_rejects_local_flag() {
        let parsed = parse(&["list", "-l"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("-l"));
        // Upstream parses a positional as `source` on every command and
        // the list branch silently ignores it
        // (package-manager-cli.ts:309-314).
        let parsed = parse(&["list", "foo"]);
        assert_eq!(parsed.source.as_deref(), Some("foo"));
        assert!(parsed.invalid_argument.is_none());
        let parsed = parse(&["list", "foo", "bar"]);
        assert_eq!(parsed.invalid_argument.as_deref(), Some("bar"));
    }

    #[test]
    fn test_parse_update_only_flags_are_invalid_for_install() {
        for flag in [
            "--self",
            "--extensions",
            "--models",
            "--all",
            "--force",
            "--extension",
        ] {
            let parsed = parse(&["install", "npm:foo", flag]);
            assert_eq!(parsed.invalid_option.as_deref(), Some(flag), "{flag}");
        }
        // `--extension` does not consume a value on non-update commands;
        // the value becomes the (first free) positional.
        let parsed = parse(&["install", "--extension", "npm:foo"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--extension"));
        assert_eq!(parsed.source.as_deref(), Some("npm:foo"));
    }

    #[test]
    fn test_parse_reports_extra_positional_and_unknown_options() {
        let parsed = parse(&["remove", "a", "b"]);
        assert_eq!(parsed.invalid_argument.as_deref(), Some("b"));
        let parsed = parse(&["install", "--bogus", "npm:foo"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--bogus"));
    }

    #[test]
    fn test_parse_help() {
        assert!(parse(&["install", "--help"]).help);
        assert!(parse(&["remove", "-h"]).help);
        assert!(parse(&["list", "--help"]).help);
    }

    #[test]
    fn test_parse_non_package_command_returns_none() {
        assert!(parse_package_command(&["update".to_string()]).is_none());
        assert!(parse_package_command(&["config".to_string()]).is_none());
    }

    // ---- help text ----

    #[test]
    fn test_help_texts_carry_usage_and_examples() {
        let install = package_command_help(PackageCommandKind::Install);
        assert!(install.contains(INSTALL_USAGE));
        assert!(install.contains("rpi install npm:@foo/bar"));
        assert!(install.contains("-l, --local"));
        // Added by V14-19 (R6.7): the install channel selector is visible
        // in Options and in the examples.
        assert!(install.contains("--rc"));
        assert!(install.contains("rpi install rpi-ask-user-question --rc"));
        let remove = package_command_help(PackageCommandKind::Remove);
        assert!(remove.contains(REMOVE_USAGE));
        assert!(remove.contains("rpi uninstall <source> [-l]"));
        assert!(remove.contains("rpi remove rpi-todo"));
        assert!(remove.contains("rpi uninstall rpi-subagents"));
        assert!(remove.contains("rpi self-uninstall [--purge]"));
        assert!(!remove.contains("npm:@foo/bar"));
        let list = package_command_help(PackageCommandKind::List);
        assert!(list.contains(LIST_USAGE));
    }

    // ---- list formatting (package-manager-cli.ts:782-815) ----

    #[test]
    fn test_format_package_list_empty() {
        assert_eq!(format_package_list(&[]), "No packages installed.\n");
    }

    #[test]
    fn test_format_package_list_groups_and_marks_filtered() {
        let packages = vec![
            ConfiguredPackage {
                source: "npm:left-pad".to_string(),
                scope: SourceScope::User,
                filtered: false,
                untracked: false,
                installed_path: Some(PathBuf::from(
                    "/home/u/.rpi/agent/npm/node_modules/left-pad",
                )),
            },
            ConfiguredPackage {
                source: "npm:filtered-pkg".to_string(),
                scope: SourceScope::User,
                filtered: true,
                untracked: false,
                installed_path: None,
            },
            ConfiguredPackage {
                source: "git:github.com/user/repo".to_string(),
                scope: SourceScope::Project,
                filtered: false,
                untracked: false,
                installed_path: None,
            },
        ];
        let output = format_package_list(&packages);
        assert_eq!(
            output,
            "User packages:\n  npm:left-pad\n    /home/u/.rpi/agent/npm/node_modules/left-pad\n  npm:filtered-pkg (filtered)\n\nProject packages:\n  git:github.com/user/repo\n"
        );
    }

    // ---- command execution (handlePackageCommand paths) ----

    #[test]
    fn test_install_local_package_persists_relative_source() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.cwd.join("pkg/extensions")).unwrap();
        std::fs::write(dirs.cwd.join("pkg/extensions/index.ts"), "").unwrap();
        let parsed = parse(&["install", "./pkg"]);
        let code =
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight());
        assert_eq!(code, 0);

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dirs.agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        // Stored relative to the agent dir (settings base). The spelling
        // follows the platform separators, as upstream's `path.relative`
        // (`..\\cwd\\pkg` on Windows), so compare the paths, not the text.
        let stored = Path::new(settings["packages"][0].as_str().unwrap());
        assert_eq!(stored, Path::new("../cwd/pkg"));
    }

    #[test]
    fn test_install_local_initializes_fresh_project_settings() {
        // No trust-requiring resources: the project counts as trusted and
        // `-l` creates `.rpi/settings.json` (package-command-paths.test.ts
        // "allows local package install to initialize fresh project
        // settings").
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.cwd.join("pkg/extensions")).unwrap();
        std::fs::write(dirs.cwd.join("pkg/extensions/index.ts"), "").unwrap();
        let parsed = parse(&["install", "./pkg", "-l"]);
        let code =
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight());
        assert_eq!(code, 0);

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dirs.cwd.join(".rpi/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            Path::new(settings["packages"][0].as_str().unwrap()),
            Path::new("../pkg")
        );
    }

    #[test]
    fn test_install_local_blocked_when_project_untrusted() {
        // A pre-existing `.rpi/settings.json` requires trust; without
        // `-a` the headless default (ask → false) blocks the write.
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.cwd.join(".rpi")).unwrap();
        std::fs::write(dirs.cwd.join(".rpi/settings.json"), "{}").unwrap();
        std::fs::create_dir_all(dirs.cwd.join("pkg/extensions")).unwrap();
        std::fs::write(dirs.cwd.join("pkg/extensions/index.ts"), "").unwrap();

        let parsed = parse(&["install", "./pkg", "-l"]);
        let code =
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight());
        assert_eq!(code, 1);
        assert_eq!(
            std::fs::read_to_string(dirs.cwd.join(".rpi/settings.json")).unwrap(),
            "{}"
        );

        // `-a` approves for this command.
        let parsed = parse(&["install", "./pkg", "-l", "-a"]);
        let code =
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight());
        assert_eq!(code, 0);
        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dirs.cwd.join(".rpi/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            Path::new(settings["packages"][0].as_str().unwrap()),
            Path::new("../pkg")
        );
    }

    #[test]
    fn test_remove_without_match_exits_1() {
        let dirs = TestDirs::new();
        let parsed = parse(&["remove", "npm:not-configured"]);
        let code =
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight());
        assert_eq!(code, 1);
    }

    #[test]
    fn test_remove_local_package_exits_0() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.cwd.join("pkg/extensions")).unwrap();
        std::fs::write(dirs.cwd.join("pkg/extensions/index.ts"), "").unwrap();
        let parsed = parse(&["install", "./pkg"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );

        let parsed = parse(&["uninstall", "./pkg"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );
        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dirs.agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["packages"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_uninstall_untracked_registry_package_exits_0() {
        let dirs = TestDirs::new();
        let install_dir = dirs.agent_dir.join("extensions/rpi-todo");
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::write(
            install_dir.join("rpi-extension.json"),
            r#"{"name":"rpi-todo","version":"0.1.0","native":"dist/librpi_todo.so","capabilities":[],"rpiAbi":1}"#,
        )
        .unwrap();

        let parsed = parse(&["uninstall", "rpi-todo"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );
        // In-place removal (Unix) deletes the directory; the generational
        // landing (Windows) retires the container — every reader then sees
        // "not installed" and the startup cleanup removes it.
        if cfg!(windows) {
            assert!(
                rpi_ext_host::install_layout::is_retired(&install_dir),
                "retired, not deleted: {}",
                install_dir.display()
            );
        } else {
            assert!(!install_dir.exists());
        }

        let parsed = parse(&["uninstall", "rpi-todo"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            1
        );
    }

    #[test]
    fn test_list_exits_0_with_and_without_packages() {
        let dirs = TestDirs::new();
        let parsed = parse(&["list"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );

        std::fs::create_dir_all(dirs.cwd.join("pkg/extensions")).unwrap();
        std::fs::write(dirs.cwd.join("pkg/extensions/index.ts"), "").unwrap();
        let parsed = parse(&["install", "./pkg"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );
        let parsed = parse(&["list"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );
    }

    #[test]
    fn test_missing_source_exits_1() {
        let dirs = TestDirs::new();
        let parsed = parse(&["install"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            1
        );
        let parsed = parse(&["remove"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            1
        );
    }

    #[test]
    fn test_unknown_option_exits_1() {
        let dirs = TestDirs::new();
        let parsed = parse(&["install", "--bogus", "npm:foo"]);
        assert_eq!(parsed.invalid_option.as_deref(), Some("--bogus"));
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            1
        );
    }

    #[test]
    fn test_list_with_no_approve_ignores_project_packages() {
        // Project has packages configured but trust-requiring resources;
        // without approval the project settings stay invisible to `list`.
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.cwd.join(".rpi")).unwrap();
        std::fs::write(
            dirs.cwd.join(".rpi/settings.json"),
            r#"{"packages": ["npm:project-pkg"]}"#,
        )
        .unwrap();
        let parsed = parse(&["list", "-na"]);
        assert_eq!(
            run_package_command_in(&parsed, &dirs.cwd, &dirs.agent_dir, None, test_preflight()),
            0
        );
        // The project scope stays untrusted: its settings are treated as
        // empty (the SettingsManager gate), so only user packages list.
    }

    #[test]
    fn test_no_spawn_runner_unused_for_local_flows() {
        // Guards against accidental command execution in local install /
        // remove / list flows.
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.cwd.join("pkg/extensions")).unwrap();
        std::fs::write(dirs.cwd.join("pkg/extensions/index.ts"), "").unwrap();
        let runner = Arc::new(NoSpawnRunner {
            calls: Mutex::new(Vec::new()),
        });
        let parsed = parse(&["install", "./pkg"]);
        assert_eq!(
            run_package_command_in(
                &parsed,
                &dirs.cwd,
                &dirs.agent_dir,
                Some(runner.clone()),
                test_preflight()
            ),
            0
        );
        assert!(runner.calls.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod update_cli_tests {
    //! T14-W3: the `update` branch of `handlePackageCommand`
    //! (package-manager-cli.ts:726-879) — full target matrix, trust
    //! (saved-only), extensions update and the self-update plan, all with
    //! fake runner / scripted release transport (no process, no network).

    use super::*;
    use crate::core::package_manager::{CommandRequest, SystemPackageCommandRunner};
    use crate::core::version_check::LatestVersionTransport;
    use futures::future::BoxFuture;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirs {
        root: PathBuf,
        cwd: PathBuf,
        agent_dir: PathBuf,
    }

    impl TestDirs {
        fn new() -> Self {
            let unique = format!(
                "rpi-update-cli-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let root = std::env::temp_dir().join(unique);
            let cwd = root.join("cwd");
            let agent_dir = root.join("agent");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&agent_dir).unwrap();
            TestDirs {
                root,
                cwd,
                agent_dir,
            }
        }
    }

    impl Drop for TestDirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The extension load preflight these tests assume (KI-22): nothing is
    /// spawned. On Windows the production preflight starts `rpi
    /// --verify-extension` as a child of `current_exe()`, which inside a lib
    /// test is the test harness; the real child is exercised by the Windows
    /// test leg's carrier probe against the built binary.
    fn test_preflight() -> ExtensionPreflight {
        Some(crate::core::windows_update::preflight::accept_all())
    }

    type CaptureHandler = Box<dyn Fn(&CommandRequest) -> Result<String, String> + Send + Sync>;

    struct FakeRunner {
        calls: Mutex<Vec<String>>,
        handler: CaptureHandler,
    }

    impl FakeRunner {
        fn npm_view_latest() -> Arc<Self> {
            Arc::new(FakeRunner {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(|request| {
                    if request.args.first().map(String::as_str) == Some("view") {
                        return Ok(r#""9.9.9""#.to_string());
                    }
                    Ok(String::new())
                }),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl PackageCommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> Result<(), String> {
            self.calls.lock().unwrap().push(request.display());
            (self.handler)(request).map(|_| ())
        }
        fn run_capture(&self, request: &CommandRequest) -> Result<String, String> {
            self.calls.lock().unwrap().push(request.display());
            (self.handler)(request)
        }
    }

    /// Scripted release transport; records the probed URLs.
    struct StubTransport {
        response: Result<Option<String>, String>,
        calls: Mutex<Vec<String>>,
    }

    impl StubTransport {
        fn responds(response: Result<Option<String>, String>) -> Arc<Self> {
            Arc::new(StubTransport {
                response,
                calls: Mutex::new(Vec::new()),
            })
        }

        fn newer_version() -> Arc<Self> {
            Self::responds(Ok(Some(r#"{"version": "99.0.0"}"#.to_string())))
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn urls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl LatestVersionTransport for StubTransport {
        fn get<'a>(
            &'a self,
            url: &'a str,
            _user_agent: &'a str,
            _timeout: Duration,
            _retry: bool,
        ) -> BoxFuture<'a, Result<Option<String>, String>> {
            self.calls.lock().unwrap().push(url.to_string());
            let response = self.response.clone();
            Box::pin(async move { response })
        }
    }

    // ---- T18: Binary self-update seam (ADR-0011 §4) ----

    /// Scripted binary-download transport: exact-URL map.
    struct StubBinaryTransport {
        responses: std::collections::HashMap<String, Result<Vec<u8>, String>>,
        downloads: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::core::self_update::BinaryDownloadTransport for StubBinaryTransport {
        fn download<'a>(
            &'a self,
            url: &'a str,
            _timeout: Duration,
        ) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            self.downloads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let response = self
                .responses
                .get(url)
                .cloned()
                .unwrap_or_else(|| Err(format!("404 for {url}")));
            Box::pin(async move { response })
        }
    }

    /// A fake release asset (archive + `sha256sum`-format sidecar) with
    /// `binary` as the executable entry, in the platform's asset shape
    /// ([`crate::core::self_update::asset_file_name`]): a `tar.gz` with
    /// `rpi` on Unix, a ZIP with `rpi.exe` on Windows (KI-22 class E: the
    /// stub used to serve the tarball under the `.zip` URL on Windows too).
    fn fake_release(binary: &[u8]) -> (Vec<u8>, String) {
        #[cfg(windows)]
        {
            let archive = crate::core::windows_update::zip_archive::test_support::build_zip(&[(
                "rpi.exe", binary, false,
            )]);
            let sidecar = format!(
                "{}  asset.zip\n",
                crate::core::self_update::sha256_hex(&archive)
            );
            (archive, sidecar)
        }
        #[cfg(not(windows))]
        {
            fake_release_tarball(binary)
        }
    }

    /// [`fake_release`] as the Unix asset: a `tar.gz` with `rpi`.
    #[cfg_attr(windows, allow(dead_code))]
    fn fake_release_tarball(binary: &[u8]) -> (Vec<u8>, String) {
        use sha2::Digest;
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, "rpi", binary).unwrap();
        let tarball = builder.into_inner().unwrap().finish().unwrap();
        let digest = sha2::Sha256::digest(&tarball);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        (tarball, format!("{hex}  asset.tar.gz\n"))
    }

    /// A temp "installed" exe plus the Binary self-update seam serving a
    /// fake release for `version`. The exe lives under `dirs.root`, so
    /// cleanup rides on `TestDirs`.
    fn binary_seam(
        dirs: &TestDirs,
        version: &str,
        binary: &[u8],
    ) -> (PathBuf, BinarySelfUpdateSeam) {
        let (exe, seam, _downloads) = binary_seam_with_counter(dirs, version, binary);
        (exe, seam)
    }

    /// [`binary_seam`] plus the download counter of the stub transport.
    fn binary_seam_with_counter(
        dirs: &TestDirs,
        version: &str,
        binary: &[u8],
    ) -> (
        PathBuf,
        BinarySelfUpdateSeam,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let exe = dirs.root.join("bin").join("rpi");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"old-binary").unwrap();
        let target = crate::config::build_target().unwrap();
        let asset_url =
            crate::core::self_update::asset_url("https://releases.test", version, target);
        let (tarball, sidecar) = fake_release(binary);
        let downloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = StubBinaryTransport {
            responses: std::collections::HashMap::from([
                (asset_url.clone(), Ok(tarball)),
                (
                    crate::core::self_update::sha256_sidecar_url(&asset_url),
                    Ok(sidecar.into_bytes()),
                ),
            ]),
            downloads: Arc::clone(&downloads),
        };
        let seam = BinarySelfUpdateSeam {
            exe_path: exe.clone(),
            base_urls: vec!["https://releases.test".to_string()],
            transport: Arc::new(transport),
            // These tests pin the in-place landing of the Unix branch on
            // every platform (KI-22); `staged_binary_seam` opts into the
            // Windows staging landing explicitly.
            stage_for_next_start: Some(false),
        };
        (exe, seam, downloads)
    }

    fn args(input: &[&str]) -> Vec<String> {
        input.iter().map(|s| s.to_string()).collect()
    }

    // ---- parser: --all conflict matrix + flag capture (W6-C gap closed in W3) ----

    fn parse(input: &[&str]) -> ParsedUpdate {
        parse_update_args(&args(input))
    }

    // ---- V14-19: the `--rc` channel flag (rpi-specific, no upstream) ----

    /// `--rc` is orthogonal to every target flag: it changes no target
    /// resolution and adds no mutual exclusion (FR-A R1/R3).
    #[test]
    fn update_rc_flag_is_orthogonal_to_targets() {
        // bare `--rc` → still the default self target + the extensions-skipped note.
        let parsed = parse(&["update", "--rc"]);
        assert_eq!(parsed.target, Some(UpdateTarget::Self_));
        assert!(parsed.show_extensions_skipped_note);
        assert!(parsed.rc);
        assert!(parsed.conflicting_options.is_none());
        // Combined with every target flag: the target stays, no conflict.
        for (args, expected) in [
            (vec!["--self"], UpdateTarget::Self_),
            (
                vec!["--extensions"],
                UpdateTarget::Extensions { source: None },
            ),
            (vec!["--all"], UpdateTarget::All),
            (vec!["--models"], UpdateTarget::Models),
        ] {
            let mut input = vec!["update"];
            input.extend(args.iter().copied());
            input.push("--rc");
            let parsed = parse(&input);
            assert_eq!(parsed.target, Some(expected), "--rc + {args:?}");
            assert!(parsed.rc, "--rc + {args:?}");
            assert!(parsed.conflicting_options.is_none(), "--rc + {args:?}");
        }
        // Stacked with --force/--yes; combined with `--extension <source>`.
        let parsed = parse(&["update", "--rc", "--force", "--yes"]);
        assert!(parsed.rc && parsed.force && parsed.yes);
        let parsed = parse(&["update", "--extension", "foo", "--rc"]);
        assert_eq!(
            parsed.target,
            Some(UpdateTarget::Extensions {
                source: Some("foo".to_string())
            })
        );
        assert!(parsed.rc);
        // Without `--rc` the channel bit defaults to false (the existing
        // path is unchanged).
        assert!(!parse(&["update"]).rc);
        assert!(!parse(&["update", "--all"]).rc);
    }

    /// The self-update plan on the RC channel (FR-B/FR-C): the probe derives
    /// the endpoint; force reinstalls.
    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn self_update_plan_pre_release_channel_probes_rc_endpoint() {
        // Pin the offline flag absent under the crate env lock: the probe
        // short-circuits entirely when `RPI_OFFLINE` is truthy, and env-
        // writing tests in `core::environment` used to race this read
        // (V14-21 tracking item F1).
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let transport =
            StubTransport::responds(Ok(Some(r#"{"version": "99.0.0-rc.2"}"#.to_string())));
        let plan = get_self_update_plan(
            false,
            transport.as_ref(),
            Some("https://revpi.dev/api/latest-version"),
            UpdateChannel::PreRelease,
        )
        .await
        .unwrap();
        assert!(plan.should_run);
        assert_eq!(plan.version, "99.0.0-rc.2");
        assert_eq!(
            transport.urls(),
            vec!["https://revpi.dev/api/latest-rc-version.json"]
        );
    }

    /// The channel selection matrix: the stable channel probes the stable
    /// endpoint (zero regression of the existing behavior); the RC channel
    /// with the same version is a no-op; a disabled endpoint fails on both
    /// channels alike.
    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn self_update_plan_channel_selection_matrix() {
        // Same offline pin as the RC-endpoint test above (V14-21 F1).
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        // stable channel → stable endpoint (the existing URL, pinned).
        let transport = StubTransport::newer_version();
        get_self_update_plan(
            false,
            transport.as_ref(),
            Some("https://revpi.dev/api/latest-version"),
            UpdateChannel::Stable,
        )
        .await
        .unwrap();
        assert_eq!(
            transport.urls(),
            vec!["https://revpi.dev/api/latest-version"]
        );
        // RC channel + the endpoint names the same version → no-op (semver
        // says it is not newer; the running version constant keeps the
        // assertion stable across workspace bumps).
        let body = format!("{{\"version\": \"{VERSION}\"}}");
        let transport = StubTransport::responds(Ok(Some(body)));
        let plan = get_self_update_plan(
            false,
            transport.as_ref(),
            Some("https://revpi.dev/api/latest-version"),
            UpdateChannel::PreRelease,
        )
        .await
        .unwrap();
        assert!(!plan.should_run);
        // RC channel + force → reinstall.
        let plan = get_self_update_plan(
            true,
            transport.as_ref(),
            Some("https://revpi.dev/api/latest-version"),
            UpdateChannel::PreRelease,
        )
        .await
        .unwrap();
        assert!(plan.should_run);
        // Endpoint disabled (off/None) → both channels fail alike with
        // "cannot be determined".
        for channel in [UpdateChannel::Stable, UpdateChannel::PreRelease] {
            let transport = StubTransport::newer_version();
            let error = get_self_update_plan(false, transport.as_ref(), None, channel)
                .await
                .unwrap_err();
            assert!(error.contains("Could not determine"), "{channel:?}");
            assert_eq!(transport.call_count(), 0);
        }
    }

    #[test]
    fn update_all_conflict_matrix() {
        // package-manager-cli.ts:321-327.
        let parsed = parse(&["update", "--all", "--self"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--all cannot be combined with --self, --extensions, --models, or --extension")
        );
        let parsed = parse(&["update", "--all", "--extensions"]);
        assert!(parsed.conflicting_options.is_some());
        let parsed = parse(&["update", "--all", "--models"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--all cannot be combined with --self, --extensions, --models, or --extension")
        );
        let parsed = parse(&["update", "--all", "--extension", "foo"]);
        assert!(parsed.conflicting_options.is_some());
        let parsed = parse(&["update", "--all", "foo"]);
        assert_eq!(
            parsed.conflicting_options.as_deref(),
            Some("--all cannot be combined with a positional source")
        );
        // ...but `--self --extensions` is the long form of `--all`
        // (package-manager-cli.ts:361-362) and stays legal.
        let parsed = parse(&["update", "--self", "--extensions"]);
        assert!(parsed.conflicting_options.is_none());
        assert_eq!(parsed.target, Some(UpdateTarget::All));
    }

    #[test]
    fn update_captures_force_and_trust_flags() {
        let parsed = parse(&["update", "--self", "--force"]);
        assert!(parsed.force);
        let parsed = parse(&["update", "-a"]);
        assert_eq!(parsed.project_trust_override, Some(true));
        let parsed = parse(&["update", "-na"]);
        assert_eq!(parsed.project_trust_override, Some(false));
        // Bare update shows the extensions-skipped note
        // (package-manager-cli.ts:368-369); explicit targets do not.
        assert!(parse(&["update"]).show_extensions_skipped_note);
        assert!(!parse(&["update", "--self"]).show_extensions_skipped_note);
        assert!(!parse(&["update", "rpi"]).show_extensions_skipped_note);
        assert!(!parse(&["update", "--all"]).show_extensions_skipped_note);
    }

    // ---- extensions target ----

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_extensions_runs_npm_install_and_skips_self() {
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B3): the
        // extensions branch reads is_offline_mode_enabled() when it builds
        // its DefaultPackageManager, and the offline gate silently skips
        // the npm update, flipping the assertion — RPI_OFFLINE is pinned
        // absent.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let runner = FakeRunner::npm_view_latest();
        let transport = StubTransport::newer_version();
        // Configure one user package.
        let mut settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );
        settings_manager.set_packages(vec![crate::core::settings_manager::PackageSource::Source(
            "npm:foo".to_string(),
        )]);
        drop(settings_manager);

        let code = run_update_in(
            &args(&["update", "--extensions"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport.clone()),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(
            runner
                .calls()
                .iter()
                .any(|call| call.contains("install") && call.contains("foo@latest"))
        );
        // The self target never ran: no release probe.
        assert_eq!(transport.call_count(), 0);
    }

    #[test]
    fn empty_plan_output_is_never_silent() {
        let agent = Path::new("/x/agent");
        assert_eq!(
            empty_plan_output(true, agent),
            "No extensions updated (offline mode).\n"
        );
        // The online line names the scanned directory through
        // `Path::join(..).display()`, so its separator is the platform's
        // (`/x/agent/extensions` on Unix, `\x\agent\extensions` on
        // Windows — the windows-tests run on the 0.1.10 release commit
        // caught the hard-coded slash).
        let extensions = agent.join("extensions").display().to_string();
        assert_eq!(
            empty_plan_output(false, agent),
            format!(
                "No extensions to update: the settings list no packages and no registry or GitHub \
                 extension is installed under {extensions}.\n"
            )
        );
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_extensions_with_nothing_to_plan_exits_0_without_a_request() {
        let dirs = TestDirs::new();
        // Not offline (RPI_OFFLINE pinned absent): the empty plan is the
        // "nothing configured, nothing installed" case, and the branch
        // must neither resolve nor run anything.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let runner = FakeRunner::npm_view_latest();
        let transport = StubTransport::newer_version();
        let code = run_update_in(
            &args(&["update", "--extensions", "--rc", "--yes"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport.clone()),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(runner.calls().is_empty(), "nothing was installed");
        assert_eq!(transport.call_count(), 0, "no self-update probe");
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_single_extension_by_source() {
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B3): the
        // extensions branch reads is_offline_mode_enabled() when it builds
        // its DefaultPackageManager, and the offline gate silently skips
        // the npm update, flipping the assertion — RPI_OFFLINE is pinned
        // absent.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let runner = FakeRunner::npm_view_latest();
        let transport = StubTransport::newer_version();
        let mut settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );
        settings_manager.set_packages(vec![
            crate::core::settings_manager::PackageSource::Source("npm:foo".to_string()),
            crate::core::settings_manager::PackageSource::Source("npm:bar".to_string()),
        ]);
        drop(settings_manager);

        let code = run_update_in(
            &args(&["update", "npm:foo"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport.clone()),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        let installs: Vec<String> = runner
            .calls()
            .into_iter()
            .filter(|call| call.contains("install"))
            .collect();
        assert_eq!(installs.len(), 1);
        assert!(installs[0].contains("foo@latest"));

        // Unknown source → exit 1 (No matching package found).
        let runner = FakeRunner::npm_view_latest();
        let code = run_update_in(
            &args(&["update", "npm:nope"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner),
            Some(transport),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 1);
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_extensions_skips_untrusted_project_packages() {
        // `useSavedProjectTrustOnly: true`: without a trust.json entry the
        // project settings stay invisible (no prompt, ever).
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B3): the
        // extensions branch reads is_offline_mode_enabled() when it builds
        // its DefaultPackageManager, and the offline gate silently skips
        // the npm update, flipping the assertion — RPI_OFFLINE is pinned
        // absent.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        std::fs::create_dir_all(dirs.cwd.join(".rpi")).unwrap();
        std::fs::write(
            dirs.cwd.join(".rpi/settings.json"),
            r#"{"packages": ["npm:project-pkg"]}"#,
        )
        .unwrap();
        let runner = FakeRunner::npm_view_latest();
        let code = run_update_in(
            &args(&["update", "--extensions"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(StubTransport::newer_version()),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(
            !runner
                .calls()
                .iter()
                .any(|call| call.contains("project-pkg"))
        );

        // A stored trust decision makes the project packages visible.
        let trust_store = ProjectTrustStore::new(&dirs.agent_dir);
        trust_store.set(&dirs.cwd, Some(true)).unwrap();
        let runner = FakeRunner::npm_view_latest();
        let code = run_update_in(
            &args(&["update", "--extensions"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(StubTransport::newer_version()),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(
            runner
                .calls()
                .iter()
                .any(|call| call.contains("project-pkg"))
        );
    }

    // ---- self target (the test binary is a standalone executable → the
    // Binary install method) ----

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_self_up_to_date_exits_0_without_runner() {
        // The update-self path probes the version endpoint through
        // `is_offline_mode_enabled()` — pin it absent (V14-21 F1).
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let runner = FakeRunner::npm_view_latest();
        let transport = StubTransport::responds(Ok(Some(format!(r#"{{"version": "{VERSION}"}}"#))));
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(runner.calls().is_empty());
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_self_newer_version_on_binary_install_self_updates() {
        // T18 (ADR-0011 §7, D-054): the Binary branch no longer prints the
        // releases page and exits 1 — it downloads, verifies the sha256,
        // atomically replaces the executable, and updates the manifest.
        // Offline pin: the probe must actually run (V14-21 F1).
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::newer_version();
        let (exe, seam) = binary_seam(&dirs, "99.0.0", b"new-binary");
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(transport.call_count(), 1);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
        let manifest = crate::config::read_install_manifest_for(&exe).unwrap();
        assert_eq!(manifest.version, "99.0.0");
        assert_eq!(manifest.method, "binary");
    }

    /// V18-12 FR-G: `--version` bypasses the endpoint entirely, installs
    /// the pinned RC/stable version (even a downgrade), and writes the
    /// manifest.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_pinned_version_skips_the_endpoint() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::responds(Err("the endpoint must not be probed".into()));
        let (exe, seam) = binary_seam(&dirs, "0.1.8-rc.4", b"pinned-binary");
        let code = run_update_in(
            &args(&["update", "--version", "0.1.8-rc.4"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            transport.call_count(),
            0,
            "a pinned self update must not touch the version endpoint"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"pinned-binary");
        let manifest = crate::config::read_install_manifest_for(&exe).unwrap();
        assert_eq!(manifest.version, "0.1.8-rc.4");
    }

    /// V18-12 FR-G: `--version` still honors the offline gate.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_pinned_version_respects_offline_mode() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            Some("1"),
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::responds(Err("offline".into()));
        let (exe, seam) = binary_seam(&dirs, "0.1.8-rc.4", b"pinned-binary");
        let code = run_update_in(
            &args(&["update", "--version", "0.1.8-rc.4"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 1);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
    }

    #[test]
    fn partial_resume_hint_is_suppressed_for_integrity_failures() {
        assert!(partial_resume_hint("connection reset", true).is_some());
        assert!(partial_resume_hint("connection reset", false).is_none());
        assert!(partial_resume_hint("Integrity check failed for x", true).is_none());
        assert!(partial_resume_hint("The download was discarded", true).is_none());
    }

    #[test]
    fn success_and_failure_lines_carry_current_and_target() {
        let success = success_line("99.0.0");
        assert!(
            success.contains(&format!("{APP_NAME} {VERSION} → 99.0.0")),
            "{success}"
        );
        let failure = failure_line(false);
        assert!(failure.contains("Nothing changed"), "{failure}");
        assert!(failure.contains(VERSION), "{failure}");
        let all = failure_line(true);
        assert!(all.contains("Extension updates"), "{all}");
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_self_force_reinstalls_same_version_on_binary() {
        // Offline pin (V14-21 F1): the probe must run for --force to reach
        // the reinstall branch.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::responds(Ok(Some(format!(r#"{{"version": "{VERSION}"}}"#))));
        // --force makes the plan run even at the latest version; the
        // replaced exe proves the reinstall went through (without force
        // this exits 0 without touching the exe, see above).
        let (exe, seam) = binary_seam(&dirs, VERSION, b"reinstalled-binary");
        let code = run_update_in(
            &args(&["update", "--self", "--force"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(std::fs::read(&exe).unwrap(), b"reinstalled-binary");
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn bare_update_on_binary_without_new_version_exits_0() {
        // T18 (ADR-0011 §4/§7, D-054): bare `rpi update` on a Binary
        // install no longer exits 1 — nothing to do is a clean exit 0
        // (the "Extensions are skipped" note is printed, not asserted
        // here: it goes to stdout).
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B2/N1): the
        // self probe path must pin RPI_OFFLINE absent, so a concurrent
        // write of an environment test cannot flip the result.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let transport = StubTransport::responds(Ok(Some(format!(r#"{{"version": "{VERSION}"}}"#))));
        let code = run_update_in(
            &args(&["update"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn bare_update_on_binary_with_new_version_self_updates() {
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B2/N1): the
        // self probe path must pin RPI_OFFLINE absent, so a concurrent
        // write of an environment test cannot flip the result.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let transport = StubTransport::newer_version();
        let (exe, seam) = binary_seam(&dirs, "99.0.0", b"new-binary");
        let code = run_update_in(
            &args(&["update"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_self_endpoint_failures_exit_1() {
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B2/N1): the
        // self probe path must pin RPI_OFFLINE absent, so a concurrent
        // write of an environment test cannot flip the result.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        // Non-OK response → "Could not determine latest rpi version."
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(StubTransport::responds(Ok(None))),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 1);
        // Transport error → wrapped message, same exit code.
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(StubTransport::responds(Err("dns".to_string()))),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 1);
    }

    // ---- T14-W6a: configurable version-check endpoint (ADR-0002 §8) ----

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_self_probes_the_settings_configured_endpoint() {
        let dirs = TestDirs::new();
        // Offline pin (V14-21 F1, added after the M7 review, B2/N1): the
        // self probe path must pin RPI_OFFLINE absent, so a concurrent
        // write of an environment test cannot flip the result.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        std::fs::write(
            dirs.agent_dir.join("settings.json"),
            r#"{"versionCheckUrl": "https://mirror.test/latest-version"}"#,
        )
        .expect("write settings");
        let transport = StubTransport::responds(Ok(Some(format!(r#"{{"version": "{VERSION}"}}"#))));
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            None,
            test_preflight(),
        )
        .await;
        // Current version → already up to date → exit 0.
        assert_eq!(code, 0);
        assert_eq!(
            transport.urls(),
            vec!["https://mirror.test/latest-version".to_string()]
        );
    }

    #[tokio::test]
    async fn update_self_disabled_endpoint_makes_no_request() {
        // Zero-network anchor: `versionCheckUrl: "off"` disables the probe
        // entirely — the release transport is never touched.
        let dirs = TestDirs::new();
        std::fs::write(
            dirs.agent_dir.join("settings.json"),
            r#"{"versionCheckUrl": "off"}"#,
        )
        .expect("write settings");
        let transport = StubTransport::newer_version();
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            None,
            test_preflight(),
        )
        .await;
        // Same surface as an unreachable endpoint (upstream !ok → undefined).
        assert_eq!(code, 1);
        assert_eq!(transport.call_count(), 0);
    }

    #[tokio::test]
    // Holding the std env lock across `.await` is intentional: the pin
    // must span the whole async body; every #[tokio::test] owns its
    // current-thread runtime/thread and the lock is never acquired
    // while already held (no nesting) — blocking only serializes
    // env-sensitive tests.
    #[allow(clippy::await_holding_lock)]
    async fn update_all_runs_extensions_then_self() {
        // Offline pin (V14-21 F1, added after the M7 review, B1): the self
        // branch of `update --all` probes the version endpoint; RPI_OFFLINE
        // is pinned absent.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let runner = FakeRunner::npm_view_latest();
        let mut settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );
        settings_manager.set_packages(vec![crate::core::settings_manager::PackageSource::Source(
            "npm:foo".to_string(),
        )]);
        drop(settings_manager);

        let transport = StubTransport::newer_version();
        let (exe, seam) = binary_seam(&dirs, "99.0.0", b"new-binary");
        let code = run_update_in(
            &args(&["update", "--all"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        // Extensions update succeeded; the binary self-update then ran to
        // completion (T18, ADR-0011 §7 / D-054: no more exit 1).
        assert_eq!(code, 0);
        assert!(
            runner
                .calls()
                .iter()
                .any(|call| call.contains("foo@latest"))
        );
        assert_eq!(transport.call_count(), 1);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
    }

    // ---- V19-09 (ADR-0050): the Windows staging landing ----------------------

    /// A seam that forces the Windows landing (`stage_for_next_start`).
    fn staged_binary_seam(
        dirs: &TestDirs,
        version: &str,
        binary: &[u8],
    ) -> (
        PathBuf,
        BinarySelfUpdateSeam,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (exe, mut seam, downloads) = binary_seam_with_counter(dirs, version, binary);
        seam.stage_for_next_start = Some(true);
        (exe, seam, downloads)
    }

    fn staged_paths(exe: &Path) -> crate::core::windows_update::layout::UpdatePaths {
        crate::core::windows_update::layout::UpdatePaths::for_exe(
            exe,
            Path::new("/nonexistent-agent"),
            None,
        )
    }

    #[test]
    fn update_cleanup_flag_is_orthogonal_to_targets_and_listed_in_the_help() {
        // V19-09 (rpi-specific, R7.6.1): `--cleanup` adds no conflict with
        // any target flag, exactly like `--rc`.
        for (input, target) in [
            (vec!["update", "--cleanup"], Some(UpdateTarget::Self_)),
            (
                vec!["update", "--cleanup", "--self"],
                Some(UpdateTarget::Self_),
            ),
            (
                vec!["update", "--cleanup", "--all"],
                Some(UpdateTarget::All),
            ),
            (
                vec!["update", "--cleanup", "--extensions"],
                Some(UpdateTarget::Extensions { source: None }),
            ),
            (
                vec!["update", "--cleanup", "--rc", "--extension", "rpi-todo"],
                Some(UpdateTarget::Extensions {
                    source: Some("rpi-todo".to_owned()),
                }),
            ),
        ] {
            let parsed = parse_update_args(&args(&input));
            assert!(parsed.cleanup, "{input:?}");
            assert_eq!(parsed.target, target, "{input:?}");
            assert!(parsed.conflicting_options.is_none(), "{input:?}");
        }
        let parsed = parse(&["--self"]);
        assert!(!parsed.cleanup);
        let help = update_help();
        assert!(help.contains("--cleanup"), "{help}");
        assert!(!help.contains("--verify-extension"), "{help}");
        assert!(UPDATE_USAGE.contains("[--cleanup]"));
        assert!(!UPDATE_USAGE.contains("verify-extension"));
        // `rpi --help` (the main help) does not list the hidden flag either.
        let main_help = crate::cli::args::print_help(&[], false);
        assert!(!main_help.contains("--verify-extension"));
    }

    #[test]
    fn the_verify_extension_flag_is_hidden_and_parsed_strictly() {
        // Usage: `rpi --verify-extension <path>` — one value, nothing else.
        let ok = parse_verify_extension(&args(&["--verify-extension", "/staging/rpi-todo"]));
        assert_eq!(ok, Some(Ok(PathBuf::from("/staging/rpi-todo"))));
        assert!(parse_verify_extension(&args(&["update", "--verify-extension", "x"])).is_none());
        assert!(parse_verify_extension(&args(&["--version"])).is_none());
        assert!(parse_verify_extension(&args(&[])).is_none());
        let Some(Err(message)) = parse_verify_extension(&args(&["--verify-extension"])) else {
            panic!("a missing value is a usage error")
        };
        assert!(message.contains("Missing value"), "{message}");
        let Some(Err(message)) = parse_verify_extension(&args(&["--verify-extension", "--force"]))
        else {
            panic!("a flag is not a path")
        };
        assert!(message.contains("Usage:"), "{message}");
        let Some(Err(message)) = parse_verify_extension(&args(&["--verify-extension", "a", "b"]))
        else {
            panic!("one value only")
        };
        assert!(message.contains("1 more argument"), "{message}");
    }

    // Off Windows only: on Windows the flag runs the real cleanup scan
    // over the user's installation (the verify driver covers it there).
    #[cfg(not(windows))]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_cleanup_is_a_no_op_outside_windows() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::newer_version();
        let code = run_update_in(
            &args(&["update", "--cleanup"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            None,
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(transport.call_count(), 0, "no version probe");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_on_windows_stages_instead_of_replacing() {
        // V19-09 P0 (ADR-0050, R7.2): nothing in place is touched; the
        // executable is staged and a pending record is written for the
        // next start.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::newer_version();
        let (exe, seam, downloads) = staged_binary_seam(&dirs, "99.0.0", b"new-binary");
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(downloads.load(Ordering::SeqCst), 2, "asset + sidecar");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"old-binary",
            "the installed executable is untouched"
        );
        assert!(
            crate::config::read_install_manifest_for(&exe).is_none(),
            "the manifest is untouched"
        );
        let fs = crate::core::windows_update::fs::RealFs;
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        let pending = crate::core::windows_update::records::read_record::<
            crate::core::windows_update::records::PendingUpdate,
        >(&fs, &paths.pending_path())
        .expect("pending.json");
        assert_eq!(pending.target_version, "99.0.0");
        assert!(!pending.applied);
        assert_eq!(
            pending.from_version,
            crate::config::VERSION,
            "no manifest: the running version"
        );
        assert!(pending.first_boot_protocol);
        assert!(!pending.allow_non_monotonic);
        assert_eq!(pending.channel, "stable");
        assert_eq!(
            std::fs::read(&pending.binary.staged_path).unwrap(),
            b"new-binary"
        );
        let result = crate::core::windows_update::records::read_record::<
            crate::core::windows_update::records::UpdateResult,
        >(&fs, &paths.result_path())
        .unwrap();
        assert_eq!(
            result.state,
            crate::core::windows_update::records::UpdateState::Staged
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_on_windows_is_idempotent_for_a_complete_staging() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let (exe, seam, downloads) = staged_binary_seam(&dirs, "99.0.0", b"new-binary");
        let transport = StubTransport::newer_version();
        let run = |seam: Option<BinarySelfUpdateSeam>, transport: Arc<StubTransport>| {
            let cwd = dirs.cwd.clone();
            let agent_dir = dirs.agent_dir.clone();
            async move {
                run_update_in(
                    &args(&["update", "--self"]),
                    &cwd,
                    &agent_dir,
                    Some(FakeRunner::npm_view_latest()),
                    Some(transport),
                    seam,
                    test_preflight(),
                )
                .await
            }
        };
        assert_eq!(run(Some(seam.clone()), transport.clone()).await, 0);
        assert_eq!(downloads.load(Ordering::SeqCst), 2);
        // The same update again: nothing is downloaded again, the staged
        // executable stays as it was.
        assert_eq!(run(Some(seam), transport).await, 0);
        assert_eq!(downloads.load(Ordering::SeqCst), 2, "idempotent");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_on_windows_stages_nothing_over_an_applied_update() {
        // R7.2.6: an applied update waits for its first start; a new
        // `rpi update` prints that and exits 0 without downloading.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let (exe, seam, downloads) = staged_binary_seam(&dirs, "99.0.0", b"new-binary");
        let transport = StubTransport::newer_version();
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        let mut pending = crate::core::windows_update::records::PendingUpdate {
            schema_version: 1,
            target_version: "99.0.0".to_owned(),
            channel: "stable".to_owned(),
            written_at: "2026-11-28T00:00:00Z".to_owned(),
            from_version: "0.1.9-rc.3".to_owned(),
            allow_non_monotonic: false,
            first_boot_protocol: true,
            applied: true,
            binary: crate::core::windows_update::records::StagedBinary {
                staged_path: dirs.root.join("staged/rpi.exe"),
                sha256: "0".repeat(64),
                source_url: String::new(),
                asset_sha256: "0".repeat(64),
                target: "t".to_owned(),
            },
            extensions: Vec::new(),
        };
        let fs = crate::core::windows_update::fs::RealFs;
        crate::core::windows_update::records::write_record(
            &fs,
            &paths.pending_path(),
            Some(&pending),
        )
        .unwrap();
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(downloads.load(Ordering::SeqCst), 0, "nothing is downloaded");
        let after = crate::core::windows_update::records::read_record::<
            crate::core::windows_update::records::PendingUpdate,
        >(&fs, &paths.pending_path())
        .unwrap();
        pending.binary.staged_path = after.binary.staged_path.clone();
        assert_eq!(after, pending, "the applied pending is left alone");
    }

    /// A pinned pre-release target is staged on the pre-release channel
    /// without `--rc` (round-5 review R5-B1): the parser forbids `--rc`
    /// next to `--version`, so the staging channel follows the pinned
    /// version (R7.2.2) — before, every `--version <pre-release>` was
    /// refused as "does not belong to the selected channel".
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_on_windows_pins_a_prerelease_version_without_rc() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let (exe, seam, _downloads) = staged_binary_seam(&dirs, "99.0.0-rc.1", b"rc-binary");
        let code = run_update_in(
            &args(&["update", "--self", "--version", "99.0.0-rc.1"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(StubTransport::newer_version()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        let fs = crate::core::windows_update::fs::RealFs;
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        let pending = crate::core::windows_update::records::read_record::<
            crate::core::windows_update::records::PendingUpdate,
        >(&fs, &paths.pending_path())
        .expect("pending.json");
        assert_eq!(
            pending.channel, "rc",
            "the channel follows the pinned version"
        );
        assert_eq!(pending.target_version, "99.0.0-rc.1");
        assert!(
            pending.allow_non_monotonic,
            "a pin bypasses the version rule"
        );

        // The same-version re-stage of a blocked pre-release version: the
        // installed version is the target and the block list names it —
        // the exact command the block-list message and the verification
        // kit name, `--version <installed> --force`, and nothing less.
        crate::core::windows_update::records::write_record::<
            crate::core::windows_update::records::PendingUpdate,
        >(&fs, &paths.pending_path(), None)
        .unwrap();
        crate::config::write_install_manifest_for(
            &exe,
            &crate::config::InstallManifest {
                version: "99.0.0-rc.1".to_owned(),
                target: "t".to_owned(),
                installed_at: "2026-11-28T00:00:00Z".to_owned(),
                source_url: String::new(),
                sha256: "0".repeat(64),
                install_path: exe.display().to_string(),
                method: "binary".to_owned(),
            },
        )
        .unwrap();
        std::fs::write(
            paths.blocked_path(),
            br#"{"schemaVersion":1,"versions":["99.0.0-rc.1"]}"#,
        )
        .unwrap();
        let (_exe, seam, _downloads) = staged_binary_seam(&dirs, "99.0.0-rc.1", b"rc-binary");
        let code = run_update_in(
            &args(&["update", "--self", "--version", "99.0.0-rc.1"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(StubTransport::newer_version()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(
            code, 1,
            "the block list refuses the pinned version without --force"
        );
        assert!(!paths.pending_path().exists());
        let (_exe, seam, _downloads) = staged_binary_seam(&dirs, "99.0.0-rc.1", b"rc-binary");
        let code = run_update_in(
            &args(&["update", "--self", "--version", "99.0.0-rc.1", "--force"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(StubTransport::newer_version()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        let pending = crate::core::windows_update::records::read_record::<
            crate::core::windows_update::records::PendingUpdate,
        >(&fs, &paths.pending_path())
        .expect("pending.json");
        assert_eq!(pending.channel, "rc");
        assert_eq!(
            pending.from_version, "99.0.0-rc.1",
            "a same-version re-stage"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_self_on_windows_failure_changes_nothing() {
        // The asset is missing: the update fails, nothing is staged and
        // the manual fallback is printed.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let transport = StubTransport::newer_version();
        let (exe, mut seam, _downloads) = staged_binary_seam(&dirs, "99.0.0", b"new-binary");
        // Drop the asset, keep nothing: every base fails.
        seam.base_urls = vec!["https://empty.test".to_owned()];
        let code = run_update_in(
            &args(&["update", "--self"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(FakeRunner::npm_view_latest()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 1);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        assert!(!paths.pending_path().exists());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_all_on_windows_stages_the_executable_after_the_extensions() {
        // `--all`: the extensions update first (an npm source here), then
        // the executable is staged for the next start.
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let runner = FakeRunner::npm_view_latest();
        let mut settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );
        settings_manager.set_packages(vec![crate::core::settings_manager::PackageSource::Source(
            "npm:foo".to_string(),
        )]);
        drop(settings_manager);
        let transport = StubTransport::newer_version();
        let (exe, seam, _downloads) = staged_binary_seam(&dirs, "99.0.0", b"new-binary");
        let code = run_update_in(
            &args(&["update", "--all"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(
            runner
                .calls()
                .iter()
                .any(|call| call.contains("foo@latest"))
        );
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"old-binary",
            "staged, not replaced"
        );
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        assert!(paths.pending_path().exists());
    }

    /// A staged extension batch (hand-built staging directories with
    /// their digests recorded) for the staging branch.
    fn staged_batch(
        dirs: &TestDirs,
        version: &str,
    ) -> Vec<crate::core::windows_update::records::StagedExtension> {
        use crate::core::windows_update::fs::RealFs;
        use crate::core::windows_update::layout::UpdatePaths;
        let root = dirs.agent_dir.join("extensions");
        ["rpi-todo", "rpi-plan-mode"]
            .iter()
            .map(|name| {
                let staged = UpdatePaths::extension_staging_path(&root, name, version, 7);
                std::fs::create_dir_all(staged.join("lib")).unwrap();
                std::fs::write(
                    staged.join("rpi-extension.json"),
                    format!(
                        r#"{{"name":"{name}","version":"{version}","native":"lib/lib.dll","rpiAbi":1}}"#
                    ),
                )
                .unwrap();
                std::fs::write(staged.join("lib/lib.dll"), b"dll").unwrap();
                crate::core::windows_update::staging::describe_staged_extension(
                    &RealFs,
                    &root,
                    name,
                    version,
                    &staged,
                )
                .unwrap()
            })
            .collect()
    }

    /// `--all` over an update that already waits for its first start: the
    /// executable is not staged again, and the extensions of the batch are
    /// applied right away instead of being dropped in silence.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_all_over_an_applied_update_lands_the_batch_extensions_now() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let (exe, seam, downloads) = staged_binary_seam(&dirs, "99.0.0", b"new-binary");
        let fs = crate::core::windows_update::fs::RealFs;
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        let mut applied = crate::core::windows_update::records::PendingUpdate {
            schema_version: 1,
            target_version: "99.0.0".to_owned(),
            channel: "stable".to_owned(),
            written_at: "2026-11-28T00:00:00Z".to_owned(),
            from_version: "0.1.9-rc.3".to_owned(),
            allow_non_monotonic: false,
            first_boot_protocol: true,
            applied: true,
            binary: crate::core::windows_update::records::StagedBinary {
                staged_path: dirs.root.join("staged/rpi.exe"),
                sha256: "0".repeat(64),
                source_url: String::new(),
                asset_sha256: "0".repeat(64),
                target: "t".to_owned(),
            },
            extensions: Vec::new(),
        };
        crate::core::windows_update::records::write_record(
            &fs,
            &paths.pending_path(),
            Some(&applied),
        )
        .unwrap();
        let extensions = staged_batch(&dirs, "0.1.9-rc.4");
        let plan = SelfUpdatePlan {
            package_name: "rpi".to_owned(),
            version: "99.0.0".to_owned(),
            should_run: true,
            note: None,
        };
        let progress = crate::core::download::NoopDownloadObserver;
        let code = run_binary_stage_branch(StageBranch {
            plan: &plan,
            seam: Some(seam),
            observer: &progress,
            extensions,
            channel: UpdateChannel::Stable,
            force: false,
            pinned: false,
            all_targets: true,
            extensions_skipped: false,
        })
        .await;
        assert_eq!(
            code, 0,
            "the run succeeds without staging the executable again"
        );
        assert_eq!(downloads.load(Ordering::SeqCst), 0, "nothing is downloaded");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
        let after = crate::core::windows_update::records::read_record::<
            crate::core::windows_update::records::PendingUpdate,
        >(&fs, &paths.pending_path())
        .unwrap();
        applied.binary.staged_path = after.binary.staged_path.clone();
        assert_eq!(after, applied, "the applied pending is left alone");
        for name in ["rpi-todo", "rpi-plan-mode"] {
            let container = dirs.agent_dir.join("extensions").join(name);
            let pointer: serde_json::Value =
                serde_json::from_slice(&std::fs::read(container.join("current.json")).unwrap())
                    .unwrap();
            assert_eq!(pointer["version"], "0.1.9-rc.4", "{name}: landed now");
            assert!(container.join("0.1.9-rc.4/lib/lib.dll").is_file());
        }
        assert!(
            !dirs
                .agent_dir
                .join("extensions/.staging")
                .join("rpi-todo-0.1.9-rc.4-7")
                .exists()
        );
    }

    /// The landing itself (round-3 review): a staged batch applied now
    /// becomes generations with flipped pointers and leaves nothing in
    /// staging — the function every "the executable is not staged" path of
    /// a Windows `--all` calls.
    #[test]
    fn landing_a_staged_batch_now_places_generations_and_clears_staging() {
        let dirs = TestDirs::new();
        let exe = dirs.root.join("bin/rpi.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        let batch = staged_batch(&dirs, "0.1.9-rc.4");
        let staging = batch[0].staged_path.parent().unwrap().to_path_buf();
        assert_eq!(land_staged_extensions_now(&paths, &batch), 0);
        for name in ["rpi-todo", "rpi-plan-mode"] {
            let container = dirs.agent_dir.join("extensions").join(name);
            let pointer: serde_json::Value =
                serde_json::from_slice(&std::fs::read(container.join("current.json")).unwrap())
                    .unwrap();
            assert_eq!(pointer["version"], "0.1.9-rc.4", "{name}: landed now");
            assert!(container.join("0.1.9-rc.4/lib/lib.dll").is_file());
        }
        assert!(std::fs::read_dir(&staging).unwrap().next().is_none());
        // A batch whose staged directory is already gone fails by name and
        // touches nothing else.
        let broken = staged_batch(&dirs, "0.1.9-rc.5");
        std::fs::remove_dir_all(&broken[0].staged_path).unwrap();
        assert_eq!(land_staged_extensions_now(&paths, &broken), 1);
        let container = dirs.agent_dir.join("extensions/rpi-plan-mode");
        let pointer: serde_json::Value =
            serde_json::from_slice(&std::fs::read(container.join("current.json")).unwrap())
                .unwrap();
        assert_eq!(pointer["version"], "0.1.9-rc.5");
    }

    /// `--all` while rpi itself is current (round-2 review: the main
    /// scenario of the round-1 `--all` finding): the executable is not
    /// staged, so the extensions of the batch apply right away instead
    /// of waiting for a start that never switches them. A smoke test at
    /// the command level — the npm flow of the fake runner records no
    /// staged extension, so the landing call itself is covered by
    /// `landing_a_staged_batch_now_places_generations_and_clears_staging`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn update_all_on_windows_lands_the_batch_when_self_is_current() {
        let (_env_lock, _env_guard) = crate::core::environment::test_env::EnvGuard::set(&[(
            crate::core::environment::ENV_OFFLINE,
            None,
        )]);
        let dirs = TestDirs::new();
        let runner = FakeRunner::npm_view_latest();
        let mut settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );
        settings_manager.set_packages(vec![crate::core::settings_manager::PackageSource::Source(
            "npm:foo".to_string(),
        )]);
        drop(settings_manager);
        // The version endpoint names the version already in place: nothing
        // to stage for the executable.
        let transport = StubTransport::responds(Ok(Some(
            format!(r#"{{"version": "{VERSION}"}}"#).to_string(),
        )));
        let (exe, seam, downloads) = staged_binary_seam(&dirs, VERSION, b"new-binary");
        let code = run_update_in(
            &args(&["update", "--all"]),
            &dirs.cwd,
            &dirs.agent_dir,
            Some(runner.clone()),
            Some(transport.clone()),
            Some(seam),
            test_preflight(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(downloads.load(Ordering::SeqCst), 0, "nothing is downloaded");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
        let paths = crate::core::windows_update::layout::UpdatePaths::for_exe(
            &exe,
            &dirs.agent_dir,
            Some(&dirs.cwd),
        );
        assert!(
            !paths.pending_path().exists(),
            "no update waits for the next start"
        );
        // The extension of the batch went through its npm install (the
        // npm flow reads node_modules at the next start); nothing of the
        // batch waits in the staging area for an executable switch that
        // will not come.
        assert!(
            runner
                .calls()
                .iter()
                .any(|call| call.contains("install") && call.contains("foo@latest"))
        );
        let staging = dirs.agent_dir.join("extensions/.staging");
        let entries: Vec<String> = std::fs::read_dir(&staging)
            .map(|read| {
                read.filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        assert!(entries.is_empty(), "{entries:?}");
    }

    #[test]
    fn the_stage_summary_says_staged_not_updated() {
        let summary = UpdateApplySummary {
            updated: 2,
            up_to_date: 1,
            skipped: 0,
            failed: 0,
        };
        assert_eq!(
            update_summary_output(&summary, true),
            "Staged 2 extensions for the next start · 1 already up to date\nThey take effect \
             together with the rpi updates at the next start.\n"
        );
        assert_eq!(
            update_summary_output(&summary, false),
            "Updated 2 extensions · 1 already up to date\nRestart rpi to load the updates.\n"
        );
        let none = UpdateApplySummary {
            updated: 0,
            up_to_date: 3,
            skipped: 0,
            failed: 0,
        };
        assert_eq!(
            update_summary_output(&none, true),
            "Staged 0 extensions for the next start · 3 already up to date\n"
        );
    }

    #[test]
    fn the_stage_failure_line_names_the_dropped_extensions() {
        assert_eq!(
            stage_failure_line(true, 0),
            format!(
                "Nothing changed for rpi — rpi {VERSION} is still installed. Extension updates above (if any) remain applied."
            )
        );
        assert_eq!(
            stage_failure_line(true, 2),
            format!(
                "Nothing changed for rpi — rpi {VERSION} is still installed. The 2 extension updates staged with it were dropped; run \"rpi update --extensions\" to apply them."
            )
        );
        assert_eq!(
            stage_failure_line(true, 1),
            format!(
                "Nothing changed for rpi — rpi {VERSION} is still installed. The 1 extension update staged with it was dropped; run \"rpi update --extensions\" to apply them."
            )
        );
        // The self-only branch never has extensions in its batch.
        assert_eq!(stage_failure_line(false, 0), failure_line(false));
    }

    #[test]
    fn staged_success_and_awaiting_lines_are_stable() {
        use crate::core::windows_update::staging::{awaiting_first_boot_line, staged_success_line};
        assert_eq!(
            staged_success_line(
                "0.1.9-rc.4",
                &["rpi-todo".to_owned(), "rpi-subagents".to_owned()]
            ),
            "Downloaded rpi 0.1.9-rc.4 (with extensions: rpi-todo, rpi-subagents). It takes effect the next time rpi starts."
        );
        assert_eq!(
            awaiting_first_boot_line("0.1.9-rc.4"),
            "rpi 0.1.9-rc.4 is already downloaded and waits for its first start to be confirmed. Start rpi once to switch to it."
        );
        let _ = staged_paths(Path::new("/x/rpi.exe"));
    }

    #[test]
    fn system_runner_is_the_default() {
        // Compile-time wiring check: the production runner/transport
        // choices stay the system ones.
        let _runner: Arc<dyn PackageCommandRunner> = Arc::new(SystemPackageCommandRunner);
        let _transport: Arc<dyn LatestVersionTransport> =
            Arc::new(crate::core::version_check::ReqwestLatestVersionTransport);
    }
}
