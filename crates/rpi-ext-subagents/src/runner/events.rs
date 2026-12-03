//! Child stdout/stderr stream protocol: bounded line reader, oversized-line
//! projection, stderr tail, event extraction and final-output selection
//! (FR-P0-06).
//!
//! Port of pi-subagents `src/runs/shared/child-protocol.ts` @ v0.48.0
//! (56f97234) plus `getFinalOutput` / `truncateOutput` from
//! `src/shared/types.ts` / `utils.ts` and the `message_end` handling from
//! `execution.ts` processLine (848-1007).
//!
//! Intentional differences: none in the protocol limits or parsing rules.

use serde_json::{Value, json};

pub const MAX_CHILD_PENDING_LINE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CHILD_STDERR_BYTES: usize = 128 * 1024;
const MAX_PROTOCOL_DIAGNOSTIC_BYTES: usize = 4096;
const MAX_PROJECTED_JSON_DEPTH: usize = 256;

/// `DEFAULT_MAX_OUTPUT` (types.ts:1953-1956).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 200 * 1024;
pub const DEFAULT_MAX_OUTPUT_LINES: usize = 5000;

#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolOutputLimit {
    pub code: &'static str,
    pub stream: &'static str,
    pub limit_bytes: usize,
    pub observed_bytes: usize,
    pub diagnostic_prefix: String,
    pub diagnostic_tail: String,
}

impl ProtocolOutputLimit {
    /// `formatProtocolOutputLimit` (child-protocol.ts:240-242).
    pub fn message(&self) -> String {
        format!(
            "{}: child {} line exceeded {} bytes (observed at least {} bytes without a newline).",
            self.code, self.stream, self.limit_bytes, self.observed_bytes
        )
    }
}

/// `createBoundedByteTail` (child-protocol.ts:377-392): ring buffer keeping
/// the last `max_bytes` with a UTF-8-safe left boundary.
#[derive(Debug)]
pub struct BoundedByteTail {
    tail: Vec<u8>,
    max_bytes: usize,
}

impl BoundedByteTail {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            tail: Vec::new(),
            max_bytes,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.tail.extend_from_slice(chunk);
        if self.tail.len() > self.max_bytes {
            let mut start = self.tail.len() - self.max_bytes;
            while start < self.tail.len() && (self.tail[start] & 0xc0) == 0x80 {
                start += 1;
            }
            self.tail.drain(..start);
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.tail).to_string()
    }

    #[allow(dead_code)] // upstream API surface; exercised in tests
    pub fn byte_length(&self) -> usize {
        self.tail.len()
    }
}

/// Child lifecycle action (`projectChildLifecycle`,
/// child-protocol.ts:396-401).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChildLifecycleAction {
    StartDrain,
    CancelDrain,
    #[default]
    None,
}

/// Drain/lifecycle flags shared by the event parser and the runner's
/// terminal-drain task. Ported from `ChildLifecycleState`
/// (`runs/shared/child-lifecycle.ts` @ 3a63e0ad): a compaction retry cancels
/// the drain; an agent restart clears it; a post-final compaction keeps the
/// base upstream `compactionAfterFinalOpen` behavior (the drain waits for the
/// compaction to finish before restarting its grace window).
#[derive(Debug, Clone, Copy, Default)]
pub struct ChildLifecycleState {
    /// A retrying `compaction_end` is in flight; `agent_settled` must not
    /// start the drain while this is true.
    pub compaction_retry_active: bool,
    /// The child produced a clean terminal assistant stop. A following
    /// non-retrying `agent_end` re-arms the drain instead of cancelling it.
    pub clean_terminal_stop_received: bool,
    /// The runner's terminal-drain ladder is armed.
    pub drain_armed: bool,
    /// Wall-clock millisecond timestamp of the last drain arm/re-arm. The
    /// drain task measures its 1s grace from here.
    pub drain_armed_at: Option<u64>,
    /// A compaction started after the terminal event; the drain must wait for
    /// `compaction_end` before its grace window can expire.
    pub compaction_after_final_open: bool,
    /// The drain ladder had to signal the child after a clean terminal
    /// assistant stop / `agent_settled` (execution.ts:1375
    /// `forcedDrainAfterFinalSuccess`). The terminal classification then
    /// reports exit 0 and no process signal; without this, SIGTERM (the rpi
    /// child exits 143) read as a failed run.
    pub forced_drain_after_final_success: bool,
}

pub fn project_child_lifecycle(
    event_type: Option<&str>,
    will_retry: bool,
    terminal_assistant_stop: bool,
    state: &mut ChildLifecycleState,
    now_ms: u64,
) -> ChildLifecycleAction {
    if event_type == Some("compaction_end") {
        state.compaction_retry_active = will_retry;
        let after_final = state.compaction_after_final_open;
        state.compaction_after_final_open = false;
        if will_retry {
            state.drain_armed = false;
            return ChildLifecycleAction::CancelDrain;
        }
        if after_final && state.drain_armed {
            // Upstream clears the timers and calls startFinalDrain again: the
            // 1s grace restarts after the compaction ended.
            state.drain_armed_at = Some(now_ms);
            return ChildLifecycleAction::StartDrain;
        }
        return ChildLifecycleAction::None;
    }
    if matches!(
        event_type,
        Some("agent_start" | "auto_retry_start" | "turn_start")
    ) {
        state.compaction_retry_active = false;
        state.clean_terminal_stop_received = false;
        state.drain_armed = false;
        state.compaction_after_final_open = false;
        state.forced_drain_after_final_success = false;
        return ChildLifecycleAction::CancelDrain;
    }
    if event_type == Some("agent_end") {
        if !will_retry {
            state.compaction_retry_active = false;
        }
        if will_retry {
            state.drain_armed = false;
            state.compaction_after_final_open = false;
            return ChildLifecycleAction::CancelDrain;
        }
        if state.clean_terminal_stop_received {
            // Pi may not emit `agent_settled` after a clean final stop; the
            // non-retrying agent_end re-arms the drain instead of cancelling.
            state.drain_armed = true;
            state.drain_armed_at = Some(now_ms);
            return ChildLifecycleAction::StartDrain;
        }
        state.drain_armed = false;
        state.compaction_after_final_open = false;
        return ChildLifecycleAction::CancelDrain;
    }
    if event_type == Some("agent_settled") {
        if state.compaction_retry_active {
            return ChildLifecycleAction::None;
        }
        state.drain_armed = true;
        state.drain_armed_at = Some(now_ms);
        return ChildLifecycleAction::StartDrain;
    }
    if terminal_assistant_stop {
        state.clean_terminal_stop_received = true;
        state.compaction_retry_active = false;
        state.drain_armed = true;
        state.drain_armed_at = Some(now_ms);
        return ChildLifecycleAction::StartDrain;
    }
    ChildLifecycleAction::None
}

/// Streaming JSON state machine that recovers `type`/`willRetry` from an
/// oversized `turn_end`/`agent_end` aggregate line
/// (`createPiAggregateProjection`, child-protocol.ts:30-224). Ported
/// character-for-character: the acceptance of a line is decided by the same
/// JSON grammar constraints.
struct AggregateProjection {
    stack: Vec<Container>,
    root_ended: bool,
    token: Option<Token>,
    valid: bool,
    event_type: Option<String>,
    will_retry: Option<bool>,
    pending_string: Option<PendingString>,
    /// Object key of the top container (JS stores it on the container).
    top_key: Option<String>,
    /// Incomplete UTF-8 sequence carried between pushes.
    utf8_pending: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Container {
    Object(ObjectState),
    Array(ArrayState),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ObjectState {
    KeyOrEnd,
    Key,
    Colon,
    Value,
    CommaOrEnd,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ArrayState {
    ValueOrEnd,
    Value,
    CommaOrEnd,
}

#[derive(Debug, Clone)]
enum Token {
    Literal {
        expected: &'static str,
        index: usize,
    },
    Number {
        phase: NumberPhase,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum NumberPhase {
    Minus,
    Zero,
    Int,
    Dot,
    Frac,
    Exp,
    ExpSign,
    ExpDigits,
}

#[derive(Debug, Clone)]
struct PendingString {
    role_key: bool,
    value: String,
    capture: bool,
    escape: bool,
    unicode_digits: usize,
    unicode_value: String,
}

impl AggregateProjection {
    fn new() -> Self {
        Self {
            stack: Vec::new(),
            root_ended: false,
            token: None,
            valid: true,
            event_type: None,
            will_retry: None,
            pending_string: None,
            top_key: None,
            utf8_pending: Vec::new(),
        }
    }

    fn key_of_top(&self) -> Option<String> {
        match self.stack.last() {
            Some(Container::Object { .. }) => self.top_key.clone(),
            _ => None,
        }
    }

    fn push(&mut self, chunk: &[u8]) -> bool {
        // Streaming UTF-8 decode with fatal errors (upstream TextDecoder
        // `{stream: true}`): carry incomplete sequences between pushes.
        self.utf8_pending.extend_from_slice(chunk);
        let valid_up_to = match std::str::from_utf8(&self.utf8_pending) {
            Ok(_) => self.utf8_pending.len(),
            Err(error) => {
                let valid = error.valid_up_to();
                if valid == 0 {
                    return true; // incomplete code point, wait for more bytes
                }
                valid
            }
        };
        let text = String::from_utf8_lossy(&self.utf8_pending[..valid_up_to]).to_string();
        self.utf8_pending.drain(..valid_up_to);
        if !self.process_text(&text) {
            self.valid = false;
            return false;
        }
        true
    }

    fn finish(mut self) -> Option<String> {
        if !self.utf8_pending.is_empty() {
            let text = String::from_utf8_lossy(&self.utf8_pending).to_string();
            self.utf8_pending.clear();
            if !self.process_text(&text) {
                self.valid = false;
            }
        }
        if let Some(Token::Number { phase }) = &self.token
            && matches!(
                phase,
                NumberPhase::Zero | NumberPhase::Int | NumberPhase::Frac | NumberPhase::ExpDigits
            )
        {
            self.token = None;
            self.complete_value(None);
        }
        if !self.valid
            || self.token.is_some()
            || self.pending_string.is_some()
            || !self.stack.is_empty()
            || !self.root_ended
        {
            return None;
        }
        if self.event_type.as_deref() == Some("turn_end") {
            return Some(r#"{"type":"turn_end"}"#.to_string());
        }
        if self.event_type.as_deref() == Some("agent_end")
            && let Some(will_retry) = self.will_retry
        {
            return Some(
                serde_json::json!({"type": "agent_end", "willRetry": will_retry}).to_string(),
            );
        }
        None
    }

    fn process_text(&mut self, text: &str) -> bool {
        for ch in text.chars() {
            if !self.process_char(ch) {
                return false;
            }
        }
        true
    }

    fn process_char(&mut self, ch: char) -> bool {
        if self.pending_string.is_some() {
            return self.process_string_char(ch);
        }
        match &mut self.token {
            Some(Token::Literal { expected, index }) => {
                let expected = *expected;
                let bytes: Vec<char> = expected.chars().collect();
                let index = *index;
                if bytes.get(index) != Some(&ch) {
                    return false;
                }
                let next = index + 1;
                if next == bytes.len() {
                    let value = match expected {
                        "true" => Some(true),
                        "false" => Some(false),
                        _ => None,
                    };
                    self.token = None;
                    self.complete_value(value.map(Value::Bool));
                } else {
                    self.token = Some(Token::Literal {
                        expected,
                        index: next,
                    });
                }
                true
            }
            Some(Token::Number { phase }) => {
                let phase = *phase;
                let next = match phase {
                    NumberPhase::Minus => match ch {
                        '0' => Some(NumberPhase::Zero),
                        '1'..='9' => Some(NumberPhase::Int),
                        _ => None,
                    },
                    NumberPhase::Zero | NumberPhase::Int => match ch {
                        '0'..='9' if phase == NumberPhase::Int => Some(NumberPhase::Int),
                        '0'..='9' => return false,
                        '.' => Some(NumberPhase::Dot),
                        'e' | 'E' => Some(NumberPhase::Exp),
                        _ => None,
                    },
                    NumberPhase::Dot => match ch {
                        '0'..='9' => Some(NumberPhase::Frac),
                        _ => return false,
                    },
                    NumberPhase::Frac => match ch {
                        '0'..='9' => Some(NumberPhase::Frac),
                        'e' | 'E' => Some(NumberPhase::Exp),
                        _ => None,
                    },
                    NumberPhase::Exp => match ch {
                        '+' | '-' => Some(NumberPhase::ExpSign),
                        '0'..='9' => Some(NumberPhase::ExpDigits),
                        _ => return false,
                    },
                    NumberPhase::ExpSign => match ch {
                        '0'..='9' => Some(NumberPhase::ExpDigits),
                        _ => return false,
                    },
                    NumberPhase::ExpDigits => match ch {
                        '0'..='9' => Some(NumberPhase::ExpDigits),
                        _ => None,
                    },
                };
                match next {
                    Some(next_phase) => {
                        self.token = Some(Token::Number { phase: next_phase });
                        true
                    }
                    None => {
                        if !matches!(
                            phase,
                            NumberPhase::Zero
                                | NumberPhase::Int
                                | NumberPhase::Frac
                                | NumberPhase::ExpDigits
                        ) {
                            return false;
                        }
                        self.token = None;
                        self.complete_value(None);
                        self.process_char(ch)
                    }
                }
            }
            None => self.process_structure_char(ch),
        }
    }

    fn process_string_char(&mut self, ch: char) -> bool {
        let Some(pending) = self.pending_string.as_mut() else {
            return false;
        };
        if pending.unicode_digits > 0 {
            if !ch.is_ascii_hexdigit() {
                return false;
            }
            pending.unicode_value.push(ch);
            pending.unicode_digits -= 1;
            if pending.unicode_digits == 0 && pending.capture {
                if pending.value.len() >= 64 {
                    return false;
                }
                let code = u32::from_str_radix(&pending.unicode_value, 16).unwrap_or(0);
                pending
                    .value
                    .push(char::from_u32(code).unwrap_or('\u{fffd}'));
            }
            return true;
        }
        if pending.escape {
            pending.escape = false;
            if ch == 'u' {
                pending.unicode_digits = 4;
                pending.unicode_value.clear();
                return true;
            }
            if !matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                return false;
            }
            if pending.capture {
                if pending.value.len() >= 64 {
                    return false;
                }
                pending.value.push(match ch {
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                });
            }
            return true;
        }
        if ch == '\\' {
            pending.escape = true;
            return true;
        }
        if ch == '"' {
            let finished = self.pending_string.take().expect("checked above");
            if finished.role_key {
                let Some(Container::Object(state)) = self.stack.last_mut() else {
                    return false;
                };
                self.top_key = Some(finished.value.clone());
                *state = ObjectState::Colon;
            } else {
                self.complete_value(
                    finished
                        .capture
                        .then(|| Value::String(finished.value.clone())),
                );
            }
            return true;
        }
        if (ch as u32) < 0x20 {
            return false;
        }
        if pending.capture {
            if pending.value.len() >= 64 {
                return false;
            }
            pending.value.push(ch);
        }
        true
    }

    fn process_structure_char(&mut self, ch: char) -> bool {
        if matches!(ch, ' ' | '\t' | '\r' | '\n') {
            return true;
        }
        let key = self.key_of_top();
        let is_top_level_field = self.stack.len() == 1
            && matches!(self.stack.last(), Some(Container::Object { .. }))
            && matches!(key.as_deref(), Some("type") | Some("willRetry"));
        if is_top_level_field {
            match key.as_deref() {
                Some("type") => self.event_type = None,
                Some("willRetry") => self.will_retry = None,
                _ => {}
            }
        }
        match self.stack.last_mut() {
            None => {
                if self.root_ended {
                    return false;
                }
                self.start_value(ch)
            }
            Some(Container::Object(state)) => match state {
                ObjectState::KeyOrEnd => {
                    if ch == '}' {
                        self.close_container();
                        return true;
                    }
                    if ch != '"' {
                        return false;
                    }
                    self.pending_string = Some(PendingString {
                        role_key: true,
                        value: String::new(),
                        capture: self.stack.len() == 1,
                        escape: false,
                        unicode_digits: 0,
                        unicode_value: String::new(),
                    });
                    true
                }
                ObjectState::Key => {
                    if ch != '"' {
                        return false;
                    }
                    self.pending_string = Some(PendingString {
                        role_key: true,
                        value: String::new(),
                        capture: self.stack.len() == 1,
                        escape: false,
                        unicode_digits: 0,
                        unicode_value: String::new(),
                    });
                    true
                }
                ObjectState::Colon => {
                    if ch != ':' {
                        return false;
                    }
                    *state = ObjectState::Value;
                    true
                }
                ObjectState::Value => self.start_value(ch),
                ObjectState::CommaOrEnd => {
                    if ch == ',' {
                        *state = ObjectState::Key;
                        true
                    } else if ch == '}' {
                        self.close_container();
                        true
                    } else {
                        false
                    }
                }
            },
            Some(Container::Array(state)) => match state {
                ArrayState::ValueOrEnd => {
                    if ch == ']' {
                        self.close_container();
                        return true;
                    }
                    self.start_value(ch)
                }
                ArrayState::Value => self.start_value(ch),
                ArrayState::CommaOrEnd => {
                    if ch == ',' {
                        *state = ArrayState::Value;
                        true
                    } else if ch == ']' {
                        self.close_container();
                        true
                    } else {
                        false
                    }
                }
            },
        }
    }

    fn start_value(&mut self, ch: char) -> bool {
        let key = self.key_of_top();
        let capture_value = self.stack.len() == 1 && key.as_deref() == Some("type");
        match ch {
            '{' => {
                if self.stack.len() >= MAX_PROJECTED_JSON_DEPTH {
                    return false;
                }
                self.stack.push(Container::Object(ObjectState::KeyOrEnd));
                true
            }
            '[' => {
                if self.stack.len() >= MAX_PROJECTED_JSON_DEPTH {
                    return false;
                }
                self.stack.push(Container::Array(ArrayState::ValueOrEnd));
                true
            }
            '"' => {
                self.pending_string = Some(PendingString {
                    role_key: false,
                    value: String::new(),
                    capture: capture_value,
                    escape: false,
                    unicode_digits: 0,
                    unicode_value: String::new(),
                });
                true
            }
            't' => {
                self.token = Some(Token::Literal {
                    expected: "true",
                    index: 1,
                });
                true
            }
            'f' => {
                self.token = Some(Token::Literal {
                    expected: "false",
                    index: 1,
                });
                true
            }
            'n' => {
                self.token = Some(Token::Literal {
                    expected: "null",
                    index: 1,
                });
                true
            }
            '-' => {
                self.token = Some(Token::Number {
                    phase: NumberPhase::Minus,
                });
                true
            }
            '0' => {
                self.token = Some(Token::Number {
                    phase: NumberPhase::Zero,
                });
                true
            }
            '1'..='9' => {
                self.token = Some(Token::Number {
                    phase: NumberPhase::Int,
                });
                true
            }
            _ => false,
        }
    }

    fn close_container(&mut self) {
        self.stack.pop();
        self.complete_value(None);
    }

    fn complete_value(&mut self, value: Option<Value>) {
        let stack_len = self.stack.len();
        let Some(container) = self.stack.last_mut() else {
            self.root_ended = true;
            return;
        };
        let top_key = self.top_key.clone();
        if matches!(container, Container::Object(_)) && stack_len == 1 {
            if top_key.as_deref() == Some("type")
                && let Some(Value::String(event)) = &value
            {
                self.event_type = Some(event.clone());
            }
            if top_key.as_deref() == Some("willRetry")
                && let Some(Value::Bool(flag)) = &value
            {
                self.will_retry = Some(*flag);
            }
            self.top_key = None;
        }
        match container {
            Container::Object(state) => *state = ObjectState::CommaOrEnd,
            Container::Array(state) => *state = ArrayState::CommaOrEnd,
        }
    }
}

/// `createBoundedLineReader` (child-protocol.ts:244-368): byte-level `\n`
/// splitting, per-line limit, oversized `turn_end`/`agent_end` projection,
/// 4 KiB diagnostic prefix/tail. The callbacks are generic so callers can
/// borrow their accumulation state directly (the reader never escapes the
/// scope that created it).
pub struct BoundedLineReader<OnLine, OnLimit>
where
    OnLine: FnMut(&str),
    OnLimit: FnMut(&ProtocolOutputLimit),
{
    stream: &'static str,
    max_pending_line_bytes: usize,
    on_line: OnLine,
    on_limit: OnLimit,
    pending: Vec<u8>,
    projecting: Option<AggregateProjection>,
    projected_bytes: usize,
    projected_prefix: Vec<u8>,
    projected_tail: Vec<u8>,
    limit_exceeded: bool,
}

impl<OnLine, OnLimit> BoundedLineReader<OnLine, OnLimit>
where
    OnLine: FnMut(&str),
    OnLimit: FnMut(&ProtocolOutputLimit),
{
    pub fn new(
        stream: &'static str,
        max_pending_line_bytes: usize,
        on_line: OnLine,
        on_limit: OnLimit,
    ) -> Self {
        Self {
            stream,
            max_pending_line_bytes,
            on_line,
            on_limit,
            pending: Vec::new(),
            projecting: None,
            projected_bytes: 0,
            projected_prefix: Vec::new(),
            projected_tail: Vec::new(),
            limit_exceeded: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.limit_exceeded {
            return;
        }
        let mut start = 0;
        for (index, byte) in chunk.iter().enumerate() {
            if *byte != b'\n' {
                continue;
            }
            if !self.append(&chunk[start..index]) {
                return;
            }
            self.finish_line();
            if self.limit_exceeded {
                return;
            }
            start = index + 1;
        }
        self.append(&chunk[start..]);
    }

    pub fn end(&mut self) {
        if !self.limit_exceeded {
            self.finish_line();
        }
    }

    pub fn exceeded(&self) -> bool {
        self.limit_exceeded
    }

    fn diagnostic_tail(&self, prior: &[u8], segment: &[u8]) -> Vec<u8> {
        let tail_from_segment =
            &segment[segment.len().saturating_sub(MAX_PROTOCOL_DIAGNOSTIC_BYTES)..];
        if tail_from_segment.len() == MAX_PROTOCOL_DIAGNOSTIC_BYTES {
            tail_from_segment.to_vec()
        } else {
            let need = MAX_PROTOCOL_DIAGNOSTIC_BYTES - tail_from_segment.len();
            let mut out = prior[prior.len().saturating_sub(need)..].to_vec();
            out.extend_from_slice(tail_from_segment);
            out
        }
    }

    fn fail_limit(&mut self, observed_bytes: usize, prefix: Vec<u8>, tail: Vec<u8>) {
        self.limit_exceeded = true;
        self.pending.clear();
        self.projecting = None;
        self.projected_bytes = 0;
        self.projected_prefix.clear();
        self.projected_tail.clear();
        let limit = ProtocolOutputLimit {
            code: "protocol_output_limit",
            stream: self.stream,
            limit_bytes: self.max_pending_line_bytes,
            observed_bytes,
            diagnostic_prefix: String::from_utf8_lossy(&prefix).to_string(),
            diagnostic_tail: String::from_utf8_lossy(&tail).to_string(),
        };
        (self.on_limit)(&limit);
    }

    fn finish_line(&mut self) {
        if let Some(projection) = self.projecting.take() {
            match projection.finish() {
                Some(projected) => (self.on_line)(&projected),
                None => {
                    let prefix = std::mem::take(&mut self.projected_prefix);
                    let tail = std::mem::take(&mut self.projected_tail);
                    let bytes = self.projected_bytes;
                    self.projected_bytes = 0;
                    self.fail_limit(bytes, prefix, tail);
                }
            }
        } else if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&self.pending).to_string();
            self.pending.clear();
            (self.on_line)(&line);
        }
        self.pending.clear();
        self.projected_bytes = 0;
        self.projected_prefix.clear();
        self.projected_tail.clear();
    }

    fn append(&mut self, segment: &[u8]) -> bool {
        if segment.is_empty() {
            return true;
        }
        if self.projecting.is_some() {
            self.projected_bytes += segment.len();
            let prior = self.projected_tail.clone();
            let tail = self.diagnostic_tail(&prior, segment);
            self.projected_tail = tail;
            let ok = self
                .projecting
                .as_mut()
                .map(|projection| projection.push(segment))
                .unwrap_or(false);
            if !ok {
                let prefix = std::mem::take(&mut self.projected_prefix);
                let tail = std::mem::take(&mut self.projected_tail);
                let bytes = self.projected_bytes;
                self.projected_bytes = 0;
                self.fail_limit(bytes, prefix, tail);
            }
            return ok;
        }
        let observed = self.pending.len() + segment.len();
        if observed > self.max_pending_line_bytes {
            let mut prefix: Vec<u8> =
                self.pending[..self.pending.len().min(MAX_PROTOCOL_DIAGNOSTIC_BYTES)].to_vec();
            if prefix.len() < MAX_PROTOCOL_DIAGNOSTIC_BYTES {
                let need = MAX_PROTOCOL_DIAGNOSTIC_BYTES - prefix.len();
                prefix.extend_from_slice(&segment[..need.min(segment.len())]);
            }
            let prior = self.pending.clone();
            let tail = self.diagnostic_tail(&prior, segment);
            let prefix_text = String::from_utf8_lossy(&prefix).to_string();
            if let Some(mut candidate) = aggregate_projector_accepts(&prefix_text) {
                let prior = std::mem::take(&mut self.pending);
                if !candidate.push(&prior) || !candidate.push(segment) {
                    self.fail_limit(observed, prefix, tail);
                    return false;
                }
                self.projecting = Some(candidate);
                self.projected_prefix = prefix;
                self.projected_tail = tail;
                self.projected_bytes = observed;
                return true;
            }
            self.fail_limit(observed, prefix, tail);
            return false;
        }
        self.pending.extend_from_slice(segment);
        true
    }
}

fn aggregate_projector_accepts(prefix: &str) -> Option<AggregateProjection> {
    // PI_AGGREGATE_EVENT_PROJECTOR.accepts (child-protocol.ts:233-238).
    if prefix.starts_with(r#"{"type":"turn_end""#) || prefix.starts_with(r#"{"type":"agent_end""#) {
        Some(AggregateProjection::new())
    } else {
        None
    }
}

/// Accumulated child facts extracted from the JSONL stream (the `processLine`
/// subset, execution.ts:848-1007) plus the streaming-progress projection
/// (TE09 FR-A: the `AgentProgress` fields execution.ts:891-1006 maintains).
#[derive(Debug, Clone)]
pub struct ChildRunState {
    pub messages: Vec<Value>,
    pub usage_input: u64,
    pub usage_output: u64,
    pub usage_cache_read: u64,
    pub usage_cache_write: u64,
    pub usage_cost_total: f64,
    pub model: Option<String>,
    pub tool_count: u64,
    pub turns: u64,
    pub agent_settled_received: bool,
    pub assistant_error: Option<String>,
    /// #2653 (9bc8f2d1): text streamed by the current unfinished assistant
    /// message. The child wire strips the cumulative `message` from
    /// `message_update` (`crates/rpi/src/modes/json_event.rs`), so the text
    /// is accumulated from
    /// `text_delta` deltas; a completed assistant `message_end` clears it and
    /// an errored one replaces it with that message's extracted text. Read
    /// only when a run ends by timeout or child error
    /// (`partial_output_text`).
    pub partial_text: String,
    // Streaming progress face (execution.ts:891-929 + :931-1006).
    pub current_tool: Option<String>,
    pub current_tool_args: Option<String>,
    /// V110-04 R110-S13 (#3308): the current `bash` call's whole command,
    /// one entry per line, sanitized but not collapsed (None for other
    /// tools); `current_tool_command_truncated` marks a copy cut at
    /// [`MAX_SAVED_COMMAND_BYTES`].
    pub current_tool_command: Option<Vec<String>>,
    pub current_tool_command_truncated: bool,
    pub current_tool_started_at: Option<u64>,
    pub current_path: Option<String>,
    /// Unbounded in memory; the streamed snapshot bounds it to the last 32
    /// (`MAX_STREAMED_RECENT_TOOLS`).
    pub recent_tools: Vec<RecentToolEntry>,
    /// Bounded in memory to the last 50 lines (`appendRecentOutput`).
    pub recent_output: Vec<String>,
    pub last_activity_at: Option<u64>,
    /// #3059/long-running guard: per-call snapshot for mutating-failure
    /// accounting (parallel calls can interleave).
    pub pending_tool_calls: std::collections::HashMap<String, PendingToolCall>,
    pub current_tool_call_id: Option<String>,
    pub current_tool_mutates: bool,
    /// Whether the currently displayed open-tool call already got its
    /// `tool_open_threshold` attention event (parallel batches).
    pub current_tool_attention_emitted: bool,
    /// Agent `mutationTools` (set once by the runner before reading).
    pub mutation_tools: Vec<String>,
    pub mutating_failures: super::guard::MutatingFailureState,
    pub active_long_running_notified: bool,
    /// Control events accumulated for the streaming snapshot.
    pub control_events: Vec<super::control::ControlEvent>,
    /// Events not yet delivered in a streaming frame (upstream drains
    /// `controlEvents` per snapshot; `control_events` keeps the terminal
    /// history for the final result).
    pub pending_control_events: Vec<super::control::ControlEvent>,
    pub activity_state: Option<super::control::ActivityState>,
    /// `needs_attention` stays visible until the next child activity; the
    /// timestamp is the `last_activity_at` observed when it was raised.
    pub attention_sticky: bool,
    pub attention_activity_at: Option<u64>,
    pub seen_control_keys: std::collections::BTreeSet<String>,
    /// Run start (set by the runner from StreamMeta; used by the idle rule).
    pub started_at_ms: Option<u64>,
    /// Terminal-drain / post-final-compaction lifecycle flags.
    pub lifecycle: ChildLifecycleState,
    /// Resolved tool budget for THIS child (parent-side copy; the child
    /// enforces the same budget from its env). Drives the live
    /// `result.toolBudget` projection upstream keeps from
    /// `tool_execution_start` (execution.ts:1108-1110).
    pub tool_budget_config: Option<crate::p1::tool_budget::ResolvedToolBudget>,
    /// Latest `toolBudgetState` projection. `hard-reached` is visible after
    /// the count passes the hard cap and before a call is actually blocked;
    /// a blocked toolResult switches it to `hard-blocked` (#2876).
    pub tool_budget: Option<Value>,
    /// A toolResult carrying this budget's blocked message was observed
    /// (`result.toolBudgetBlocked`).
    pub tool_budget_blocked: bool,
    /// S40 (#3227): a terminal acceptance report was seen; later steer or
    /// follow-up guidance must not open a new turn.
    pub acceptance_final: bool,
    /// S17/S39: a validated structured_output value was captured from the
    /// child's raw tool arguments.
    pub structured_output: Option<Value>,
    pub structured_output_valid: bool,
    /// TE-D57 completion (execution.ts:1120-1124, 1654): the child invoked
    /// `structured_output` at least once, whether or not the value
    /// validated. A timeout's recovery summary reports the requested
    /// structured output as missing until the tool is called.
    pub structured_output_called: bool,
    /// S17: the outputSchema this child must satisfy (parent-side copy).
    pub structured_output_schema: Option<Value>,
}

/// One in-flight tool call (`pendingToolResultsByCallId`).
/// Most command text kept for the expanded Fleet view (R110-S13); upstream
/// cuts an oversized `argsPayload` at the transcript size cap and shows what
/// was saved with a truncation marker.
pub const MAX_SAVED_COMMAND_BYTES: usize = 8 * 1024;
/// Lines of a command the expanded Fleet view shows under a row.
pub const TOOL_PREVIEW_LINES: usize = 7;

/// The whole `bash` command split into display lines (CR/LF aware, each line
/// sanitized) up to [`MAX_SAVED_COMMAND_BYTES`]; `truncated` is set when the
/// copy was cut.
pub fn saved_command_lines(command: Option<&str>) -> (Option<Vec<String>>, bool) {
    let Some(command) = command else {
        return (None, false);
    };
    let mut lines = Vec::new();
    let mut saved = 0usize;
    let mut truncated = false;
    for raw in command.split("\r\n").flat_map(|part| part.split('\n')) {
        let line = super::display::sanitize_display_text(raw);
        let bytes = line.len();
        if saved + bytes > MAX_SAVED_COMMAND_BYTES {
            truncated = true;
            break;
        }
        saved += bytes;
        lines.push(line);
    }
    (Some(lines), truncated)
}

#[derive(Debug, Clone, Default)]
pub struct PendingToolCall {
    pub tool: String,
    pub path: Option<String>,
    pub mutates: bool,
    pub started_at: u64,
    /// Display preview captured at start (for `recentTools` on the call's end).
    pub args: String,
    /// R110-S13: the full multi-line `bash` command captured at start (None
    /// for other tools) and whether the saved copy was cut at the cap.
    pub command: Option<Vec<String>>,
    pub command_truncated: bool,
    /// The open-tool attention for this call was already evaluated in its
    /// own threshold window (upstream `attentionEmitted`); a parallel batch
    /// must not let the oldest call starve every later call.
    pub attention_emitted: bool,
}

/// Tool-end facts a runner needs for the mutating failure machine.
#[derive(Debug, Clone, Default)]
pub struct ToolEndSignal {
    pub tool_call_id: String,
    pub tool: String,
    pub path: Option<String>,
    pub mutates: bool,
    pub is_error: bool,
    pub error: String,
    /// The full result text matched this run's anchored tool-budget block
    /// message (computed before `error` is clamped for display; the block
    /// message can exceed the summary limit).
    pub budget_blocked: bool,
    pub ts: u64,
    pub started_at: Option<u64>,
    pub duration_ms: Option<u64>,
}

/// Tool-start facts the runner needs for pausable budgets (S38).
#[derive(Debug, Clone, Default)]
pub struct ToolStartSignal {
    pub tool_call_id: String,
    pub tool: String,
    pub args: Value,
}

/// One `recentTools` entry (`tool_execution_end` push, execution.ts:916-922).
#[derive(Debug, Default, Clone)]
pub struct RecentToolEntry {
    pub tool: String,
    pub args: String,
    pub end_ms: u64,
}

/// One parsed line's contribution (mirrors processLine's per-event handling).
#[derive(Debug, Default, Clone)]
pub struct LineOutcome {
    pub lifecycle: ChildLifecycleAction,
    /// Mutating-tool end facts for the guard (tool_execution_end only).
    pub tool_end: Option<ToolEndSignal>,
    /// Tool-start facts for pausable run budgets (S38; tool_execution_start only).
    pub tool_start: Option<ToolStartSignal>,
    /// Whether the line was a progress-bearing event (drives the streaming
    /// frame push — upstream fires the update per event, execution.ts:914/
    /// 929/972/1005).
    pub progress_event: bool,
    /// Every successfully parsed NON-lifecycle event refreshes
    /// `lastActivityAt` (execution.ts:888 updates it before the per-type
    /// dispatch — unknown event types included; the lifecycle arms return
    /// early above it and do not).
    pub activity_event: bool,
}

impl Default for ChildRunState {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            usage_input: 0,
            usage_output: 0,
            usage_cache_read: 0,
            usage_cache_write: 0,
            usage_cost_total: 0.0,
            model: None,
            tool_count: 0,
            turns: 0,
            agent_settled_received: false,
            assistant_error: None,
            partial_text: String::new(),
            current_tool: None,
            current_tool_args: None,
            current_tool_command: None,
            current_tool_command_truncated: false,
            current_tool_started_at: None,
            current_path: None,
            recent_tools: Vec::new(),
            recent_output: Vec::new(),
            last_activity_at: None,
            pending_tool_calls: std::collections::HashMap::new(),
            current_tool_call_id: None,
            current_tool_mutates: false,
            current_tool_attention_emitted: false,
            mutation_tools: Vec::new(),
            mutating_failures: super::guard::MutatingFailureState::default(),
            active_long_running_notified: false,
            control_events: Vec::new(),
            pending_control_events: Vec::new(),
            activity_state: None,
            attention_sticky: false,
            attention_activity_at: None,
            seen_control_keys: std::collections::BTreeSet::new(),
            started_at_ms: None,
            lifecycle: ChildLifecycleState::default(),
            tool_budget_config: None,
            tool_budget: None,
            tool_budget_blocked: false,
            acceptance_final: false,
            structured_output: None,
            structured_output_valid: false,
            structured_output_called: false,
            structured_output_schema: None,
        }
    }
}

impl ChildRunState {
    /// Process one stdout line. Non-JSON / non-object lines are ignored by the
    /// caller (they only feed the raw tail), same as upstream. `now_ms` is the
    /// event timestamp source (`Date.now()` upstream).
    pub fn process_line(&mut self, line: &str, now_ms: u64) -> LineOutcome {
        let outcome = self.process_line_inner(line, now_ms);
        if outcome.activity_event {
            self.last_activity_at = Some(now_ms);
        }
        outcome
    }

    /// execution.ts:1108-1110: after a tool start, keep `result.toolBudget`
    /// in sync with the running count; a previously blocked tool stays
    /// attributed. With a block list narrower than `*`, the count can pass
    /// the hard cap without any call being blocked — that is exactly the
    /// `hard-reached` state #2876 added.
    fn refresh_tool_budget_projection(&mut self) {
        let Some(budget) = self.tool_budget_config.as_ref() else {
            return;
        };
        let blocked = self
            .tool_budget
            .as_ref()
            .and_then(|state| state.get("blockedTool"))
            .and_then(Value::as_str)
            .map(str::to_string);
        self.tool_budget = Some(crate::p1::tool_budget::tool_budget_state(
            budget,
            self.tool_count,
            blocked.as_deref(),
        ));
    }

    /// #2876 (execution.ts:1191-1209): the child reports a blocked call as a
    /// toolResult message (`{block:true, reason}` rendered by the host), not
    /// as an executed tool. The projection switches to `hard-blocked` and
    /// the count is raised past the hard cap because that call was counted
    /// without ever reaching `tool_execution_start`.
    fn observe_tool_result_budget(&mut self, message: &Value) {
        let Some(budget) = self.tool_budget_config.as_ref() else {
            return;
        };
        let text = message
            .get("content")
            .map(super::display::extract_text_from_content)
            .unwrap_or_default();
        let named = message
            .get("toolName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| crate::p1::tool_budget::classify_blocked_message(budget, &text));
        let Some(tool) = named else {
            return;
        };
        if !crate::p1::tool_budget::is_tool_budget_blocked_message(budget, &text, Some(&tool)) {
            return;
        }
        self.tool_budget = Some(crate::p1::tool_budget::tool_budget_state(
            budget,
            self.tool_count.max(budget.hard + 1),
            Some(&tool),
        ));
        self.tool_budget_blocked = true;
    }

    fn process_line_inner(&mut self, line: &str, now_ms: u64) -> LineOutcome {
        let mut outcome = LineOutcome::default();
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return outcome;
        };
        let Some(event_type) = value.get("type").and_then(Value::as_str) else {
            return outcome;
        };
        match event_type {
            "agent_settled" => {
                self.agent_settled_received = true;
                outcome.lifecycle = project_child_lifecycle(
                    Some(event_type),
                    false,
                    false,
                    &mut self.lifecycle,
                    now_ms,
                );
            }
            "agent_end" => {
                outcome.lifecycle = project_child_lifecycle(
                    Some(event_type),
                    value.get("willRetry") == Some(&Value::Bool(true)),
                    false,
                    &mut self.lifecycle,
                    now_ms,
                );
            }
            "agent_start" | "auto_retry_start" | "turn_start" => {
                outcome.lifecycle = project_child_lifecycle(
                    Some(event_type),
                    false,
                    false,
                    &mut self.lifecycle,
                    now_ms,
                );
            }
            "compaction_start" => {
                if self.lifecycle.drain_armed {
                    self.lifecycle.compaction_after_final_open = true;
                }
            }
            "compaction_end" => {
                outcome.lifecycle = project_child_lifecycle(
                    Some(event_type),
                    value.get("willRetry") == Some(&Value::Bool(true)),
                    false,
                    &mut self.lifecycle,
                    now_ms,
                );
            }
            "tool_execution_start" => {
                // execution.ts:891-914: currentTool projection + the guard
                // snapshot (`pendingToolResultsByCallId`).
                self.tool_count += 1;
                let tool_args = match value.get("args") {
                    Some(args) if args.as_object().is_some() => args.clone(),
                    _ => json!({}),
                };
                let tool_name = value
                    .get("toolName")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let path =
                    super::display::resolve_current_path(tool_name.as_deref(), Some(&tool_args));
                let mutates = super::guard::is_mutating_tool(
                    tool_name.as_deref(),
                    Some(&tool_args),
                    &self.mutation_tools,
                );
                let tool_call_id = value
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "{}:{now_ms}:{}",
                            tool_name.as_deref().unwrap_or("tool"),
                            self.tool_count
                        )
                    });
                if tool_name.as_deref() == Some("structured_output")
                    && let Some(schema) = &self.structured_output_schema
                {
                    self.structured_output_called = true;
                    match crate::structured_output::capture(schema, &tool_args) {
                        Ok(value) => {
                            self.structured_output = Some(value);
                            self.structured_output_valid = true;
                        }
                        Err(error) => {
                            self.structured_output = None;
                            self.structured_output_valid = false;
                            self.assistant_error = Some(error);
                        }
                    }
                }
                // R110-S13: keep the whole `bash` command for the expanded
                // Fleet view (every line, sanitized; cut at the saved cap).
                let (command, command_truncated) = if tool_name.as_deref() == Some("bash") {
                    saved_command_lines(
                        tool_args.get("command").and_then(serde_json::Value::as_str),
                    )
                } else {
                    (None, false)
                };
                outcome.tool_start = Some(ToolStartSignal {
                    tool_call_id: tool_call_id.clone(),
                    tool: tool_name.clone().unwrap_or_else(|| "tool".to_string()),
                    args: tool_args.clone(),
                });
                self.pending_tool_calls.insert(
                    tool_call_id.clone(),
                    PendingToolCall {
                        tool: tool_name.clone().unwrap_or_else(|| "tool".to_string()),
                        path: path.clone(),
                        mutates,
                        started_at: now_ms,
                        args: super::display::extract_tool_args_preview(&tool_args),
                        command: command.clone(),
                        command_truncated,
                        attention_emitted: false,
                    },
                );
                self.current_tool_call_id = Some(tool_call_id);
                self.current_tool_mutates = mutates;
                self.current_tool_attention_emitted = false;
                self.current_tool = tool_name;
                self.current_tool_args = self
                    .current_tool
                    .as_ref()
                    .map(|_| super::display::extract_tool_args_preview(&tool_args));
                self.current_tool_command = command;
                self.current_tool_command_truncated = command_truncated;
                self.current_tool_started_at = Some(now_ms);
                self.current_path = path;
                self.refresh_tool_budget_projection();
                outcome.progress_event = true;
            }
            "tool_execution_end" => {
                // execution.ts:916-929: recentTools push + current* clear;
                // the mutating failure machine reads the same end event.
                let ended_name = value
                    .get("toolName")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let requested_id = value
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                let id = requested_id
                    .map(str::to_string)
                    .or_else(|| self.current_tool_call_id.clone())
                    .or_else(|| {
                        self.pending_tool_calls
                            .iter()
                            .find(|(_, pending)| {
                                ended_name.as_deref() == Some(pending.tool.as_str())
                            })
                            .map(|(id, _)| id.clone())
                    });
                let pending = id
                    .as_ref()
                    .and_then(|id| self.pending_tool_calls.remove(id))
                    .or_else(|| {
                        let key = self
                            .pending_tool_calls
                            .iter()
                            .find(|(_, pending)| {
                                ended_name.as_deref() == Some(pending.tool.as_str())
                            })
                            .map(|(id, _)| id.clone());
                        key.and_then(|key| self.pending_tool_calls.remove(&key))
                    });
                let ended_id = id.clone();
                let ended_is_current = match (&ended_id, &self.current_tool_call_id) {
                    (Some(ended), Some(current)) => ended == current,
                    (None, None) => true,
                    _ => false,
                };
                if let Some(pending) = pending {
                    // The child wire wraps an executed tool's result as
                    // `{"content":[...],"structuredContent":...}`; a
                    // `tool_result_end` carries the same shape under
                    // `message`. `extract_text_from_content` accepts the
                    // content array, so unwrap the object first — otherwise
                    // every failure text degrades to the generic fallback.
                    let result_text = value
                        .get("result")
                        .map(super::display::extract_tool_result_text)
                        .or_else(|| {
                            value
                                .get("message")
                                .map(super::display::extract_tool_result_text)
                        })
                        .unwrap_or_default();
                    // Classify the block against the FULL text: the summary
                    // keeps the upstream 180-char first line, but the
                    // anchored matcher must not see a truncated message.
                    let budget_blocked = self.tool_budget_config.as_ref().is_some_and(|budget| {
                        crate::p1::tool_budget::is_tool_budget_blocked_message(
                            budget,
                            &result_text,
                            Some(pending.tool.as_str()),
                        )
                    });
                    self.recent_tools.push(RecentToolEntry {
                        tool: pending.tool.clone(),
                        args: pending.args.clone(),
                        end_ms: now_ms,
                    });
                    outcome.tool_end = Some(ToolEndSignal {
                        tool_call_id: ended_id.clone().unwrap_or_default(),
                        tool: pending.tool,
                        path: pending.path,
                        mutates: pending.mutates,
                        is_error: value.get("isError") == Some(&Value::Bool(true)),
                        error: result_text
                            .lines()
                            .find(|line| !line.trim().is_empty())
                            .map(|line| line.trim().chars().take(180).collect())
                            .unwrap_or_else(|| "mutating tool failed".to_string()),
                        budget_blocked,
                        ts: now_ms,
                        started_at: Some(pending.started_at),
                        duration_ms: value.get("durationMs").and_then(Value::as_u64),
                    });
                }
                // Parallel tool batches: only re-point the display slot when the
                // ended call is the one currently shown; other calls stay open.
                if ended_is_current {
                    let next = self
                        .pending_tool_calls
                        .iter()
                        .max_by_key(|(_, pending)| pending.started_at)
                        .map(|(id, pending)| (id.clone(), pending.clone()));
                    if let Some((id, pending)) = next {
                        self.current_tool_call_id = Some(id);
                        self.current_tool = Some(pending.tool);
                        self.current_tool_args = Some(pending.args);
                        self.current_tool_command = pending.command;
                        self.current_tool_command_truncated = pending.command_truncated;
                        self.current_tool_mutates = pending.mutates;
                        self.current_tool_attention_emitted = pending.attention_emitted;
                        self.current_tool_started_at = Some(pending.started_at);
                        self.current_path = pending.path;
                    } else {
                        self.current_tool_call_id = None;
                        self.current_tool = None;
                        self.current_tool_args = None;
                        self.current_tool_command = None;
                        self.current_tool_command_truncated = false;
                        self.current_tool_mutates = false;
                        self.current_tool_attention_emitted = false;
                        self.current_tool_started_at = None;
                        self.current_path = None;
                    }
                }
                outcome.progress_event = true;
            }
            "message_update" => self.process_message_update(&value),
            "message_end" | "tool_result_end" => {
                self.process_message_end(event_type, &value, &mut outcome, now_ms);
            }
            _ => {}
        }
        // execution.ts:888: every non-lifecycle event (known or not)
        // refreshes the activity timestamp; the agent_settled/agent_end
        // arms mirror upstream's early return above that line.
        if !matches!(event_type, "agent_settled" | "agent_end") {
            outcome.activity_event = true;
        }
        outcome
    }

    /// #2653 (9bc8f2d1): accumulate streamed assistant text. The child wire
    /// carries `assistantMessageEvent` deltas, not the cumulative message
    /// (`crates/rpi/src/modes/json_event.rs` strips it), so text blocks are
    /// joined with "\n"
    /// exactly like `extractTextFromContent` joins completed content.
    fn process_message_update(&mut self, event: &Value) {
        let Some(assistant_event) = event.get("assistantMessageEvent") else {
            return;
        };
        match assistant_event.get("type").and_then(Value::as_str) {
            Some("text_start") => {
                if !self.partial_text.is_empty() && !self.partial_text.ends_with('\n') {
                    self.partial_text.push('\n');
                }
            }
            Some("text_delta") => {
                if let Some(delta) = assistant_event.get("delta").and_then(Value::as_str) {
                    self.partial_text.push_str(delta);
                }
            }
            _ => {}
        }
    }

    /// #2653: the latest unfinished assistant text, or `None` when the
    /// message completed or streamed no text. Whitespace-only text reads as
    /// absent (upstream `text().trim() ? text : undefined`).
    pub fn partial_output_text(&self) -> Option<String> {
        (!self.partial_text.trim().is_empty()).then(|| self.partial_text.clone())
    }

    fn process_message_end(
        &mut self,
        event_type: &str,
        event: &Value,
        outcome: &mut LineOutcome,
        now_ms: u64,
    ) {
        // `tool_result_end` carries the toolResult message under `message`.
        let Some(message) = event.get("message") else {
            return;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            self.turns += 1;
            if let Some(usage) = message.get("usage") {
                self.usage_input += usage.get("input").and_then(Value::as_u64).unwrap_or(0);
                self.usage_output += usage.get("output").and_then(Value::as_u64).unwrap_or(0);
                self.usage_cache_read +=
                    usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
                self.usage_cache_write +=
                    usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
                self.usage_cost_total += usage
                    .get("cost")
                    .and_then(|cost| cost.get("total"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
            }
            if let Some(model) = message.get("model").and_then(Value::as_str) {
                self.model = Some(model.to_string());
            }
            // terminalAssistantStop (execution.ts:964-969): stopReason "stop"
            // with no toolCall blocks in the final message.
            let has_tool_call = message
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("toolCall"))
                })
                .unwrap_or(false);
            let stop_reason = message.get("stopReason").and_then(Value::as_str);
            let error_message = message
                .get("errorMessage")
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty());
            if error_message.is_some() {
                // #2913 (c3420699): a provider error stop keeps its reply text
                // (bounded and labelled) so a policy refusal's explanation
                // reaches the parent.
                self.assistant_error = super::display::assistant_message_error(message);
            } else if has_tool_call && stop_reason == Some("toolUse") {
                // #1919 (3e9c36e3, execution.ts:1120-1124): a recovered
                // request can finish via a terminating tool, without a text
                // stop.
                self.assistant_error = None;
            }
            if stop_reason == Some("stop") && !has_tool_call {
                outcome.lifecycle =
                    project_child_lifecycle(None, false, true, &mut self.lifecycle, now_ms);
                // #1919 (execution.ts:1125-1130): a clean terminal stop with
                // text clears a recovered assistant error. Text presence is
                // judged on the same `extractTextFromContent` source as the
                // terminal-empty detection below.
                if error_message.is_none()
                    && message
                        .get("content")
                        .map(|content| {
                            !super::display::extract_text_from_content(content)
                                .trim()
                                .is_empty()
                        })
                        .unwrap_or(false)
                {
                    self.assistant_error = None;
                }
                // S40 (#3227): a terminal acceptance report closes guidance.
                if error_message.is_none()
                    && message
                        .get("content")
                        .map(|content| {
                            let text = super::display::extract_text_from_content(content);
                            is_acceptance_report(&text)
                        })
                        .unwrap_or(false)
                {
                    self.acceptance_final = true;
                }
            }
            // #2653 (9bc8f2d1): a completed assistant message clears the
            // streamed partial text; an errored one becomes the latest
            // unfinished text (upstream isErroredAssistant: stopReason
            // "error" or a non-empty errorMessage).
            if stop_reason == Some("error") || error_message.is_some() {
                self.partial_text = message
                    .get("content")
                    .map(super::display::extract_text_from_content)
                    .unwrap_or_default();
            } else {
                self.partial_text.clear();
            }
            // recentOutput append (execution.ts:962, inside the assistant
            // block): the assistant text's last 10 lines.
            if let Some(content) = message.get("content") {
                super::streaming::append_recent_output(
                    self,
                    &super::streaming::recent_output_lines(content),
                );
            }
        } else if event_type == "tool_result_end" {
            // execution.ts:977-978: tool results append unconditionally
            // (message_end of other roles does not).
            if let Some(content) = message.get("content") {
                super::streaming::append_recent_output(
                    self,
                    &super::streaming::recent_output_lines(content),
                );
            }
        }
        if role == "toolResult" {
            self.observe_tool_result_budget(message);
        }
        outcome.progress_event = true;
        self.messages.push(message.clone());
    }

    pub fn usage_json(&self) -> Value {
        json_usage(
            self.usage_input,
            self.usage_output,
            self.usage_cache_read,
            self.usage_cache_write,
            self.usage_cost_total,
            self.turns,
        )
    }
}

pub fn json_usage(
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
    turns: u64,
) -> Value {
    serde_json::json!({
        "input": input,
        "output": output,
        "cacheRead": cache_read,
        "cacheWrite": cache_write,
        "cost": cost,
        "turns": turns,
    })
}

/// `getFinalOutput` (utils.ts:301-328). Walks assistant messages from the end,
/// skipping errored ones; returns the whole message text when an acceptance
/// report shape is present, else the last non-empty text part seen (parts are
/// pushed in reverse order, so `valid_text_parts[0]` is the latest).
pub fn get_final_output(messages: &[Value]) -> String {
    let mut valid_text_parts: Vec<String> = Vec::new();
    for message in messages.iter().rev() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_error = message
            .get("errorMessage")
            .and_then(Value::as_str)
            .is_some_and(|e| !e.is_empty())
            || message.get("stopReason").and_then(Value::as_str) == Some("error");
        if has_error {
            continue;
        }
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let text_parts: Vec<&str> = blocks
            .iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect();
        let message_text = text_parts
            .iter()
            .filter(|text| !text.trim().is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        for block in blocks.iter().rev() {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(text) = block.get("text").and_then(Value::as_str) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            valid_text_parts.push(text.to_string());
            if is_acceptance_report(text) {
                return message_text;
            }
        }
    }
    valid_text_parts.first().cloned().unwrap_or_default()
}

/// S39 (#3245): the last assistant message's stop reason.
pub fn get_terminal_assistant_stop_reason(messages: &[Value]) -> Option<&str> {
    messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        .and_then(|message| message.get("stopReason"))
        .and_then(Value::as_str)
}

/// `hasEmptyTerminalAssistantResponse` (utils.ts:456-467 @ v0.66.0, #1921
/// 38ef6788): the last assistant message is a terminal empty response — either
/// no content blocks with zero output tokens, or (only when it is the final
/// message) a `stop` with empty text parts.
pub fn has_empty_terminal_assistant_response(messages: &[Value]) -> bool {
    let Some(last_assistant) = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
    else {
        return false;
    };
    let Some(content) = last_assistant.get("content").and_then(Value::as_array) else {
        return false;
    };
    let output_tokens = last_assistant
        .get("usage")
        .and_then(|usage| usage.get("output"))
        .and_then(Value::as_u64);
    if content.is_empty() && output_tokens == Some(0) {
        return true;
    }
    let is_final_message = messages
        .last()
        .is_some_and(|last| std::ptr::eq(last, last_assistant));
    is_final_message
        && last_assistant.get("stopReason").and_then(Value::as_str) == Some("stop")
        && last_assistant
            .get("errorMessage")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        && !content.is_empty()
        && content.iter().all(|part| {
            part.get("type").and_then(Value::as_str) == Some("text")
                && part.get("text").and_then(Value::as_str) == Some("")
        })
}

/// `formatEmptyTerminalAssistantResponseError` (utils.ts:469-481 @ v0.66.0):
/// prefer the terminal message's `errorMessage`, then a non-`stop` stopReason,
/// then the cold-start text.
pub fn format_empty_terminal_assistant_response_error(messages: &[Value]) -> String {
    let last_assistant = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"));
    if let Some(error_message) = last_assistant
        .and_then(|message| message.get("errorMessage"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|error| !error.is_empty())
    {
        return error_message.to_string();
    }
    let stop_reason = last_assistant
        .and_then(|message| message.get("stopReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|stop| !stop.is_empty());
    match stop_reason {
        Some(stop) if stop != "stop" => {
            format!("Subagent produced no output after terminal assistant stopReason \"{stop}\".")
        }
        _ => {
            "Subagent produced no output (possible model cold-start or empty response).".to_string()
        }
    }
}

/// Acceptance report detection (utils.ts:314-327): fenced ```acceptance-report
/// blocks, an acceptance-shaped JSON fence, or an ACCEPTANCE_REPORT marker.
fn is_acceptance_report(text: &str) -> bool {
    if acceptance_fence(text).is_some() {
        return true;
    }
    for body in json_fences(text) {
        if body.contains("\"criteriaSatisfied\"") || body.contains("\"criteria_satisfied\"") {
            let markers = [
                "\"changedFiles\"",
                "\"changed_files\"",
                "\"testsAddedOrUpdated\"",
                "\"tests_added_or_updated\"",
                "\"commandsRun\"",
                "\"commands_run\"",
                "\"validationOutput\"",
                "\"validation_output\"",
                "\"residualRisks\"",
                "\"residual_risks\"",
                "\"noStagedFiles\"",
                "\"no_staged_files\"",
                "\"diffSummary\"",
                "\"diff_summary\"",
                "\"reviewFindings\"",
                "\"review_findings\"",
                "\"manualNotes\"",
                "\"manual_notes\"",
            ];
            if markers.iter().any(|marker| body.contains(marker)) {
                return true;
            }
        }
    }
    text.to_uppercase().contains("ACCEPTANCE_REPORT")
}

fn acceptance_fence(text: &str) -> Option<&str> {
    // /```acceptance[-_]report\s*\n[\s\S]*?```/i — a case-insensitive prefix
    // scan is sufficient for detection.
    let lowered = text.to_lowercase();
    let mut search_from = 0;
    while let Some(offset) = lowered[search_from..].find("```acceptance") {
        let start = search_from + offset;
        let rest = &lowered[start + "```acceptance".len()..];
        let rest = rest
            .strip_prefix('-')
            .or_else(|| rest.strip_prefix('_'))
            .unwrap_or(rest);
        let after = rest.trim_start();
        if after.starts_with("report") {
            return Some(&text[start..]);
        }
        search_from = start + 3;
    }
    None
}

fn json_fences(text: &str) -> Vec<String> {
    let mut fences = Vec::new();
    let lowered = text.to_lowercase();
    let mut search_from = 0;
    while let Some(offset) = lowered[search_from..].find("```json") {
        let start = search_from + offset + 7;
        let Some(end) = lowered[start..].find("```") else {
            break;
        };
        fences.push(text[start..start + end].to_string());
        search_from = start + end;
    }
    fences
}

#[derive(Debug, Clone, PartialEq)]
pub struct TruncationResult {
    pub text: String,
    pub truncated: bool,
    pub original_bytes: usize,
    pub original_lines: usize,
}

fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// `truncateOutput` (types.ts:2162-2204): line cap first, then byte cap by
/// prefix, prepend the `[TRUNCATED: …]` marker.
pub fn truncate_output(
    output: &str,
    max_bytes: usize,
    max_lines: usize,
    artifact_path: Option<&str>,
) -> TruncationResult {
    let lines: Vec<&str> = output.split('\n').collect();
    let bytes = output.len();
    if bytes <= max_bytes && lines.len() <= max_lines {
        return TruncationResult {
            text: output.to_string(),
            truncated: false,
            original_bytes: bytes,
            original_lines: lines.len(),
        };
    }
    let truncated_lines: Vec<&str> = if lines.len() > max_lines {
        lines[..max_lines].to_vec()
    } else {
        lines.clone()
    };
    let mut result = truncated_lines.join("\n");
    if result.len() > max_bytes {
        // Binary search the longest prefix whose UTF-8 length fits.
        let mut low = 0usize;
        let mut high = result.len();
        while low < high {
            let mid = (low + high + 1).div_ceil(2);
            // Only test at char boundaries; skip mid not on a boundary.
            if !result.is_char_boundary(mid) {
                high = mid - 1;
                continue;
            }
            if result[..mid].len() <= max_bytes {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let mut cut = low;
        while cut > 0 && !result.is_char_boundary(cut) {
            cut -= 1;
        }
        result.truncate(cut);
    }
    let kept_lines = result.split('\n').count();
    let marker = format!(
        "[TRUNCATED: showing first {} of {} lines, {} of {}{}]\n",
        kept_lines,
        lines.len(),
        format_bytes(result.len()),
        format_bytes(bytes),
        artifact_path
            .map(|path| format!(" - full output at {path}"))
            .unwrap_or_default()
    );
    TruncationResult {
        text: format!("{marker}{result}"),
        truncated: true,
        original_bytes: bytes,
        original_lines: lines.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V110-04 R110-S13: a `bash` tool start keeps the whole multi-line
    /// command (CR/LF split, sanitized per line) for the expanded Fleet view,
    /// cut at the saved cap; other tools keep none; the end event and the
    /// pending-call restore both carry it.
    #[test]
    fn bash_tool_start_keeps_the_whole_command() {
        let mut state = ChildRunState::default();
        state.process_line(
            &serde_json::json!({
                "type": "tool_execution_start",
                "toolCallId": "c1",
                "toolName": "bash",
                "args": { "command": "cat <<'EOF'\r\nfirst  line\u{0007}\nsecond\nEOF" }
            })
            .to_string(),
            1_000,
        );
        assert_eq!(
            state.current_tool_command.as_deref(),
            Some(
                ["cat <<'EOF'", "first line", "second", "EOF",]
                    .iter()
                    .map(|line| (*line).to_string())
                    .collect::<Vec<_>>()
                    .as_slice(),
            )
        );
        assert!(!state.current_tool_command_truncated);
        assert_eq!(
            state.current_tool_args.as_deref(),
            Some("cat <<'EOF' first line second EOF")
        );
        // Oversized: cut at the cap with the truncated flag.
        let (lines, truncated) = saved_command_lines(Some(&format!(
            "{}\n{}",
            "x".repeat(MAX_SAVED_COMMAND_BYTES),
            "tail"
        )));
        assert_eq!(
            lines.as_deref(),
            Some(vec!["x".repeat(MAX_SAVED_COMMAND_BYTES)].as_slice())
        );
        assert!(truncated);
        assert_eq!(saved_command_lines(None), (None, false));
        assert_eq!(
            saved_command_lines(Some("")),
            (Some(vec![String::new()]), false)
        );
        // Another tool keeps no command.
        let mut state = ChildRunState::default();
        state.process_line(
            &serde_json::json!({
                "type": "tool_execution_start",
                "toolCallId": "c2",
                "toolName": "read",
                "args": { "path": "a.ts" }
            })
            .to_string(),
            1_000,
        );
        assert_eq!(state.current_tool_command, None);
    }

    #[test]
    fn byte_tail_keeps_utf8_boundary() {
        let mut tail = BoundedByteTail::new(8);
        tail.push("abcdefgh".as_bytes());
        assert_eq!(tail.text(), "abcdefgh");
        tail.push("é".as_bytes()); // 2 bytes
        // 10 bytes > 8: drop 2 from the front ("ab"), é stays whole.
        assert_eq!(tail.text(), "cdefghé");
        assert_eq!(tail.byte_length(), 8);
    }

    #[test]
    fn partial_text_accumulates_and_clears() {
        // #2653 (9bc8f2d1): text deltas accumulate across message_update
        // events; a completed assistant message clears them and an errored
        // one replaces them with that message's extracted text.
        let mut state = ChildRunState::default();
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"a"}}"#,
            0,
        );
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"b"}}"#,
            1,
        );
        assert_eq!(state.partial_output_text().as_deref(), Some("ab"));
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"ab"}],"stopReason":"stop"}}"#,
            2,
        );
        assert_eq!(state.partial_output_text(), None);
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"c"}}"#,
            3,
        );
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"c-done"}],"stopReason":"error","errorMessage":"boom"}}"#,
            4,
        );
        assert_eq!(state.partial_output_text().as_deref(), Some("c-done"));
        // A later completed reply clears the errored text again.
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"recovered"}],"stopReason":"stop"}}"#,
            5,
        );
        assert_eq!(state.partial_output_text(), None);
    }

    #[test]
    fn last_activity_refreshes_on_every_non_lifecycle_event() {
        // execution.ts:888 updates lastActivityAt before the per-type
        // dispatch: unknown event types count, the lifecycle arms
        // (agent_settled/agent_end early return) do not.
        let mut state = ChildRunState::default();
        state.process_line(r#"{"type":"unknown_thing","v":1}"#, 1_000);
        assert_eq!(state.last_activity_at, Some(1_000), "unknown type counts");
        state.process_line(r#"{"type":"agent_settled"}"#, 2_000);
        assert_eq!(
            state.last_activity_at,
            Some(1_000),
            "lifecycle arm returns above the activity line"
        );
        state.process_line(
            r#"{"type":"tool_execution_start","toolName":"bash"}"#,
            3_000,
        );
        assert_eq!(state.last_activity_at, Some(3_000));
    }

    #[test]
    fn lifecycle_projection_rules() {
        let mut state = ChildLifecycleState::default();
        assert_eq!(
            project_child_lifecycle(Some("agent_end"), true, false, &mut state, 1),
            ChildLifecycleAction::CancelDrain
        );
        let mut state = ChildLifecycleState::default();
        assert_eq!(
            project_child_lifecycle(Some("agent_settled"), false, false, &mut state, 1),
            ChildLifecycleAction::StartDrain
        );
        assert!(state.drain_armed);
        let mut state = ChildLifecycleState::default();
        assert_eq!(
            project_child_lifecycle(None, false, true, &mut state, 1),
            ChildLifecycleAction::StartDrain
        );
        assert!(state.clean_terminal_stop_received);
        let mut state = ChildLifecycleState::default();
        assert_eq!(
            project_child_lifecycle(Some("agent_end"), false, false, &mut state, 1),
            ChildLifecycleAction::CancelDrain
        );
    }

    #[test]
    fn compaction_after_final_waits_and_restarts_the_drain() {
        let mut state = ChildLifecycleState::default();
        assert_eq!(
            project_child_lifecycle(None, false, true, &mut state, 1_000),
            ChildLifecycleAction::StartDrain
        );
        assert!(state.drain_armed);
        // `compaction_start` is handled by the parser: it sets the wait flag
        // while the drain is armed.
        state.compaction_after_final_open = true;
        assert_eq!(
            project_child_lifecycle(Some("compaction_end"), false, false, &mut state, 2_000),
            ChildLifecycleAction::StartDrain
        );
        assert!(state.drain_armed);
        assert_eq!(state.drain_armed_at, Some(2_000));
        assert!(!state.compaction_after_final_open);
    }

    #[test]
    fn compaction_retry_cancels_the_drain_and_agent_start_clears_it() {
        let mut state = ChildLifecycleState::default();
        project_child_lifecycle(None, false, true, &mut state, 1_000);
        state.compaction_after_final_open = true;
        assert_eq!(
            project_child_lifecycle(Some("compaction_end"), true, false, &mut state, 2_000),
            ChildLifecycleAction::CancelDrain
        );
        assert!(!state.drain_armed);
        assert!(state.compaction_retry_active);
        assert_eq!(
            project_child_lifecycle(Some("agent_settled"), false, false, &mut state, 2_100),
            ChildLifecycleAction::None
        );
        assert_eq!(
            project_child_lifecycle(Some("agent_start"), false, false, &mut state, 2_200),
            ChildLifecycleAction::CancelDrain
        );
        assert!(!state.compaction_retry_active);
        assert!(!state.clean_terminal_stop_received);
    }

    #[test]
    fn parser_tracks_compaction_start_only_while_the_drain_is_armed() {
        let mut state = ChildRunState::default();
        state.process_line(r#"{"type":"compaction_start"}"#, 1_000);
        assert!(!state.lifecycle.compaction_after_final_open);
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}}"#,
            2_000,
        );
        assert!(state.lifecycle.drain_armed);
        state.process_line(r#"{"type":"compaction_start"}"#, 3_000);
        assert!(state.lifecycle.compaction_after_final_open);
        state.process_line(r#"{"type":"compaction_end","willRetry":false}"#, 4_000);
        assert!(!state.lifecycle.compaction_after_final_open);
        assert!(state.lifecycle.drain_armed);
        assert_eq!(state.lifecycle.drain_armed_at, Some(4_000));
    }

    #[test]
    fn line_reader_splits_on_newline_across_chunks() {
        let mut lines = Vec::new();
        let mut exceeded = false;
        {
            let mut reader = BoundedLineReader::new(
                "stdout",
                MAX_CHILD_PENDING_LINE_BYTES,
                |line| lines.push(line.to_string()),
                |_| exceeded = true,
            );
            reader.push(b"{\"a\":1}\n{\"b\"");
            reader.push(b":2}\n");
            reader.end();
        }
        assert_eq!(lines, vec![r#"{"a":1}"#, r#"{"b":2}"#]);
        assert!(!exceeded);
    }

    #[test]
    fn line_reader_enforces_limit_with_diagnostics() {
        let mut limits = Vec::new();
        {
            let mut reader =
                BoundedLineReader::new("stdout", 16, |_| {}, |limit| limits.push(limit.clone()));
            reader.push(b"0123456789abcdef");
            reader.push(b"GH\n");
            reader.end();
        }
        assert!(limits[0].observed_bytes >= 18);
        assert!(
            limits[0]
                .message()
                .starts_with("protocol_output_limit: child stdout line exceeded 16 bytes")
        );
    }

    #[test]
    fn parallel_tool_end_repoints_to_the_newest_and_preserves_ended_args() {
        let mut state = ChildRunState {
            mutation_tools: vec!["edit".to_string()],
            ..ChildRunState::default()
        };
        let start =
            |state: &mut ChildRunState, id: &str, tool: &str, args: serde_json::Value, ts| {
                state.process_line(
                    &serde_json::json!({
                        "type": "tool_execution_start",
                        "toolCallId": id,
                        "toolName": tool,
                        "args": args
                    })
                    .to_string(),
                    ts,
                );
            };
        start(
            &mut state,
            "a",
            "bash",
            serde_json::json!({"command":"sleep 10"}),
            10,
        );
        start(
            &mut state,
            "b",
            "edit",
            serde_json::json!({"path":"src/b.ts"}),
            11,
        );
        start(
            &mut state,
            "c",
            "read",
            serde_json::json!({"path":"src/c.ts"}),
            12,
        );
        assert_eq!(state.current_tool_call_id.as_deref(), Some("c"));
        // Ending an earlier call keeps the current display and records that
        // call's own preview.
        state.process_line(
            &serde_json::json!({
                "type": "tool_execution_end",
                "toolCallId": "a",
                "toolName": "bash",
                "isError": false
            })
            .to_string(),
            13,
        );
        assert_eq!(state.current_tool_call_id.as_deref(), Some("c"));
        assert_eq!(state.recent_tools.last().unwrap().tool, "bash");
        assert_eq!(state.recent_tools.last().unwrap().args, "sleep 10");
        assert_eq!(state.pending_tool_calls.len(), 2);
        // Ending the displayed call re-points to the newest survivor.
        state.process_line(
            &serde_json::json!({
                "type": "tool_execution_end",
                "toolCallId": "c",
                "toolName": "read",
                "isError": false
            })
            .to_string(),
            14,
        );
        assert_eq!(state.current_tool_call_id.as_deref(), Some("b"));
        assert_eq!(state.current_tool.as_deref(), Some("edit"));
        assert_eq!(state.current_tool_args.as_deref(), Some("src/b.ts"));
        assert_eq!(state.current_path.as_deref(), Some("src/b.ts"));
        assert_eq!(state.recent_tools.last().unwrap().tool, "read");
        assert_eq!(state.recent_tools.last().unwrap().args, "src/c.ts");
        assert_eq!(state.pending_tool_calls.len(), 1);
        // Ending the displayed call clears the slot.
        state.process_line(
            &serde_json::json!({
                "type": "tool_execution_end",
                "toolCallId": "b",
                "toolName": "edit",
                "isError": false
            })
            .to_string(),
            15,
        );
        assert_eq!(state.current_tool, None);
        assert!(state.pending_tool_calls.is_empty());
    }

    #[test]
    fn oversized_agent_end_projects_lifecycle_fields() {
        // An agent_end line larger than the limit but parseable by the
        // projection comes through with only type/willRetry.
        let mut lines = Vec::new();
        let mut limits = 0;
        {
            let mut reader = BoundedLineReader::new(
                "stdout",
                32,
                |line| lines.push(line.to_string()),
                |_| limits += 1,
            );
            let payload = format!(
                r#"{{"type":"agent_end","messages":["{}"],"willRetry":false}}"#,
                "x".repeat(64)
            );
            assert!(payload.len() > 32);
            reader.push(payload.as_bytes());
            reader.push(b"\n");
            reader.end();
        }
        assert_eq!(limits, 0);
        assert_eq!(lines, vec![r#"{"type":"agent_end","willRetry":false}"#]);
    }

    #[test]
    fn oversized_garbage_fails_the_limit() {
        let mut limits = 0;
        {
            let mut reader = BoundedLineReader::new("stdout", 16, |_| {}, |_| limits += 1);
            reader.push(b"not json at all!!!");
            reader.push(b"more junk\n");
        }
        assert_eq!(limits, 1);
    }

    fn assistant_message(texts: &[&str], stop_reason: &str, error: Option<&str>) -> Value {
        let content: Vec<Value> = texts
            .iter()
            .map(|t| serde_json::json!({"type": "text", "text": t}))
            .collect();
        serde_json::json!({
            "role": "assistant",
            "content": content,
            "stopReason": stop_reason,
            "errorMessage": error,
        })
    }

    #[test]
    fn final_output_takes_last_text_part_of_last_good_message() {
        let messages = vec![
            assistant_message(&["first"], "stop", None),
            assistant_message(&["middle", "the answer"], "stop", None),
        ];
        assert_eq!(get_final_output(&messages), "the answer");
        // Errored trailing messages are skipped.
        let messages = vec![
            assistant_message(&["good"], "stop", None),
            assistant_message(&["bad"], "error", Some("boom")),
        ];
        assert_eq!(get_final_output(&messages), "good");
        // Empty output for empty content.
        assert_eq!(get_final_output(&[]), "");
    }

    #[test]
    fn final_output_whole_message_for_acceptance_report() {
        let report = "Summary\n```acceptance-report\n{\"criteriaSatisfied\": true}\n```";
        let messages = vec![assistant_message(&[report, "final part"], "stop", None)];
        assert_eq!(get_final_output(&messages), format!("{report}\nfinal part"));
    }

    #[test]
    fn process_line_accumulates_usage_and_terminal_stop() {
        let mut state = ChildRunState::default();
        let outcome = state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"hi"}],"usage":{"input":10,"output":5,"cacheRead":2,"cacheWrite":1,"cost":{"total":0.25}},"model":"faux/1","stopReason":"stop"}}"#,
            0,
        );
        assert_eq!(outcome.lifecycle, ChildLifecycleAction::StartDrain);
        assert_eq!(state.usage_input, 10);
        assert_eq!(state.usage_output, 5);
        assert_eq!(state.usage_cost_total, 0.25);
        assert_eq!(state.model.as_deref(), Some("faux/1"));
        assert_eq!(state.messages.len(), 1);
        let outcome = state.process_line(r#"{"type":"agent_settled"}"#, 1);
        assert_eq!(outcome.lifecycle, ChildLifecycleAction::StartDrain);
        let outcome = state.process_line(r#"{"type":"agent_end","willRetry":true}"#, 2);
        assert_eq!(outcome.lifecycle, ChildLifecycleAction::CancelDrain);
        let outcome = state.process_line("not json", 3);
        assert_eq!(outcome.lifecycle, ChildLifecycleAction::None);
    }

    #[test]
    fn tool_call_in_final_message_is_not_terminal() {
        let mut state = ChildRunState::default();
        let message = serde_json::json!({
            "role": "assistant",
            "content": [{"type": "toolCall", "id": "t", "name": "read", "arguments": {}}],
            "stopReason": "stop"
        });
        let outcome = state.process_line(
            &serde_json::json!({
                "type": "message_end", "message": message
            })
            .to_string(),
            0,
        );
        assert_eq!(outcome.lifecycle, ChildLifecycleAction::None);
    }

    #[test]
    fn assistant_error_cleared_on_recovered_tool_use() {
        // #1919 / 3e9c36e3: a recovered request can finish via a terminating
        // tool, without a text stop.
        let mut state = ChildRunState::default();
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&[], "error", Some("provider transport failed")),
            })
            .to_string(),
            0,
        );
        assert_eq!(
            state.assistant_error.as_deref(),
            Some("provider transport failed")
        );
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "toolCall", "id": "t", "name": "read", "arguments": {}}],
                    "stopReason": "toolUse",
                },
            })
            .to_string(),
            1,
        );
        assert_eq!(state.assistant_error, None, "recovered via tool use");
    }

    #[test]
    fn assistant_error_cleared_on_terminal_stop_with_text() {
        let mut state = ChildRunState::default();
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&[], "error", Some("rate limit exceeded")),
            })
            .to_string(),
            0,
        );
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&["recovered after retry"], "stop", None),
            })
            .to_string(),
            1,
        );
        assert_eq!(state.assistant_error, None, "clean terminal text clears it");
    }

    #[test]
    fn assistant_error_survives_ambiguous_terminal_messages() {
        // Upstream recovered-assistant-error.test.ts: a toolUse stop without
        // an actual tool call does not clear; an error-bearing toolUse
        // response replaces rather than clears.
        let mut state = ChildRunState::default();
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&[], "error", Some("provider transport failed")),
            })
            .to_string(),
            0,
        );
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&[], "toolUse", None),
            })
            .to_string(),
            1,
        );
        assert_eq!(
            state.assistant_error.as_deref(),
            Some("provider transport failed")
        );
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "toolCall", "id": "t", "name": "read", "arguments": {}}],
                    "stopReason": "toolUse",
                    "errorMessage": "later provider failure",
                },
            })
            .to_string(),
            2,
        );
        assert_eq!(
            state.assistant_error.as_deref(),
            Some("later provider failure"),
            "a later errorMessage replaces the earlier one"
        );
    }

    #[test]
    fn assistant_error_survives_terminal_stop_without_text() {
        let mut state = ChildRunState::default();
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&[], "error", Some("rate limit exceeded")),
            })
            .to_string(),
            0,
        );
        state.process_line(
            &serde_json::json!({
                "type": "message_end",
                "message": assistant_message(&[""], "stop", None),
            })
            .to_string(),
            1,
        );
        assert_eq!(
            state.assistant_error.as_deref(),
            Some("rate limit exceeded"),
            "empty terminal text does not clear the error"
        );
    }

    #[test]
    fn empty_terminal_assistant_response_shapes() {
        // No content blocks + zero output tokens (v0.48 arm).
        let empty_blocks = serde_json::json!({
            "role": "assistant",
            "content": [],
            "stopReason": "stop",
            "usage": {"output": 0},
        });
        assert!(has_empty_terminal_assistant_response(&[empty_blocks]));
        // Empty text part + stop + final message (v0.66 #1921 arm).
        let empty_text = serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": ""}],
            "stopReason": "stop",
            "usage": {"output": 4},
        });
        assert!(has_empty_terminal_assistant_response(std::slice::from_ref(
            &empty_text
        )));
        // Same message but a later user/toolResult message follows: not final.
        assert!(!has_empty_terminal_assistant_response(&[
            empty_text.clone(),
            serde_json::json!({"role": "user", "content": []}),
        ]));
        // Non-empty text is a real terminal response.
        let with_text = serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "stopReason": "stop",
            "usage": {"output": 3},
        });
        assert!(!has_empty_terminal_assistant_response(&[with_text]));
        // Non-zero output tokens keep the v0.48 arm off.
        let tokens = serde_json::json!({
            "role": "assistant",
            "content": [],
            "stopReason": "stop",
            "usage": {"output": 7},
        });
        assert!(!has_empty_terminal_assistant_response(&[tokens]));
        // No assistant message at all.
        assert!(!has_empty_terminal_assistant_response(&[]));
    }

    #[test]
    fn empty_terminal_error_text_precedence() {
        let with_error = serde_json::json!({
            "role": "assistant",
            "content": [{"type": "text", "text": ""}],
            "stopReason": "stop",
            "errorMessage": "provider said no",
        });
        assert_eq!(
            format_empty_terminal_assistant_response_error(&[with_error]),
            "provider said no"
        );
        let non_stop = serde_json::json!({
            "role": "assistant",
            "content": [],
            "stopReason": "length",
        });
        assert_eq!(
            format_empty_terminal_assistant_response_error(&[non_stop]),
            "Subagent produced no output after terminal assistant stopReason \"length\"."
        );
        let plain = serde_json::json!({
            "role": "assistant",
            "content": [],
            "stopReason": "stop",
        });
        assert_eq!(
            format_empty_terminal_assistant_response_error(&[plain]),
            "Subagent produced no output (possible model cold-start or empty response)."
        );
    }

    fn budget(
        hard: u64,
        block: crate::p1::tool_budget::BlockList,
    ) -> crate::p1::tool_budget::ResolvedToolBudget {
        crate::p1::tool_budget::ResolvedToolBudget {
            hard,
            soft: None,
            block,
        }
    }

    #[test]
    fn tool_end_reads_the_failure_reason_out_of_the_result_object() {
        // The child wire nests an executed tool's result as
        // `{"content":[...],"structuredContent":...}`. Reading the object as
        // if it were the content array always produced an empty string, so
        // every mutating failure degraded to "mutating tool failed".
        let mut state = ChildRunState::default();
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"call-1","toolName":"edit","args":{"path":"src/a.ts"}}"#,
            1,
        );
        let outcome = state.process_line(
            r#"{"type":"tool_execution_end","toolCallId":"call-1","toolName":"edit","result":{"content":[{"type":"text","text":"EACCES: permission denied"}],"structuredContent":{}},"isError":true}"#,
            2,
        );
        let signal = outcome.tool_end.expect("tool end signal");
        assert!(signal.mutates, "edit with a path mutates");
        assert!(signal.is_error);
        assert_eq!(signal.error, "EACCES: permission denied");
    }

    #[test]
    fn tool_end_accepts_a_bare_content_array_and_a_nested_tool_result() {
        let mut state = ChildRunState::default();
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"call-2","toolName":"write","args":{"path":"a.txt"}}"#,
            1,
        );
        let outcome = state.process_line(
            r#"{"type":"tool_execution_end","toolCallId":"call-2","toolName":"write","result":[{"type":"text","text":"disk full"}],"isError":true}"#,
            2,
        );
        assert_eq!(outcome.tool_end.expect("tool end").error, "disk full");

        let mut state = ChildRunState::default();
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"call-3","toolName":"edit","args":{"path":"b.txt"}}"#,
            1,
        );
        let outcome = state.process_line(
            r#"{"type":"tool_execution_end","toolCallId":"call-3","toolName":"edit","result":{"content":[{"type":"tool_result","content":[{"type":"text","text":"read-only fs"}]}]},"isError":true}"#,
            2,
        );
        assert_eq!(outcome.tool_end.expect("tool end").error, "read-only fs");
    }

    #[test]
    fn tool_end_keeps_the_first_error_line_and_caps_it_at_180_chars() {
        let mut state = ChildRunState::default();
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"call-long","toolName":"edit","args":{"path":"a.ts"}}"#,
            1,
        );
        let long = "X".repeat(400);
        let payload = json!({
            "type": "tool_execution_end",
            "toolCallId": "call-long",
            "toolName": "edit",
            "result": {"content": [{"type": "text", "text": format!("\n  first line  \n{long}")}]},
            "isError": true,
        });
        let outcome = state.process_line(&payload.to_string(), 2);
        let signal = outcome.tool_end.expect("tool end signal");
        assert_eq!(signal.error, "first line");

        let mut state = ChildRunState::default();
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"call-180","toolName":"edit","args":{"path":"a.ts"}}"#,
            1,
        );
        let payload = json!({
            "type": "tool_execution_end",
            "toolCallId": "call-180",
            "toolName": "edit",
            "result": {"content": [{"type": "text", "text": "E".repeat(400)}]},
            "isError": true,
        });
        let outcome = state.process_line(&payload.to_string(), 2);
        assert_eq!(
            outcome.tool_end.expect("tool end").error.chars().count(),
            180
        );
    }

    #[test]
    fn live_tool_budget_reports_hard_reached_until_a_call_is_blocked() {
        let mut state = ChildRunState {
            // A block list narrower than the tools being called: the count
            // passes the hard cap without a blocked call.
            tool_budget_config: Some(budget(
                2,
                crate::p1::tool_budget::BlockList::Names(vec!["bash".to_string()]),
            )),
            ..ChildRunState::default()
        };
        for (index, _) in (0..3).enumerate() {
            state.process_line(
                &format!(
                    r#"{{"type":"tool_execution_start","toolCallId":"c{index}","toolName":"read","args":{{"path":"f{index}"}}}}"#
                ),
                1 + index as u64,
            );
        }
        let projection = state.tool_budget.expect("projection");
        assert_eq!(projection["outcome"], "hard-reached", "{projection}");
        assert_eq!(projection["toolCount"], 3);
        assert!(projection.get("blockedTool").is_none());
        assert!(!state.tool_budget_blocked);
    }

    #[test]
    fn live_tool_budget_switches_to_hard_blocked_on_the_blocked_tool_result() {
        let budget = budget(2, crate::p1::tool_budget::BlockList::All);
        let mut state = ChildRunState {
            tool_budget_config: Some(budget.clone()),
            ..ChildRunState::default()
        };
        for (index, tool) in ["read", "read", "bash"].into_iter().enumerate() {
            state.process_line(
                &format!(
                    r#"{{"type":"tool_execution_start","toolCallId":"c{index}","toolName":"{tool}","args":{{}}}}"#
                ),
                1 + index as u64,
            );
        }
        let blocked = crate::p1::tool_budget::tool_budget_blocked_message(&budget, "bash", 3);
        let line = serde_json::json!({
            "type": "message_end",
            "message": {
                "role": "toolResult",
                "toolName": "bash",
                "content": [{"type": "text", "text": blocked}],
                "isError": true,
            }
        });
        state.process_line(&line.to_string(), 10);
        let projection = state.tool_budget.expect("projection");
        assert_eq!(projection["outcome"], "hard-blocked", "{projection}");
        assert_eq!(projection["blockedTool"], "bash");
        assert_eq!(projection["toolCount"], 3);
        assert!(state.tool_budget_blocked);
    }

    #[test]
    fn a_different_budget_block_message_does_not_flip_the_projection() {
        let mut state = ChildRunState {
            tool_budget_config: Some(budget(5, crate::p1::tool_budget::BlockList::All)),
            ..ChildRunState::default()
        };
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"c0","toolName":"bash","args":{"command":"true"}}"#,
            1,
        );
        let foreign = "Tool budget hard limit reached after 99 tool calls (hard 98). The 'bash' tool is blocked so you can finalize from the context you already have.";
        let line = serde_json::json!({
            "type": "message_end",
            "message": {"role": "toolResult", "toolName": "bash", "content": [{"type": "text", "text": foreign}]}
        });
        state.process_line(&line.to_string(), 2);
        assert!(!state.tool_budget_blocked);
        assert_ne!(
            state.tool_budget.expect("projection")["outcome"],
            "hard-blocked"
        );
    }

    #[test]
    fn truncation_marker_and_caps() {
        let long = "a\n".repeat(10);
        let result = truncate_output(&long, 200_000, 5, Some("/tmp/out.md"));
        assert!(result.truncated);
        assert!(
            result
                .text
                .starts_with("[TRUNCATED: showing first 5 of 11 lines")
        );
        assert!(result.text.contains("- full output at /tmp/out.md]"));
        let big = "x".repeat(300 * 1024);
        let result = truncate_output(&big, 200 * 1024, 5000, None);
        assert!(result.truncated);
        assert_eq!(result.original_bytes, big.len());
        let short = "fine";
        let result = truncate_output(short, 200 * 1024, 5000, None);
        assert!(!result.truncated);
        assert_eq!(result.text, "fine");
    }
}
