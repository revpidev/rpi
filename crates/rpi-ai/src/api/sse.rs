//! Port of the SSE decoder (`iterateSseMessages`, `decodeSseLine`,
//! `consumeLine`, `flushSseEvent`) from
//! `packages/ai/src/api/anthropic-messages.ts` @ pi 0.82.1 (2efa728).
//!
//! Shared by every SSE-based adapter (anthropic-messages, google-vertex,
//! google-generative-ai, openai-completions, openai-responses,
//! azure-openai-responses, openai-codex-responses, mistral-conversations,
//! pi-messages): bytes are decoded incrementally (mirroring
//! `TextDecoder` with `{ stream: true }`, invalid sequences replaced with
//! U+FFFD), lines split on `\n` / `\r` / `\r\n`, `:` lines are comments,
//! multi-line `data:` fields join with `\n`, and a blank line dispatches the
//! event. [`SseDecoder::finish`] processes the unterminated tail and flushes a
//! trailing event, matching the upstream generator's end-of-stream behavior.
//!
//! v1.6.1 (#12224): the decoder is the one parser behind Anthropic, OpenAI
//! Codex, Mistral and pi-messages, and reads a large event arriving in many
//! chunks in time linear in its size (V110-08 R4.4.1): only the new bytes of
//! a chunk are searched for a line break, and the remaining buffer is moved
//! once per chunk instead of once per line. [`SseDecoder::buffer_copies`] and
//! [`SseDecoder::bytes_scanned`] expose both quantities as the R1.2 count
//! invariants (O(1) copies per chunk; scanned bytes <= fed bytes plus one
//! peeked LF per CRLF).
//!
//! v1.7.0 parity (KI-12, V110-11): a data-less block resets an empty event
//! name and its raw lines instead of dispatching `{event: "", data: ""}` or
//! carrying them into the next event, and the pending CRLF's LF is skipped
//! once per non-empty chunk (`sse.ts` `decodeText`/`flush`).

/// P2-4: hard cap on a single SSE line (an unterminated line grows the
/// decoder buffer without bound — a misbehaving gateway streaming bytes
/// without a newline would balloon host memory until the idle timeout).
/// 1 MiB is orders of magnitude above any legitimate provider event
/// (typical SSE events are < 64 KiB).
pub const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

/// A dispatched server-sent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSentEvent {
    /// The `event:` field, if present.
    pub event: Option<String>,
    /// All `data:` lines joined with `\n`.
    pub data: String,
    /// Raw lines that formed this event (for error reporting). Empty when the
    /// decoder was built with [`SseDecoder::without_raw_lines`]: an adapter
    /// that never reports raw lines does not pay a copy per line (R4.4.1).
    pub raw: Vec<String>,
}

#[derive(Default)]
struct DecoderState {
    event: Option<String>,
    data: Vec<String>,
    raw: Vec<String>,
    collect_raw: bool,
}

fn flush_sse_event(state: &mut DecoderState) -> Option<ServerSentEvent> {
    // Upstream `flush()` tests `!this.event && this.data.length === 0`: an
    // event name that was set but is empty does not count, so a data-less
    // block resets the name and the raw lines instead of dispatching an
    // empty event or carrying the name (and comment lines) into the next one
    // (KI-12; sse.test.ts "does not carry an empty event name into the next
    // event" / "drops comment lines of events without data").
    if state.event.as_deref().is_none_or(str::is_empty) && state.data.is_empty() {
        state.event = None;
        state.raw.clear();
        return None;
    }
    let event = ServerSentEvent {
        event: state.event.take(),
        data: state.data.join("\n"),
        raw: std::mem::take(&mut state.raw),
    };
    state.data.clear();
    Some(event)
}

fn decode_sse_line(line: &str, state: &mut DecoderState) -> Option<ServerSentEvent> {
    if line.is_empty() {
        return flush_sse_event(state);
    }

    if state.collect_raw {
        state.raw.push(line.to_owned());
    }
    if line.starts_with(':') {
        return None;
    }

    let delimiter_index = line.find(':');
    let field_name = match delimiter_index {
        Some(index) => &line[..index],
        None => line,
    };
    let mut value = match delimiter_index {
        Some(index) => &line[index + 1..],
        None => "",
    };
    if let Some(stripped) = value.strip_prefix(' ') {
        value = stripped;
    }

    if field_name == "event" {
        state.event = Some(value.to_owned());
    } else if field_name == "data" {
        state.data.push(value.to_owned());
    }

    None
}

/// Index of the first `\r` or `\n` in `text`, or `None`. One pass that
/// stops at the first break of either kind: two separate `find` calls would
/// each run to the end of a text that lacks their byte, which made a chunk
/// of many LF-terminated lines quadratic even after the cursor rewrite. The
/// 32-byte block skip is the vectorized fast path: a block whose bytes are
/// all above `\r` holds no break; any other block (control bytes included)
/// is scanned byte by byte.
fn next_line_break_index(text: &str) -> Option<usize> {
    const BLOCK: usize = 32;
    let (blocks, rest) = text.as_bytes().as_chunks::<BLOCK>();
    let mut offset = 0;
    for block in blocks {
        if block.iter().all(|byte| *byte > b'\r') {
            offset += BLOCK;
            continue;
        }
        // A control byte at or below `\r` is not a break: only `\r`/`\n`
        // end a line.
        if let Some(index) = block
            .iter()
            .position(|byte| *byte == b'\r' || *byte == b'\n')
        {
            return Some(offset + index);
        }
        offset += BLOCK;
    }
    rest.iter()
        .position(|byte| *byte == b'\r' || *byte == b'\n')
        .map(|index| offset + index)
}

/// Incremental SSE decoder over a byte stream.
pub struct SseDecoder {
    /// Undecoded byte tail (an incomplete UTF-8 sequence).
    utf8_tail: Vec<u8>,
    /// Decoded text not yet consumed as a full line.
    buffer: String,
    /// Bytes at the start of `buffer` already searched and known to hold no
    /// line break (the pending incomplete line). A chunk search starts here,
    /// so an event arriving in many chunks is searched once in total rather
    /// than once per chunk (#12224; V110-08 R4.4.1).
    scanned: usize,
    state: DecoderState,
    /// The last consumed line ended with a CR at the end of the chunk, so a
    /// leading LF of the next chunk completes that CRLF instead of starting
    /// an empty line (v1.6.1, #12224: a CRLF split across chunks must not end
    /// an event).
    skip_leading_lf: bool,
    /// Probe counters (V110-08 R1.2): moves of the remaining buffer and
    /// bytes examined by line-break searches.
    buffer_copies: u64,
    bytes_scanned: u64,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self {
            utf8_tail: Vec::new(),
            buffer: String::new(),
            scanned: 0,
            state: DecoderState {
                collect_raw: true,
                ..DecoderState::default()
            },
            skip_leading_lf: false,
            buffer_copies: 0,
            bytes_scanned: 0,
        }
    }
}

impl SseDecoder {
    /// Builds a decoder that collects raw lines (the default).
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a decoder that leaves [`ServerSentEvent::raw`] empty. For
    /// adapters that never report raw lines; the decoded fields are otherwise
    /// identical (R4.4.1: raw lines are kept only where error reporting needs
    /// them).
    pub fn without_raw_lines() -> Self {
        Self {
            state: DecoderState {
                collect_raw: false,
                ..DecoderState::default()
            },
            ..Self::default()
        }
    }

    /// Moves of the remaining (unconsumed) buffer since the decoder was
    /// built: O(1) per chunk (R1.2 / R6.2 "SSE remaining-buffer copies").
    pub fn buffer_copies(&self) -> u64 {
        self.buffer_copies
    }

    /// Bytes examined by line-break searches since the decoder was built:
    /// every fed byte is examined at most once (plus the peeked LF of each
    /// CRLF; an LF dropped by the CRLF-across-chunks rule and a tail line
    /// read by `finish` are not searched), never the pending buffer times
    /// the chunk count (R4.4.1 linear scan).
    pub fn bytes_scanned(&self) -> u64 {
        self.bytes_scanned
    }

    /// Decodes as much of the pending byte buffer as valid UTF-8 allows,
    /// replacing invalid sequences with U+FFFD (`TextDecoder` default). An
    /// incomplete trailing sequence stays buffered unless `flush` is set.
    fn decode_bytes(&mut self, flush: bool) -> String {
        let mut decoded = String::new();
        let mut bytes = std::mem::take(&mut self.utf8_tail);
        let mut offset = 0;
        while offset < bytes.len() {
            match std::str::from_utf8(&bytes[offset..]) {
                Ok(valid) => {
                    decoded.push_str(valid);
                    offset = bytes.len();
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    // invariant: from_utf8 guarantees bytes[..valid_up_to] is valid UTF-8
                    decoded.push_str(
                        std::str::from_utf8(&bytes[offset..offset + valid_up_to]).unwrap_or(""),
                    );
                    offset += valid_up_to;
                    match error.error_len() {
                        Some(invalid_len) => {
                            decoded.push('\u{FFFD}');
                            offset += invalid_len;
                        }
                        None => {
                            if flush {
                                decoded.push('\u{FFFD}');
                                offset = bytes.len();
                            } else {
                                // Incomplete trailing sequence: keep for the next chunk.
                                break;
                            }
                        }
                    }
                }
            }
        }
        bytes.drain(..offset);
        self.utf8_tail = bytes;
        decoded
    }

    /// Consumes every complete line of the buffer with a cursor and moves the
    /// remaining tail once: lines are sliced in place (no copy), the search
    /// for the next break starts at the first unexamined byte, and the single
    /// `drain(..cursor)` is the one move of the remaining buffer per chunk
    /// (design §5.4; upstream `decodeText` reads its pending line once).
    fn drain_lines(&mut self, events: &mut Vec<ServerSentEvent>) {
        let mut cursor = 0;
        loop {
            // Everything before `scanned` is the pending line and holds no
            // break; bytes after a consumed line are unexamined, so the
            // search starts at whichever is larger.
            let search_from = cursor.max(self.scanned);
            let Some(offset) = next_line_break_index(&self.buffer[search_from..]) else {
                // No break: the whole window was examined and stays pending.
                self.bytes_scanned += (self.buffer.len() - search_from) as u64;
                break;
            };
            // The bytes up to and including the break were examined; the LF
            // of a CRLF is peeked below and counted when consumed.
            self.bytes_scanned += offset as u64 + 1;
            let line_break_index = search_from + offset;
            let bytes = self.buffer.as_bytes();
            let is_cr = bytes[line_break_index] == b'\r';
            let mut next_index = line_break_index + 1;
            if is_cr {
                if next_index == self.buffer.len() {
                    // CR at the end of the decoded text: the LF may arrive in
                    // the next chunk. Consume the line now and skip a leading
                    // LF later (upstream `skipLeadingLf`).
                    self.skip_leading_lf = true;
                } else if bytes[next_index] == b'\n' {
                    self.bytes_scanned += 1;
                    next_index += 1;
                }
            }
            let line = &self.buffer[cursor..line_break_index];
            if let Some(event) = decode_sse_line(line, &mut self.state) {
                events.push(event);
            }
            cursor = next_index;
        }
        if cursor > 0 {
            self.buffer.drain(..cursor);
            self.buffer_copies += 1;
        }
        self.scanned = self.buffer.len();
    }

    /// Drops the LF that completes a CRLF split across chunks. `input_len` is
    /// the decoded length of this call's input: upstream `decodeText()`
    /// clears `skipLeadingLf` on any non-empty text, so a chunk holding only
    /// the LF completes the break and a later lone LF is a blank line (KI-12;
    /// the `\r`, `\n`, `\n` chunk boundary), rather than being dropped too.
    fn apply_skip_leading_lf(&mut self, input_len: usize) {
        if self.skip_leading_lf {
            if self.buffer.starts_with('\n') {
                self.buffer.remove(0);
                self.buffer_copies += 1;
                self.scanned = self.scanned.saturating_sub(1);
            }
            if input_len > 0 {
                self.skip_leading_lf = false;
            }
        }
    }

    /// Feeds a chunk of the response body; returns the events completed by
    /// it. Errors when the unterminated line tail exceeds
    /// [`MAX_SSE_LINE_BYTES`] (P2-4 — a malformed stream must not balloon
    /// host memory until the idle timeout).
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<ServerSentEvent>, String> {
        self.utf8_tail.extend_from_slice(bytes);
        let decoded = self.decode_bytes(false);
        self.buffer.push_str(&decoded);
        self.apply_skip_leading_lf(decoded.len());
        let mut events = Vec::new();
        self.drain_lines(&mut events);
        // Bound only the *unterminated* tail (drain first, check after): a
        // single chunk carrying several complete lines may legitimately
        // exceed the cap as a whole — rejecting it up front would fail a
        // well-formed stream on a fast local gateway with a large read
        // buffer.
        self.check_tail_bound()?;
        Ok(events)
    }

    /// End-of-stream flush: decode the byte tail, process the unterminated
    /// line tail, and dispatch a trailing event if one is pending.
    pub fn finish(mut self) -> Result<Vec<ServerSentEvent>, String> {
        let decoded = self.decode_bytes(true);
        self.buffer.push_str(&decoded);
        self.apply_skip_leading_lf(decoded.len());
        self.skip_leading_lf = false;
        let mut events = Vec::new();
        self.drain_lines(&mut events);
        self.check_tail_bound()?;
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            if let Some(event) = decode_sse_line(&line, &mut self.state) {
                events.push(event);
            }
        }
        if let Some(event) = flush_sse_event(&mut self.state) {
            events.push(event);
        }
        Ok(events)
    }

    /// P2-4: the unterminated tail must stay bounded — a stream of bytes
    /// with no newline ever arriving would otherwise grow the line buffer
    /// without limit. Checked *after* [`SseDecoder::drain_lines`] so only
    /// the tail (not a chunk of complete lines) is bounded.
    fn check_tail_bound(&self) -> Result<(), String> {
        if self.buffer.len() > MAX_SSE_LINE_BYTES {
            return Err(format!(
                "SSE line exceeds {MAX_SSE_LINE_BYTES} bytes without a newline — \
                 malformed stream"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(chunks: &[&[u8]]) -> Vec<ServerSentEvent> {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(decoder.feed(chunk).unwrap());
        }
        events.extend(decoder.finish().unwrap());
        events
    }

    #[test]
    fn test_basic_event_dispatch() {
        let events = feed_all(&[b"event: message_start\ndata: {\"a\":1}\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message_start"));
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(
            events[0].raw,
            vec!["event: message_start", "data: {\"a\":1}"]
        );
    }

    #[test]
    fn test_multiline_data_joined_with_newline() {
        let events = feed_all(&[b"data: first\ndata: second\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, None);
        assert_eq!(events[0].data, "first\nsecond");
    }

    #[test]
    fn test_comment_and_crlf_and_lone_cr() {
        // Comment lines are ignored; CRLF and lone CR both terminate lines.
        let events = feed_all(&[b": comment\r\ndata: a\r\n\r\ndata: b\r\r"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "a");
        assert_eq!(events[1].data, "b");
        // The comment is part of the first event's raw lines upstream.
        assert_eq!(events[0].raw, vec![": comment", "data: a"]);
    }

    /// v1.6.1 (#12224): a CRLF split across chunks must not end the event at
    /// the CR; the LF belongs to the same line break, not a blank line.
    #[test]
    fn test_crlf_split_across_chunks_does_not_end_the_event() {
        let mut decoder = SseDecoder::new();
        let events = decoder.feed(b"data: first\r").expect("feed");
        assert!(
            events.is_empty(),
            "no event before the blank line: {events:?}"
        );
        // The leading LF completes the CRLF of `data: first`; it must not be
        // read as an empty line that dispatches the event early.
        let events = decoder.feed(b"\ndata: second\r\n\r\n").expect("feed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "first\nsecond");
    }

    fn expected_event(event: Option<&str>, data: &str, raw: &[&str]) -> ServerSentEvent {
        ServerSentEvent {
            event: event.map(str::to_owned),
            data: data.to_owned(),
            raw: raw.iter().map(|line| (*line).to_owned()).collect(),
        }
    }

    /// `packages/ai/test/sse.test.ts` "does not carry an empty event name into
    /// the next event" @ fb0fe823: an `event:` line with an empty name is
    /// neither dispatched as an empty event nor carried into the next one
    /// (KI-12; rpi used to dispatch `{event: "", data: ""}` first).
    #[test]
    fn empty_event_name_is_not_carried_into_the_next_event() {
        let events = feed_all(&[b"event:\n\ndata: x\n\n"]);
        assert_eq!(events, vec![expected_event(None, "x", &["data: x"])]);
    }

    /// `packages/ai/test/sse.test.ts` "drops comment lines of events without
    /// data" @ fb0fe823: the comment belongs to a data-less block and is
    /// dropped with it, not merged into the next event's raw lines (KI-12).
    #[test]
    fn comment_lines_of_dataless_events_are_dropped() {
        let events = feed_all(&[b": ping\n\ndata: x\n\n"]);
        assert_eq!(events, vec![expected_event(None, "x", &["data: x"])]);
        // A comment inside an event that has data stays in its raw lines.
        let events = feed_all(&[b": keepalive\ndata: y\n\n"]);
        assert_eq!(events[0].raw, vec![": keepalive", "data: y"]);
    }

    /// `\r`, `\n`, `\n` as three chunks: the first LF completes the CRLF,
    /// the second is a blank line that dispatches the event (upstream clears
    /// `skipLeadingLf` on any non-empty text; KI-12). rpi used to drop the
    /// second LF as well and leave the event pending.
    #[test]
    fn lone_lf_after_a_split_crlf_is_a_blank_line() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(b"data: a\r").expect("feed").is_empty());
        assert!(
            decoder.feed(b"\n").expect("feed").is_empty(),
            "the LF completes the CRLF, not a blank line"
        );
        assert_eq!(
            decoder.feed(b"\n").expect("feed"),
            vec![expected_event(None, "a", &["data: a"])],
            "the lone LF after the split CRLF ends the event"
        );
    }

    /// Lone CR still terminates lines, including across chunks.
    #[test]
    fn test_lone_cr_across_chunks() {
        let events = feed_all(&[b"data: a\r", b"\rdata: b\r\r"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "a");
        assert_eq!(events[1].data, "b");
    }

    #[test]
    fn test_split_across_chunks() {
        let events = feed_all(&[b"data: hel", b"lo wor", b"ld\n\ndata: 2\n\n"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "hello world");
        assert_eq!(events[1].data, "2");
    }

    #[test]
    fn test_utf8_split_across_chunks() {
        // "🙈" is 4 bytes; split inside the sequence.
        let full = "data: 🙈\n\n";
        let bytes = full.as_bytes();
        let cut = "data: ".len() + 2;
        let events = feed_all(&[&bytes[..cut], &bytes[cut..]]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "🙈");
    }

    #[test]
    fn test_trailing_event_without_blank_line() {
        // Stream ends without the dispatching blank line: finish() flushes.
        let events = feed_all(&[b"event: message_stop\ndata: {}"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message_stop"));
    }

    #[test]
    fn test_data_without_event_and_space_handling() {
        // `data:` with no space and with a space both decode; a second leading
        // space is significant.
        let events = feed_all(&[b"data:nospace\n\ndata:  two-spaces\n\n"]);
        assert_eq!(events[0].data, "nospace");
        assert_eq!(events[1].data, " two-spaces");
    }

    #[test]
    fn test_invalid_utf8_replaced() {
        let events = feed_all(&[b"data: a\xffb\n\n"]);
        assert_eq!(events[0].data, "a\u{FFFD}b");
    }
}

#[cfg(test)]
mod line_bound_tests {
    use super::*;

    /// P2-4: a stream of bytes with no newline ever arriving must error at
    /// the 1 MiB line cap instead of growing the buffer unboundedly.
    #[test]
    fn unterminated_line_over_cap_errors() {
        let mut decoder = SseDecoder::new();
        // Fill below the cap first — still fine.
        let chunk = "x".repeat(64 * 1024);
        assert!(decoder.feed(chunk.as_bytes()).is_ok());
        // Cross the cap without any newline.
        let big = "y".repeat(MAX_SSE_LINE_BYTES);
        let result = decoder.feed(big.as_bytes());
        assert!(
            result.is_err(),
            "over-cap unterminated line must error, not buffer"
        );
    }

    /// Legitimate large events below the cap still decode normally.
    #[test]
    fn large_line_below_cap_decodes() {
        let mut decoder = SseDecoder::new();
        let payload = "a".repeat(512 * 1024);
        let line = format!("data: {payload}\n\n");
        let events = decoder.feed(line.as_bytes()).expect("below cap");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, payload);
    }

    /// rc.12 review (P2): the cap bounds the *unterminated tail*, not the
    /// chunk — a single read carrying several complete events whose total
    /// exceeds 1 MiB is a well-formed stream and must decode.
    #[test]
    fn multi_complete_lines_chunk_over_total_cap_decodes() {
        let mut decoder = SseDecoder::new();
        // Three ~384 KiB events: 1 152 KiB total > 1 MiB, each individually
        // far below the per-line cap and newline-terminated.
        let payload = "b".repeat(384 * 1024);
        let chunk = format!("data: {payload}\n\ndata: {payload}\n\ndata: {payload}\n\n");
        let events = decoder
            .feed(chunk.as_bytes())
            .expect("complete lines decode");
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event.data == payload));
        // Nothing left buffered: the tail check trivially passes.
        assert!(decoder.finish().expect("finish ok").is_empty());
    }

    /// rc.12 review (P1): the panic trigger pinned at the decoder level — a
    /// tail of exactly `MAX_SSE_LINE_BYTES` bytes (feed passes: `>` strict)
    /// ending in an incomplete UTF-8 sequence; `finish()` flushes U+FFFD
    /// (3 bytes) pushing it over the cap and must return `Err`, never
    /// panic. Adapters propagate this as a terminal fail-fast error.
    #[test]
    fn finish_cap_sized_tail_with_incomplete_utf8_errors() {
        let mut decoder = SseDecoder::new();
        let mut body = Vec::with_capacity(MAX_SSE_LINE_BYTES);
        body.extend_from_slice(b"data: ");
        body.resize(MAX_SSE_LINE_BYTES - 1, b'x');
        body.push(0xF0); // incomplete 4-byte sequence start
        assert_eq!(body.len(), MAX_SSE_LINE_BYTES);
        assert!(decoder.feed(&body).is_ok(), "tail at the cap passes feed");
        let result = decoder.finish();
        assert!(
            result.is_err(),
            "finish must fail after the U+FFFD flush crosses the cap"
        );
    }
}

#[cfg(test)]
mod linear_read_tests {
    use super::*;

    /// `packages/ai/test/sse.test.ts` "gives the same events for every
    /// chunking and line ending" @ fb0fe823 (#12451, closes #12224).
    #[test]
    fn same_events_for_every_chunking_and_line_ending() {
        let mut expected = vec![
            ServerSentEvent {
                event: Some("delta".to_owned()),
                data: "{\"a\":\n \"é\"}".to_owned(),
                raw: vec![
                    ": keepalive".to_owned(),
                    "event: delta".to_owned(),
                    "data: {\"a\":".to_owned(),
                    "data:  \"é\"}".to_owned(),
                ],
            },
            ServerSentEvent {
                event: None,
                data: "tail".to_owned(),
                raw: vec!["data: tail".to_owned()],
            },
        ];
        // The third event carries control bytes below `\n` (tab, U+0001) so
        // the line-break search meets a non-break control byte in its block.
        expected.push(ServerSentEvent {
            event: None,
            data: "tab\there\u{1}x".to_owned(),
            raw: vec!["data: tab\there\u{1}x".to_owned()],
        });
        for separator in ["\n", "\r\n", "\r"] {
            let text = [
                ": keepalive",
                "event: delta",
                "data: {\"a\":",
                "data:  \"é\"}",
                "",
                "data: tail",
                "",
                "data: tab\there\u{1}x",
                "",
            ]
            .join(separator);
            let bytes = text.as_bytes();
            for chunk_size in 1..=bytes.len() {
                let mut decoder = SseDecoder::new();
                let mut events = Vec::new();
                for chunk in bytes.chunks(chunk_size) {
                    events.extend(decoder.feed(chunk).expect("feed"));
                }
                events.extend(decoder.finish().expect("finish"));
                assert_eq!(
                    events, expected,
                    "separator {separator:?}, chunk size {chunk_size}"
                );
            }
        }
    }

    /// The line-break search finds the first of either break at every block
    /// position and ignores control bytes below `\n`.
    #[test]
    fn line_break_search_covers_block_positions_and_control_bytes() {
        let long = "a".repeat(200);
        for position in [0usize, 1, 30, 31, 32, 33, 63, 64, 100, 199] {
            for byte in b"\r\n" {
                let mut text = long.clone();
                text.replace_range(position..position + 1, &(*byte as char).to_string());
                assert_eq!(
                    next_line_break_index(&text),
                    Some(position),
                    "{byte} at {position}"
                );
            }
        }
        assert_eq!(next_line_break_index(""), None);
        assert_eq!(next_line_break_index(&long), None);
        assert_eq!(next_line_break_index(&"\u{1}\t\0".repeat(40)), None);
        assert_eq!(
            next_line_break_index(&format!("{}\r", "\u{1}".repeat(40))),
            Some(40)
        );
        assert_eq!(
            next_line_break_index(&format!("{}\n", "\t".repeat(65))),
            Some(65)
        );
        assert_eq!(next_line_break_index("\r\n"), Some(0));
        assert_eq!(next_line_break_index("\n\r"), Some(0));
    }

    /// R4.4.1 / R6.2 count invariant: a chunk carrying many events moves the
    /// remaining buffer once, not once per line (O(1) copies per chunk).
    #[test]
    fn many_events_in_one_chunk_cost_one_buffer_copy() {
        let mut decoder = SseDecoder::new();
        let chunk = "data: x\n\n".repeat(10_000);
        let events = decoder.feed(chunk.as_bytes()).expect("feed");
        assert_eq!(events.len(), 10_000);
        assert_eq!(
            decoder.buffer_copies(),
            1,
            "one move of the remaining tail per chunk"
        );
        // Each of the 20,000 lines is searched once: scanned == fed.
        assert_eq!(decoder.bytes_scanned(), chunk.len() as u64);
    }

    /// A large event arriving in many chunks searches only the new bytes:
    /// the bytes examined stay within twice the bytes fed (the shape of the
    /// upstream MCP regression) and no chunk moves the buffer more than
    /// once.
    #[test]
    fn large_event_in_chunks_scans_only_the_new_bytes() {
        let payload = "a".repeat(1024 * 1024);
        let line = format!("data: {payload}\n\n");
        let bytes = line.as_bytes();
        let mut decoder = SseDecoder::new();
        let mut max_copies_per_chunk = 0;
        let mut events = Vec::new();
        for chunk in bytes.chunks(4096) {
            let before = decoder.buffer_copies();
            events.extend(decoder.feed(chunk).expect("feed"));
            max_copies_per_chunk = max_copies_per_chunk.max(decoder.buffer_copies() - before);
        }
        let copies = decoder.buffer_copies();
        let scanned = decoder.bytes_scanned();
        let fed = bytes.len() as u64;
        // Every byte is examined (the lower bound keeps the counter honest)
        // and none more than once apart from the CRLF peeks this LF-only
        // stream never makes.
        assert!(
            max_copies_per_chunk <= 1 && scanned == fed && copies == 1 && scanned <= 2 * fed,
            "max copies per chunk {max_copies_per_chunk}, copies {copies}, \
             scanned {scanned} of {fed} fed"
        );
        events.extend(decoder.finish().expect("finish"));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, payload);
    }

    /// Raw lines are kept only where an adapter reports them (R4.4.1); the
    /// decoded fields are the same either way.
    #[test]
    fn without_raw_lines_decodes_the_same_fields() {
        let body = b"event: delta\ndata: a\ndata: b\n\n";
        let mut plain = SseDecoder::new();
        let mut lean = SseDecoder::without_raw_lines();
        let plain_events = plain.feed(body).expect("feed");
        let lean_events = lean.feed(body).expect("feed");
        assert_eq!(
            plain_events[0].raw,
            vec!["event: delta", "data: a", "data: b"]
        );
        assert!(lean_events[0].raw.is_empty());
        assert_eq!(plain_events[0].event, lean_events[0].event);
        assert_eq!(plain_events[0].data, lean_events[0].data);
    }

    /// Development timing (ignored): a 4 MiB event (four `data:` lines, each
    /// under the 1 MiB line cap) in 64 KiB chunks and a chunk of many small
    /// events, both linear after V110-08.
    #[test]
    #[ignore = "timing probe: run explicitly with --ignored --nocapture"]
    fn large_event_chunking_timing() {
        let payload = "a".repeat(1024 * 1024 - 16);
        let line =
            format!("data: {payload}\ndata: {payload}\ndata: {payload}\ndata: {payload}\n\n");
        let bytes = line.as_bytes();
        let started = std::time::Instant::now();
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in bytes.chunks(64 * 1024) {
            events.extend(decoder.feed(chunk).expect("feed"));
        }
        events.extend(decoder.finish().expect("finish"));
        let large = started.elapsed();
        assert_eq!(events.len(), 1);
        let chunk = "data: x\n\n".repeat(100_000);
        let started = std::time::Instant::now();
        let events = SseDecoder::new().feed(chunk.as_bytes()).expect("feed");
        let many = started.elapsed();
        assert_eq!(events.len(), 100_000);
        eprintln!("sse: 4 MiB event in 64 KiB chunks {large:?}; 100k events in one chunk {many:?}");
    }
}
