//! Port of `packages/coding-agent/src/modes/interactive/program-resume-reporter.ts`
//! @ pi v1.7.0 (`fb0fe823`).
//!
//! Tells the terminal how to resume the current session after the terminal
//! restarts (OSC 7577). Only created when the terminal supplied a token. The
//! terminal holds one command per process; it is replaced when the command
//! changes (new, resumed or forked session, first message written) and
//! cleared when the session has no file to resume or the user quits. Ending
//! rpi through the terminal (SIGHUP, SIGTERM) keeps it, because that is when
//! the terminal needs it.
//!
//! Intentional differences: none in behavior. The upstream reporter writes
//! through a `getTerminal()` callback; this port returns the sequence to
//! write (`Option<String>`) so the caller owns the terminal lock, and the
//! command is supplied by the caller per call (the interactive layer derives
//! it from the live session) instead of through a closure.

use rpi_tui::program_resume::{
    ProgramResumeCommand, ProgramResumeSender, format_program_resume, format_program_resume_clear,
};

/// `ProgramResumeReporter` (program-resume-reporter.ts:14-78).
#[derive(Debug)]
pub struct ProgramResumeReporter {
    token: String,
    /// The command the terminal holds for this process, as JSON. `None`
    /// when it holds none.
    reported: Option<String>,
}

impl ProgramResumeReporter {
    /// Only created when the terminal supplied a token
    /// (interactive-mode.ts:732-737 @ fb0fe823).
    pub fn new(token: String) -> Self {
        ProgramResumeReporter {
            token,
            reported: None,
        }
    }

    /// `report()` (program-resume-reporter.ts:32-36): report the current
    /// command if it changed since the last report. `None` = nothing to
    /// write.
    pub fn report(&mut self, command: Option<&ProgramResumeCommand>) -> Option<String> {
        let key = command_key(command);
        if key.as_ref() != self.reported.as_ref() {
            return Some(self.send(command));
        }
        None
    }

    /// `reportIfNone()` (program-resume-reporter.ts:42-46): report once the
    /// session gets a file to resume. No work while a command is reported:
    /// after that it only changes on a session switch, which calls
    /// [`Self::report`].
    pub fn report_if_none(&mut self, command: Option<&ProgramResumeCommand>) -> Option<String> {
        if self.reported.is_none() {
            return self.report(command);
        }
        None
    }

    /// `reportAgain()` (program-resume-reporter.ts:52-58): report the
    /// current command even if unchanged. A program that ran while rpi was
    /// suspended may have replaced rpi's command in a terminal that keeps
    /// only the latest one.
    pub fn report_again(&mut self, command: Option<&ProgramResumeCommand>) -> Option<String> {
        if command.is_some() || self.reported.is_some() {
            return Some(self.send(command));
        }
        None
    }

    /// `clear()` (program-resume-reporter.ts:61-63): remove the command
    /// because the user quit. `None` when the terminal holds none.
    pub fn clear(&mut self) -> Option<String> {
        if self.reported.is_some() {
            return Some(self.send(None));
        }
        None
    }

    /// Whether the terminal currently holds a command for this process.
    #[cfg(test)]
    pub fn is_reporting(&self) -> bool {
        self.reported.is_some()
    }

    /// `send()` (program-resume-reporter.ts:65-78): a command the protocol
    /// cannot carry is cleared, so the terminal does not resume an older one
    /// in its place.
    fn send(&mut self, command: Option<&ProgramResumeCommand>) -> String {
        let sender = ProgramResumeSender {
            token: self.token.clone(),
            pid: std::process::id(),
            time: unix_time_secs(),
        };
        let sequence = command
            .and_then(|command| format_program_resume(command, &sender))
            .unwrap_or_else(|| format_program_resume_clear(&sender));
        self.reported = command_key(command);
        sequence
    }
}

/// `JSON.stringify(command)` stand-in: a stable structural key of the
/// command (`None` when there is none).
fn command_key(command: Option<&ProgramResumeCommand>) -> Option<String> {
    command.map(|command| format!("{command:?}"))
}

/// `Math.floor(Date.now() / 1000)`.
fn unix_time_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(session: &str) -> ProgramResumeCommand {
        ProgramResumeCommand {
            argv: vec!["rpi".to_owned(), "--session".to_owned(), session.to_owned()],
            cwd: Some("/tmp/project".to_owned()),
        }
    }

    /// `argv=` encodes each argument separately (`encodeText`, base64) and
    /// joins them with commas; `rpi` is `cnBp`, `--session` `LS1zZXNzaW9u`.
    fn argv_pair(session: &str) -> String {
        use base64::Engine as _;
        format!(
            ":argv=cnBp,LS1zZXNzaW9u,{}",
            base64::engine::general_purpose::STANDARD.encode(session)
        )
    }

    #[test]
    fn reports_when_the_command_changes_and_skips_when_it_does_not() {
        let mut reporter = ProgramResumeReporter::new("token".to_owned());
        // No file yet: the terminal holds nothing, nothing is sent.
        assert_eq!(reporter.report(None), None);
        assert!(!reporter.is_reporting());

        let first = reporter
            .report(Some(&command("a")))
            .expect("first report writes a sequence");
        assert!(first.starts_with("\x1b]7577;pid="));
        assert!(first.contains(&argv_pair("a")), "{first}");
        assert!(first.contains(":cwd=L3RtcC9wcm9qZWN0"));
        assert!(first.ends_with("\x1b\\"));
        assert!(reporter.is_reporting());

        // Unchanged: silent.
        assert_eq!(reporter.report(Some(&command("a"))), None);
        assert_eq!(reporter.report_if_none(Some(&command("a"))), None);

        // Session switch: the new command replaces the old one.
        let second = reporter
            .report(Some(&command("b")))
            .expect("changed command is reported");
        assert!(second.contains(&argv_pair("b")), "{second}");
        assert_ne!(first, second);
    }

    #[test]
    fn report_if_none_works_only_until_a_command_is_reported() {
        let mut reporter = ProgramResumeReporter::new("token".to_owned());
        // Nothing reported yet and no command either: `report()` compares
        // `command && JSON.stringify(command)` with the held key, both
        // undefined — nothing is written (program-resume-reporter.ts:32-36).
        assert_eq!(reporter.report_if_none(None), None);
        assert_eq!(reporter.report(None), None);
        assert!(!reporter.is_reporting());
        // The session gets a file: reported once, then never again through
        // this entry point.
        assert!(reporter.report_if_none(Some(&command("a"))).is_some());
        assert!(reporter.is_reporting());
        assert_eq!(reporter.report_if_none(Some(&command("a"))), None);
    }

    #[test]
    fn report_again_repeats_the_command_after_a_suspend() {
        let mut reporter = ProgramResumeReporter::new("token".to_owned());
        assert_eq!(
            reporter.report_again(None),
            None,
            "nothing held, nothing to repeat"
        );
        let first = reporter.report(Some(&command("a"))).expect("report");
        let again = reporter
            .report_again(Some(&command("a")))
            .expect("unchanged command is reported again");
        assert!(again.contains(&argv_pair("a")), "{again}");
        assert!(again.starts_with("\x1b]7577;") && again.ends_with("\x1b\\"));
        let _ = first;
    }

    #[test]
    fn clear_removes_a_held_command_once() {
        let mut reporter = ProgramResumeReporter::new("token".to_owned());
        assert_eq!(reporter.clear(), None, "nothing held");
        reporter.report(Some(&command("a"))).expect("report");
        let clear = reporter.clear().expect("clear written");
        assert!(clear.contains(":clear=1:mac="));
        assert!(!reporter.is_reporting());
        assert_eq!(reporter.clear(), None, "idempotent");
    }

    /// A command the protocol cannot carry (relative program, control
    /// characters, over the limits) is cleared instead of reported, so the
    /// terminal does not resume an older command in its place.
    #[test]
    fn unreportable_command_is_cleared() {
        let mut reporter = ProgramResumeReporter::new("token".to_owned());
        let bad = ProgramResumeCommand {
            argv: vec!["./run.sh".to_owned()],
            cwd: None,
        };
        let sequence = reporter.report(Some(&bad)).expect("a sequence is written");
        assert!(sequence.contains(":clear=1:mac="), "{sequence}");
        // The key is recorded as if reported (upstream stores `command &&
        // JSON.stringify(command)`), so the same bad command is not re-sent.
        assert!(reporter.is_reporting());
        assert_eq!(reporter.report(Some(&bad)), None);
    }

    /// The report names this process and carries the spec's hex mac; the
    /// mac itself (plain SHA-256 of `body:token`) is covered by the
    /// `rpi_tui::program_resume` spec vectors.
    #[test]
    fn report_names_this_process_and_carries_a_hex_mac() {
        let mut reporter = ProgramResumeReporter::new("token".to_owned());
        let sequence = reporter.report(Some(&command("a"))).expect("report");
        let body_mac = sequence
            .trim_start_matches("\x1b]7577;")
            .trim_end_matches("\x1b\\");
        let (body, mac) = body_mac.rsplit_once(":mac=").expect("mac pair");
        assert!(body.starts_with(&format!("pid={}:time=", std::process::id())));
        assert_eq!(mac.len(), 64);
        assert!(mac.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
