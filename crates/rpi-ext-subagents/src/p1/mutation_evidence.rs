//! Tracked-file mutation evidence for the timeout recovery summary
//! (V110-04 R110-S05, #3287).
//!
//! Port of pi-subagents `src/runs/shared/mutation-evidence.ts` @ f8248a7d
//! (v0.90.0): the launch-time snapshot of dirty tracked files with
//! their diff fingerprints, the post-run evidence of what the child changed,
//! and `buildTimeoutRecoverySummary` — the lines a timed-out or stopped
//! child leaves for the parent/operator. Git's option reference, which it
//! prints after an error, must never reach the summary: a cwd outside Git
//! reads `changed tracked files: unavailable (not a Git work tree)` (#3287).
//!
//! V110-11 completes the port (TE-D57): the summary's `requested report`
//! status follows the run's requested report exactly as
//! `execution.ts:1650-1654` computes it — a `file-only` output file compared
//! with its pre-launch snapshot (`single-output.ts`
//! `captureSingleOutputSnapshot` / `hasSingleOutputChangedSinceSnapshot`), or
//! whether a structured-output child called `structured_output`.
//!
//! Intentional differences: the large-diff file-hash fallback and the
//! remote-machine placeholders are [N/A-struct] (rpi has no placed children);
//! only tracked files count (`trackedOnly`), like upstream.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// `CHANGED_FILES_ARGS` (mutation-evidence.ts:14-18): `--no-ext-diff` keeps
/// textconv/diff drivers from running; `-z` keeps unusual file names intact.
const CHANGED_FILES_ARGS: [&str; 6] = ["diff", "--no-ext-diff", "--name-only", "-z", "HEAD", "--"];
/// `MAX_TIMEOUT_FILES` (mutation-evidence.ts): files listed in the summary.
const MAX_TIMEOUT_FILES: usize = 10;

/// `TrackedMutationSnapshot`: the dirty tracked files at launch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackedMutationSnapshot {
    pub cwd: PathBuf,
    pub dirty_files: Vec<String>,
    /// sha256 of each dirty file's `git diff HEAD -- <file>` at launch.
    pub fingerprints: std::collections::BTreeMap<String, String>,
    pub truncated: bool,
    pub unavailable: Option<String>,
}

/// `TrackedMutationEvidence`: what changed between the snapshot and the end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackedMutationEvidence {
    pub changed_files: Vec<String>,
    pub attempted_mutation: bool,
    pub truncated: bool,
    pub unavailable: Option<String>,
}

/// `TimeoutRecoverySummary`: the bounded routing evidence plus its text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeoutRecoverySummary {
    pub termination: &'static str,
    pub changed_files: Vec<String>,
    pub truncated: bool,
    pub recovery_needed: bool,
    pub report_status: &'static str,
    pub current_tool: Option<String>,
    pub current_tool_args: Option<String>,
    pub current_path: Option<String>,
    pub session_file: Option<String>,
    pub warning: &'static str,
    pub message: String,
}

/// Inputs of [`build_timeout_recovery_summary`].
#[derive(Debug, Clone, Default)]
pub struct TimeoutRecoveryInput {
    pub termination: &'static str,
    pub evidence: TrackedMutationEvidence,
    /// `None` = no requested report (inline runs); `Some(true)` = a required
    /// output file was not written.
    pub required_output_missing: Option<bool>,
    pub current_tool: Option<String>,
    pub current_tool_args: Option<String>,
    pub current_path: Option<String>,
    pub session_file: Option<String>,
    pub transcript_path: Option<String>,
    pub output_artifact_path: Option<String>,
    pub metadata_artifact_path: Option<String>,
}

/// `SingleOutputSnapshot` (single-output.ts:17-22): the declared output
/// file's identity before the child started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleOutputSnapshot {
    pub exists: bool,
    pub modified: Option<std::time::SystemTime>,
    pub size: Option<u64>,
    /// A stat error other than "missing": no change status can be reported.
    pub error: Option<String>,
}

/// `captureSingleOutputSnapshot` (single-output.ts:266-273).
pub fn capture_single_output_snapshot(path: &Path) -> SingleOutputSnapshot {
    match std::fs::metadata(path) {
        Ok(metadata) => SingleOutputSnapshot {
            exists: true,
            modified: metadata.modified().ok(),
            size: Some(metadata.len()),
            error: None,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SingleOutputSnapshot {
            exists: false,
            modified: None,
            size: None,
            error: None,
        },
        Err(error) => SingleOutputSnapshot {
            exists: false,
            modified: None,
            size: None,
            error: Some(error.to_string()),
        },
    }
}

/// `hasSingleOutputChangedSinceSnapshot` (single-output.ts:278-299): the
/// file changed when it did not exist before, or its mtime or size differs.
/// A file missing now is no change. `None` is upstream's `undefined` — the
/// snapshot or the current stat carries an error, so nothing can be stated.
/// Without a snapshot (`before` is `None`) upstream reads `!undefined?.exists`
/// as changed; rpi reports no status instead — no caller builds an
/// [`RequestedReport::OutputFile`] without a snapshot.
pub fn has_single_output_changed_since_snapshot(
    path: &Path,
    before: Option<&SingleOutputSnapshot>,
) -> Option<bool> {
    let before = before?;
    if before.error.is_some() {
        return None;
    }
    match std::fs::metadata(path) {
        Ok(metadata) => Some(
            !before.exists
                || metadata.modified().ok() != before.modified
                || Some(metadata.len()) != before.size,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// The run's requested report as far as a timeout's recovery summary can
/// observe it (execution.ts:1650-1654).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedReport {
    /// `outputMode: "file-only"` with a declared output path; `before` is the
    /// pre-launch snapshot.
    OutputFile {
        path: PathBuf,
        before: Option<SingleOutputSnapshot>,
    },
    /// A structured-output run (`options.structuredOutput`).
    StructuredOutput,
}

impl RequestedReport {
    /// `requiredOutputMissing` for [`build_timeout_recovery_summary`]:
    /// `None` when no status can be stated.
    pub fn required_output_missing(&self, structured_output_called: bool) -> Option<bool> {
        match self {
            Self::OutputFile { path, before } => {
                has_single_output_changed_since_snapshot(path, before.as_ref())
                    .map(|changed| !changed)
            }
            Self::StructuredOutput => Some(!structured_output_called),
        }
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(output.stdout)
}

/// `gitFailureReason` (mutation-evidence.ts:52-57): "not a Git work tree"
/// for a non-repository cwd, else the first stderr line, else "git failed".
fn git_failure_reason(error: &str) -> String {
    if error.to_ascii_lowercase().contains("not a git repository") {
        return "not a Git work tree".to_string();
    }
    error
        .split('\n')
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("git failed")
        .to_string()
}

/// `changedTrackedFiles`: NUL-separated paths; more than `MAX_TIMEOUT_FILES`
/// marks the list truncated.
fn changed_tracked_files(output: &[u8]) -> (Vec<String>, bool) {
    let text = String::from_utf8_lossy(output);
    let paths: Vec<String> = text
        .split('\0')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    let truncated = paths.len() > MAX_TIMEOUT_FILES;
    (paths, truncated)
}

/// sha256 of the file's diff against HEAD (upstream `fingerprintPath`).
fn fingerprint_path(cwd: &Path, relative_path: &str) -> Option<String> {
    let diff = run_git(
        cwd,
        &[
            "diff",
            "--no-ext-diff",
            "--binary",
            "HEAD",
            "--",
            relative_path,
        ],
    )
    .ok()?;
    let digest = Sha256::digest(diff);
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// `snapshotTrackedMutations` (mutation-evidence.ts:104-114).
pub fn snapshot_tracked_mutations(cwd: &Path) -> TrackedMutationSnapshot {
    let mut snapshot = TrackedMutationSnapshot {
        cwd: cwd.to_path_buf(),
        ..Default::default()
    };
    let output = match run_git(cwd, &CHANGED_FILES_ARGS) {
        Ok(output) => output,
        Err(error) => {
            snapshot.unavailable = Some(git_failure_reason(&error));
            return snapshot;
        }
    };
    let (dirty_files, truncated) = changed_tracked_files(&output);
    snapshot.truncated = truncated;
    for file in &dirty_files {
        if let Some(digest) = fingerprint_path(cwd, file) {
            snapshot.fingerprints.insert(file.clone(), digest);
        }
    }
    snapshot.dirty_files = dirty_files;
    snapshot
}

/// `collectTrackedMutationEvidence` (mutation-evidence.ts:141-170): files
/// dirty now that were not dirty at launch, plus launch-dirty files whose
/// diff fingerprint moved.
pub fn collect_tracked_mutation_evidence(
    snapshot: &TrackedMutationSnapshot,
    cwd: &Path,
) -> TrackedMutationEvidence {
    if let Some(reason) = &snapshot.unavailable {
        return TrackedMutationEvidence {
            unavailable: Some(reason.clone()),
            ..Default::default()
        };
    }
    let output = match run_git(cwd, &CHANGED_FILES_ARGS) {
        Ok(output) => output,
        Err(error) => {
            return TrackedMutationEvidence {
                unavailable: Some(git_failure_reason(&error)),
                ..Default::default()
            };
        }
    };
    let (current, current_truncated) = changed_tracked_files(&output);
    let mut candidates: std::collections::BTreeSet<String> =
        snapshot.dirty_files.iter().cloned().collect();
    candidates.extend(current.iter().cloned());
    let mut changed_files = Vec::new();
    for file in candidates {
        match snapshot.fingerprints.get(&file) {
            None => {
                if !snapshot.truncated {
                    changed_files.push(file);
                }
            }
            Some(before) => {
                if fingerprint_path(cwd, &file).is_none_or(|now| now != *before) {
                    changed_files.push(file);
                }
            }
        }
    }
    changed_files.sort();
    TrackedMutationEvidence {
        attempted_mutation: !changed_files.is_empty(),
        truncated: snapshot.truncated || current_truncated,
        changed_files,
        unavailable: None,
    }
}

/// `formatPathList` (mutation-evidence.ts:172-176).
fn format_path_list(paths: &[String]) -> String {
    if paths.is_empty() {
        return "none".to_string();
    }
    let shown = paths
        .iter()
        .take(MAX_TIMEOUT_FILES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > MAX_TIMEOUT_FILES {
        format!("{shown}, ... ({} more)", paths.len() - MAX_TIMEOUT_FILES)
    } else {
        shown
    }
}

/// `buildTimeoutRecoverySummary` (mutation-evidence.ts:224-262).
pub fn build_timeout_recovery_summary(input: TimeoutRecoveryInput) -> TimeoutRecoverySummary {
    let warning = "Inspect partial changes before retrying or resuming the child.";
    let changed_files: Vec<String> = input
        .evidence
        .changed_files
        .iter()
        .take(MAX_TIMEOUT_FILES)
        .cloned()
        .collect();
    let report_status = match input.required_output_missing {
        Some(true) => "missing",
        Some(false) => "written",
        None => "not-requested",
    };
    let recovery_needed = input.termination == "timed-out"
        && report_status == "missing"
        && !input.evidence.changed_files.is_empty();
    let changed = match &input.evidence.unavailable {
        Some(reason) => format!("unavailable ({reason})"),
        None => format_path_list(&input.evidence.changed_files),
    };
    let mut lines = vec![
        "Recovery summary:".to_string(),
        format!("- termination: {}", input.termination),
        format!("- changed tracked files: {changed}"),
    ];
    if input.required_output_missing.is_some() {
        lines.push(format!("- requested report: {report_status}"));
    }
    if recovery_needed {
        lines.push(
            "- Recovery needed: review the diff and artifacts before resuming or launching dependent stages."
                .to_string(),
        );
    }
    if let Some(tool) = &input.current_tool {
        lines.push(match &input.current_tool_args {
            Some(args) => format!("- active tool: {tool} — {args}"),
            None => format!("- active tool: {tool}"),
        });
    }
    if let Some(path) = &input.current_path {
        lines.push(format!("- active path: {path}"));
    }
    if let Some(file) = &input.session_file {
        lines.push(format!("- session file: {file}"));
    }
    if let Some(path) = &input.transcript_path {
        lines.push(format!("- transcript: {path}"));
    }
    if let Some(path) = &input.output_artifact_path {
        lines.push(format!("- output artifact: {path}"));
    }
    if let Some(path) = &input.metadata_artifact_path {
        lines.push(format!("- metadata artifact: {path}"));
    }
    lines.push(format!("Warning: {warning}"));
    TimeoutRecoverySummary {
        termination: input.termination,
        truncated: input.evidence.truncated
            || input.evidence.changed_files.len() > changed_files.len(),
        recovery_needed,
        report_status,
        current_tool: input.current_tool,
        current_tool_args: input.current_tool_args,
        current_path: input.current_path,
        session_file: input.session_file,
        warning,
        changed_files,
        message: lines.join("\n"),
    }
}

/// The timeout output shape of `execution.ts:1661-1665`: the timeout cause,
/// the recovery summary, then any partial output.
pub fn format_timeout_output(
    cause: &str,
    summary: &TimeoutRecoverySummary,
    partial: &str,
) -> String {
    if partial.trim().is_empty() {
        format!("{cause}\n\n{}", summary.message)
    } else {
        format!(
            "{cause}\n\n{}\n\nPartial output before timeout:\n{partial}",
            summary.message
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// Upstream mutation-evidence.test.ts "reports a cwd outside Git in one
    /// line instead of git's usage text" (R110-S05, #3287).
    #[test]
    fn non_git_cwd_reads_unavailable_in_one_line() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-mut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        let snapshot = snapshot_tracked_mutations(&dir.join("plain"));
        assert_eq!(snapshot.unavailable.as_deref(), Some("not a Git work tree"));
        let evidence = collect_tracked_mutation_evidence(&snapshot, &dir.join("plain"));
        assert_eq!(evidence.unavailable.as_deref(), Some("not a Git work tree"));
        assert!(!evidence.attempted_mutation);
        let summary = build_timeout_recovery_summary(TimeoutRecoveryInput {
            termination: "timed-out",
            evidence,
            current_tool: Some("bash".to_string()),
            current_tool_args: Some("cargo build".to_string()),
            ..Default::default()
        });
        assert_eq!(
            summary.message,
            "Recovery summary:\n- termination: timed-out\n- changed tracked files: unavailable (not a Git work tree)\n- active tool: bash — cargo build\nWarning: Inspect partial changes before retrying or resuming the child."
        );
        assert!(
            !summary.message.contains("usage: git"),
            "{}",
            summary.message
        );
        assert!(
            !summary.message.contains("Not a git repository"),
            "{}",
            summary.message
        );
        let text = format_timeout_output("Subagent timed out after 1000ms.", &summary, "");
        assert_eq!(
            text,
            "Subagent timed out after 1000ms.\n\nRecovery summary:\n- termination: timed-out\n- changed tracked files: unavailable (not a Git work tree)\n- active tool: bash — cargo build\nWarning: Inspect partial changes before retrying or resuming the child."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stopped child in a non-Git cwd reads the same one-line note with
    /// the `stopped` termination.
    #[test]
    fn stopped_termination_reads_the_same_note() {
        let summary = build_timeout_recovery_summary(TimeoutRecoveryInput {
            termination: "stopped",
            evidence: TrackedMutationEvidence {
                unavailable: Some("not a Git work tree".to_string()),
                ..Default::default()
            },
            session_file: Some("/tmp/s/child.jsonl".to_string()),
            ..Default::default()
        });
        assert_eq!(
            summary.message,
            "Recovery summary:\n- termination: stopped\n- changed tracked files: unavailable (not a Git work tree)\n- session file: /tmp/s/child.jsonl\nWarning: Inspect partial changes before retrying or resuming the child."
        );
    }

    /// TE-D57 completion (single-output.ts:266-299): the pre-launch snapshot
    /// and the change detection behind `requested report`.
    #[test]
    fn output_file_change_detection_follows_upstream() {
        let scratch = crate::test_support::ScratchDir::new("te57-snapshot");
        let path = scratch.join("report.md");
        // Missing before the launch: still missing is no change, created is.
        let before = capture_single_output_snapshot(&path);
        assert_eq!(
            before,
            SingleOutputSnapshot {
                exists: false,
                modified: None,
                size: None,
                error: None
            }
        );
        assert_eq!(
            has_single_output_changed_since_snapshot(&path, Some(&before)),
            Some(false)
        );
        std::fs::write(&path, "v1").unwrap();
        assert_eq!(
            has_single_output_changed_since_snapshot(&path, Some(&before)),
            Some(true)
        );
        // Present before the launch: untouched is no change, a rewrite is.
        let before = capture_single_output_snapshot(&path);
        assert!(before.exists && before.size == Some(2));
        assert_eq!(
            has_single_output_changed_since_snapshot(&path, Some(&before)),
            Some(false)
        );
        std::fs::write(&path, "v2-longer").unwrap();
        assert_eq!(
            has_single_output_changed_since_snapshot(&path, Some(&before)),
            Some(true)
        );
        // Removed meanwhile is no change; without a snapshot there is no
        // status, and neither with a snapshot that carries an error.
        let before = capture_single_output_snapshot(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            has_single_output_changed_since_snapshot(&path, Some(&before)),
            Some(false)
        );
        assert_eq!(has_single_output_changed_since_snapshot(&path, None), None);
        let errored = SingleOutputSnapshot {
            exists: false,
            modified: None,
            size: None,
            error: Some("EACCES: permission denied".to_string()),
        };
        assert_eq!(
            has_single_output_changed_since_snapshot(&path, Some(&errored)),
            None
        );
        assert_eq!(
            RequestedReport::OutputFile {
                path: path.clone(),
                before: Some(errored)
            }
            .required_output_missing(true),
            None
        );
        assert_eq!(
            RequestedReport::StructuredOutput.required_output_missing(false),
            Some(true)
        );
        assert_eq!(
            RequestedReport::StructuredOutput.required_output_missing(true),
            Some(false)
        );
    }

    /// TE-D57 completion (execution.ts:1655-1660): the transcript and
    /// artifact lines sit between the session file and the warning.
    #[test]
    fn summary_names_transcript_and_artifact_lines() {
        let summary = build_timeout_recovery_summary(TimeoutRecoveryInput {
            termination: "timed-out",
            evidence: TrackedMutationEvidence::default(),
            required_output_missing: Some(false),
            transcript_path: Some("/a/t.jsonl".to_string()),
            output_artifact_path: Some("/a/o.md".to_string()),
            metadata_artifact_path: Some("/a/m.json".to_string()),
            ..Default::default()
        });
        assert_eq!(
            summary.message,
            "Recovery summary:\n- termination: timed-out\n- changed tracked files: none\n- requested report: written\n- transcript: /a/t.jsonl\n- output artifact: /a/o.md\n- metadata artifact: /a/m.json\nWarning: Inspect partial changes before retrying or resuming the child."
        );
        assert!(!summary.recovery_needed);
        assert_eq!(summary.report_status, "written");
    }

    /// Snapshot → child changes → evidence lists the touched files; a clean
    /// run lists none; a timed-out dirty run with a missing report flags
    /// recovery.
    #[test]
    fn evidence_lists_files_changed_since_the_snapshot() {
        if !git_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rpi-sub-mut-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| run_git(&repo, args).unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("base.txt"), "base").unwrap();
        std::fs::write(repo.join("pre.txt"), "pre").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        // The parent already had one dirty file before the launch.
        std::fs::write(repo.join("pre.txt"), "pre-dirty").unwrap();
        let snapshot = snapshot_tracked_mutations(&repo);
        assert_eq!(snapshot.unavailable, None);
        assert_eq!(snapshot.dirty_files, vec!["pre.txt".to_string()]);
        // Nothing changed → no evidence.
        let evidence = collect_tracked_mutation_evidence(&snapshot, &repo);
        assert_eq!(evidence.changed_files, Vec::<String>::new());
        assert!(!evidence.attempted_mutation);
        // The child edits a new tracked file and the pre-dirty one.
        std::fs::write(repo.join("child.txt"), "child").unwrap();
        git(&["add", "-N", "child.txt"]);
        std::fs::write(repo.join("pre.txt"), "pre-dirty-more").unwrap();
        let evidence = collect_tracked_mutation_evidence(&snapshot, &repo);
        assert_eq!(
            evidence.changed_files,
            vec!["child.txt".to_string(), "pre.txt".to_string()]
        );
        assert!(evidence.attempted_mutation);
        let summary = build_timeout_recovery_summary(TimeoutRecoveryInput {
            termination: "timed-out",
            evidence: evidence.clone(),
            required_output_missing: Some(true),
            current_tool: Some("edit".to_string()),
            current_path: Some("/repo/child.txt".to_string()),
            ..Default::default()
        });
        assert_eq!(
            summary.message,
            "Recovery summary:\n- termination: timed-out\n- changed tracked files: child.txt, pre.txt\n- requested report: missing\n- Recovery needed: review the diff and artifacts before resuming or launching dependent stages.\n- active tool: edit\n- active path: /repo/child.txt\nWarning: Inspect partial changes before retrying or resuming the child."
        );
        assert!(summary.recovery_needed);
        assert_eq!(summary.report_status, "missing");
        // Partial output follows the summary.
        let text = format_timeout_output("Subagent timed out after 5ms.", &summary, "half done");
        assert!(
            text.ends_with("\n\nPartial output before timeout:\nhalf done"),
            "{text}"
        );
        // Path list bound.
        let many: Vec<String> = (0..12).map(|i| format!("f{i}.txt")).collect();
        assert_eq!(
            format_path_list(&many),
            "f0.txt, f1.txt, f2.txt, f3.txt, f4.txt, f5.txt, f6.txt, f7.txt, f8.txt, f9.txt, ... (2 more)"
        );
        assert_eq!(format_path_list(&[]), "none");
        // The other git failure reason: the first stderr line, never the
        // option reference.
        assert_eq!(
            git_failure_reason("fatal: bad revision 'HEAD'\nusage: git diff [<options>]"),
            "fatal: bad revision 'HEAD'"
        );
        assert_eq!(git_failure_reason(""), "git failed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
