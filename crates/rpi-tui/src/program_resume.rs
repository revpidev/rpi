//! Port of `packages/tui/src/program-resume.ts` @ pi v1.7.0 (`fb0fe823`).
//!
//! Program Resume Protocol (OSC 7577): a program tells the terminal which
//! command brings it back after the terminal restarts. Reports are
//! authenticated with a token the terminal puts in the environment, so
//! output that merely passes through the terminal (`cat`, logs, `ssh`)
//! cannot register commands.
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-resume>
//!
//! Intentional differences: none. `Buffer.byteLength` becomes [`str::len`],
//! `text.isWellFormed()` is implicit (Rust `String` is always well-formed
//! UTF-8), and node's `isAbsolute` is [`std::path::Path::is_absolute`].

use std::path::Path;

use base64::Engine as _;
use sha2::{Digest, Sha256};

/// The command a terminal runs to resume a program
/// (`ProgramResumeCommand`, program-resume.ts:9-14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramResumeCommand {
    /// Program and arguments. The program is a bare command name looked up
    /// on PATH, or an absolute path.
    pub argv: Vec<String>,
    /// Absolute working directory to resume in.
    pub cwd: Option<String>,
}

/// Who sends a report (`ProgramResumeSender`, program-resume.ts:17-21).
/// `time` is in seconds since the Unix epoch; terminals ignore reports far
/// from their clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramResumeSender {
    pub token: String,
    pub pid: u32,
    pub time: u64,
}

/// Environment variable through which the terminal hands its token to the
/// first process (`PROGRAM_RESUME_TOKEN_ENV`, program-resume.ts:24). The
/// name is the protocol's, not rpi's (it is set by the terminal).
pub const PROGRAM_RESUME_TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Remove the token from `env` and return it (`takeProgramResumeToken`,
/// program-resume.ts:30-35). A program that reports must not pass the token
/// on: a child that kept it could replace the parent's command or, if it
/// runs with fewer rights, register one that later runs with the user's
/// full rights. A missing or empty token means "no support" (`None`).
pub fn take_program_resume_token(
    env: &mut std::collections::HashMap<String, String>,
) -> Option<String> {
    match env.remove(PROGRAM_RESUME_TOKEN_ENV) {
        Some(token) if !token.is_empty() => Some(token),
        _ => None,
    }
}

// The process-environment form (`takeProgramResumeToken()` on `process.env`)
// lives with rpi's other environment writers
// (`crate::core::environment::take_program_resume_token`): `std::env::remove_var`
// is `unsafe` in edition 2024 and rpi confines those calls to one audited
// place.

/// Limits every terminal accepts (`MAX_SEQUENCE_BYTES`,
/// `MAX_ARGV_ELEMENTS`, program-resume.ts:38-39). Longer reports may be
/// ignored, which would leave an older command in place.
pub const MAX_SEQUENCE_BYTES: usize = 2048;
pub const MAX_ARGV_ELEMENTS: usize = 64;

/// Encode a report of `command` (`formatProgramResume`,
/// program-resume.ts:46-52). Returns `None` when the protocol cannot carry
/// the command (control characters, a relative program or cwd, or over the
/// limits); the caller then sends [`format_program_resume_clear`] so the
/// terminal does not resume an older command in its place.
pub fn format_program_resume(
    command: &ProgramResumeCommand,
    sender: &ProgramResumeSender,
) -> Option<String> {
    if !is_reportable_command(command) {
        return None;
    }
    let mut pairs = vec![format!(
        "argv={}",
        command
            .argv
            .iter()
            .map(|arg| encode_text(arg))
            .collect::<Vec<_>>()
            .join(",")
    )];
    if let Some(cwd) = &command.cwd {
        pairs.push(format!("cwd={}", encode_text(cwd)));
    }
    let sequence = format_report(&pairs, sender);
    if sequence.len() <= MAX_SEQUENCE_BYTES {
        Some(sequence)
    } else {
        None
    }
}

/// Encode a report that removes the sender's command, for example when the
/// user quits the program (`formatProgramResumeClear`,
/// program-resume.ts:55-57).
pub fn format_program_resume_clear(sender: &ProgramResumeSender) -> String {
    format_report(&["clear=1".to_owned()], sender)
}

fn format_report(pairs: &[String], sender: &ProgramResumeSender) -> String {
    let mut body_parts = vec![
        format!("pid={}", sender.pid),
        format!("time={}", sender.time),
    ];
    body_parts.extend(pairs.iter().cloned());
    let body = body_parts.join(":");
    // Plain SHA-256 with the token last, not an HMAC: the spec chose it so
    // shell scripts can report with sha256sum.
    let mac = Sha256::digest(format!("{body}:{}", sender.token).as_bytes());
    let mac_hex: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("\x1b]7577;{body}:mac={mac_hex}\x1b\\")
}

/// `CONTROL_CHARACTER` (program-resume.ts:68).
fn is_reportable_text(text: &str) -> bool {
    !text
        .chars()
        .any(|c| ('\u{0}'..='\u{1f}').contains(&c) || ('\u{7f}'..='\u{9f}').contains(&c))
}

/// `isReportableCommand` (program-resume.ts:74-82).
fn is_reportable_command(command: &ProgramResumeCommand) -> bool {
    let Some(program) = command.argv.first() else {
        return false;
    };
    if command.argv.len() > MAX_ARGV_ELEMENTS {
        return false;
    }
    let is_bare_name =
        !program.is_empty() && !program.starts_with('-') && !program.contains(['\\', '/']);
    if !is_bare_name && !Path::new(program).is_absolute() {
        return false;
    }
    if let Some(cwd) = &command.cwd
        && !(Path::new(cwd).is_absolute() && is_reportable_text(cwd))
    {
        return false;
    }
    command.argv.iter().all(|arg| is_reportable_text(arg))
}

fn encode_text(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Token, pid and time of the examples in the spec, whose mac values are
    // the real hashes (test/program-resume.test.ts).
    fn sender() -> ProgramResumeSender {
        ProgramResumeSender {
            token: "dummy-token-replace-me".to_owned(),
            pid: 74877,
            time: 1_795_543_200,
        }
    }

    fn command(argv: &[&str], cwd: Option<&str>) -> ProgramResumeCommand {
        ProgramResumeCommand {
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            cwd: cwd.map(str::to_owned),
        }
    }

    #[test]
    fn matches_the_specs_neovim_example() {
        assert_eq!(
            format_program_resume(
                &command(
                    &["nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim"],
                    None
                ),
                &sender()
            ),
            Some("\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\".to_owned())
        );
    }

    #[test]
    fn matches_the_specs_lazygit_example_with_a_cwd() {
        assert_eq!(
            format_program_resume(
                &command(&["lazygit"], Some("/home/user/src/project")),
                &sender()
            ),
            Some("\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\".to_owned())
        );
    }

    #[test]
    fn matches_the_specs_wrapper_example() {
        let sender = ProgramResumeSender {
            pid: 90412,
            ..sender()
        };
        assert_eq!(
            format_program_resume(&command(&["resume-wrap", "ssh", "devbox"], None), &sender),
            Some("\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\".to_owned())
        );
    }

    #[test]
    fn keeps_empty_arguments_after_the_program() {
        let report = format_program_resume(&command(&["pi", ""], None), &sender())
            .expect("empty argument is reportable");
        assert!(report.contains(":argv=cGk=,:mac="), "{report}");
    }

    #[test]
    fn returns_none_for_commands_the_protocol_cannot_carry() {
        let unreportable = vec![
            command(&[], None),
            command(&[""], None),
            command(&["./run.sh"], None),
            command(&["bin/pi"], None),
            command(&["-pi"], None),
            command(&["pi", "line\nbreak"], None),
            command(&["pi", "c1\u{9b}control"], None),
            command(&["pi"], Some("project")),
            command(&["pi"], Some("/tmp/\x1b")),
            ProgramResumeCommand {
                argv: std::iter::once("pi".to_owned())
                    .chain(std::iter::repeat_n("x".to_owned(), 64))
                    .collect(),
                cwd: None,
            },
            ProgramResumeCommand {
                argv: vec!["pi".to_owned(), "x".repeat(2048)],
                cwd: None,
            },
        ];
        for entry in unreportable {
            assert_eq!(format_program_resume(&entry, &sender()), None, "{entry:?}");
        }
        assert!(
            format_program_resume(&command(&["/usr/local/bin/pi"], Some("/")), &sender()).is_some()
        );
    }

    #[test]
    fn matches_the_specs_neovim_clear_example() {
        assert_eq!(
            format_program_resume_clear(&sender()),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn take_returns_the_token_and_removes_it_from_the_environment() {
        let mut env = std::collections::HashMap::new();
        env.insert("OSC7577_TOKEN".to_owned(), "abc".to_owned());
        env.insert("PATH".to_owned(), "/bin".to_owned());
        assert_eq!(take_program_resume_token(&mut env).as_deref(), Some("abc"));
        assert_eq!(env.len(), 1);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn take_treats_a_missing_or_empty_token_as_no_support() {
        let mut env = std::collections::HashMap::new();
        env.insert("OSC7577_TOKEN".to_owned(), String::new());
        assert_eq!(take_program_resume_token(&mut env), None);
        assert!(env.is_empty());
        let mut env = std::collections::HashMap::new();
        assert_eq!(take_program_resume_token(&mut env), None);
    }
}
