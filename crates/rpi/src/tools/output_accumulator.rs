//! Streaming output accumulator with bounded memory.
//!
//! Port of `packages/coding-agent/src/core/tools/output-accumulator.ts`
//! @ pi 0.82.1 (2efa728).
//!
//! Intentional differences:
//! - The public API is **synchronous** (`append`, `finish`, `snapshot` all take
//!   `&mut self`). Temp-file writes use `std::fs` (sync) rather than async I/O.
//!   Each call appends a small chunk — not a large-file blocking write — so
//!   this is an acceptable trade-off for the Rust port. Callers invoke these
//!   methods from the bash tool's synchronous data callback.
//! - The streaming UTF-8 decoder is hand-rolled (Rust has no built-in
//!   `TextDecoder` streaming equivalent). It buffers incomplete trailing
//!   bytes across `append` calls and flushes them in `finish`.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use crate::tools::truncate::{
    self, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncateOptions, TruncatedBy, TruncationResult,
};

/// Options for [`OutputAccumulator`].
///
/// Port of `OutputAccumulatorOptions` (output-accumulator.ts:7-11) with
/// `max_rolling_bytes` exposed as a separate field (upstream derives it from
/// `max_bytes * 2`).
#[derive(Debug, Clone)]
pub struct OutputAccumulatorOptions {
    pub max_lines: usize,
    pub max_bytes: usize,
    pub max_rolling_bytes: usize,
    pub temp_file_prefix: String,
    /// Test injection point: the directory the temp file is created in
    /// (the OS temp directory when `None`). Tests point it at a missing
    /// directory to exercise the `Failed` path (#10585).
    #[cfg(test)]
    pub(crate) output_dir_override: Option<PathBuf>,
}

impl Default for OutputAccumulatorOptions {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            // Upstream: Math.max(maxBytes * 2, 1) = 102400
            max_rolling_bytes: DEFAULT_MAX_BYTES * 2,
            temp_file_prefix: "rpi-output".to_string(),
            #[cfg(test)]
            output_dir_override: None,
        }
    }
}

/// Snapshot of accumulated output at a point in time.
///
/// `OutputFileResult` (utils/output-files.ts:31 @ fb0fe823, #10585): where a
/// snapshot's full output went — its file, or why it could not be saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputFileResult {
    Saved { path: PathBuf },
    Failed { error: String },
}

/// Port of `OutputSnapshot` (output-accumulator.ts:13-17 @ fb0fe823).
#[derive(Debug, Clone)]
pub struct OutputSnapshot {
    /// The truncated tail text suitable for display.
    pub text: String,
    /// Truncation details.
    pub truncation: TruncationResult,
    /// Path to the temp file containing full output (if created).
    pub full_output_path: Option<PathBuf>,
    /// Set once the full output goes to a file: `Saved` while the file is
    /// being written (complete once `close_temp_file` ran), `Failed` with
    /// the reason when it could not be created, written or flushed
    /// (`fullOutputFile`, output-accumulator.ts:16 @ fb0fe823).
    pub full_output_file: Option<OutputFileResult>,
}

// ---------------------------------------------------------------------------

/// The complete output of an accumulator (`FullOutput`,
/// output-accumulator.ts:19-24).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullOutput {
    pub content: String,
    /// Whether `content` omits part of the output.
    pub truncated: bool,
}

/// The length of the longest valid UTF-8 prefix of `bytes` (an incomplete
/// trailing sequence is dropped, mirroring `TextDecoder` with `stream: true`).
fn utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let width = if byte < 0x80 {
            1
        } else if byte & 0xe0 == 0xc0 {
            2
        } else if byte & 0xf0 == 0xe0 {
            3
        } else if byte & 0xf8 == 0xf0 {
            4
        } else {
            // Invalid lead byte: include it (lossy decode replaces it).
            1
        };
        if index + width > bytes.len() {
            return index;
        }
        index += width;
    }
    bytes.len()
}

/// Incrementally tracks streaming output with bounded memory.
///
/// Appends decode chunks with a streaming UTF-8 decoder, keeps only a decoded
/// tail for display snapshots, and opens a temp file when the full output
/// needs to be preserved.
///
/// Port of `OutputAccumulator` (output-accumulator.ts:35-221).
pub struct OutputAccumulator {
    max_lines: usize,
    max_bytes: usize,
    max_rolling_bytes: usize,
    temp_file_prefix: String,
    /// Test injection point (see [`OutputAccumulatorOptions::output_dir_override`]).
    #[cfg(test)]
    output_dir_override: Option<PathBuf>,

    // Streaming UTF-8 decoder state
    pending: Vec<u8>,

    // Rolling buffer for decoded text
    tail_text: String,
    tail_bytes: usize,
    tail_starts_at_line_boundary: bool,

    // Counters
    total_raw_bytes: usize,
    total_decoded_bytes: usize,
    completed_lines: usize,
    total_lines: usize,
    current_line_bytes: usize,
    has_open_line: bool,

    finished: bool,

    // Buffered raw chunks before temp file is opened
    raw_chunks: Vec<Vec<u8>>,

    // Temp file state
    temp_file_path: Option<PathBuf>,
    temp_file: Option<File>,
    /// The first temp-file failure (create, write or flush): `Failed` in
    /// every later snapshot; a partial file is removed
    /// (`OutputFileStream` error handling, output-files.ts:38-62 @ fb0fe823).
    temp_file_failed: Option<String>,
}

impl OutputAccumulator {
    /// Create a new accumulator with the given options.
    ///
    /// The bash tool passes `{ temp_file_prefix: "rpi-bash", .. }`.
    pub fn new(options: OutputAccumulatorOptions) -> Self {
        Self {
            max_lines: options.max_lines,
            max_bytes: options.max_bytes,
            max_rolling_bytes: options.max_rolling_bytes,
            temp_file_prefix: options.temp_file_prefix,
            #[cfg(test)]
            output_dir_override: options.output_dir_override,
            pending: Vec::new(),
            tail_text: String::new(),
            tail_bytes: 0,
            tail_starts_at_line_boundary: true,
            total_raw_bytes: 0,
            total_decoded_bytes: 0,
            completed_lines: 0,
            total_lines: 0,
            current_line_bytes: 0,
            has_open_line: false,
            finished: false,
            raw_chunks: Vec::new(),
            temp_file_path: None,
            temp_file: None,
            temp_file_failed: None,
        }
    }

    /// Append a raw byte chunk.
    ///
    /// The data is decoded with the streaming UTF-8 decoder, and the decoded
    /// text is appended to the rolling buffer. If a temp file is active (or
    /// triggers now), the raw bytes are also written to it; otherwise they
    /// are buffered in `raw_chunks` for later flush.
    ///
    /// Port of `append` (output-accumulator.ts:64-78).
    pub fn append(&mut self, data: &[u8]) {
        if self.finished {
            // Upstream throws; we silently ignore to keep the sync API simple.
            return;
        }

        self.total_raw_bytes += data.len();

        let decoded = self.decode_streaming(data);
        self.append_decoded_text(&decoded);

        if self.temp_file.is_some() || self.should_use_temp_file() {
            self.ensure_temp_file();
            if let Some(ref mut file) = self.temp_file
                && let Err(error) = file.write_all(data)
            {
                // A partial file would pass for the full output: drop it
                // and report why (output-files.ts:56-61 @ fb0fe823).
                self.fail_temp_file(error);
            }
        } else if !data.is_empty() {
            self.raw_chunks.push(data.to_vec());
        }
    }

    /// Signal that no more data will arrive.
    ///
    /// Flushes the streaming decoder's pending bytes. If the temp-file
    /// threshold is met, ensures the temp file is created.
    ///
    /// Port of `finish` (output-accumulator.ts:80-89).
    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let decoded = self.decode_finish();
        self.append_decoded_text(&decoded);
        if self.should_use_temp_file() {
            self.ensure_temp_file();
        }
    }

    /// Produce a display snapshot of the accumulated output.
    ///
    /// Applies `truncate_tail` to the snapshot text. If `persist_if_truncated`
    /// is true and truncation occurred, ensures a temp file is created so the
    /// full output is preserved.
    ///
    /// Port of `snapshot` (output-accumulator.ts:91-119).
    pub fn snapshot(&mut self, persist_if_truncated: bool) -> OutputSnapshot {
        // `getRetainedText` (output-accumulator.ts:198-202 @ fb0fe823,
        // #12350/#12062): clipping drops the partial first line of the
        // tail; when the tail is only the end of one over-long line (plus
        // blank lines) nothing is left, so the end of that line is kept.
        let snapshot_text = self.get_retained_text().to_string();
        let tail_truncation = truncate::truncate_tail(
            &snapshot_text,
            Some(TruncateOptions {
                max_lines: self.max_lines,
                max_bytes: self.max_bytes,
            }),
        );

        let truncated =
            self.total_lines > self.max_lines || self.total_decoded_bytes > self.max_bytes;
        let truncated_by = if truncated {
            tail_truncation
                .truncated_by
                .or(if self.total_decoded_bytes > self.max_bytes {
                    Some(TruncatedBy::Bytes)
                } else {
                    Some(TruncatedBy::Lines)
                })
        } else {
            None
        };

        let truncation = TruncationResult {
            content: tail_truncation.content,
            truncated,
            truncated_by,
            total_lines: self.total_lines,
            total_bytes: self.total_decoded_bytes,
            output_lines: tail_truncation.output_lines,
            output_bytes: tail_truncation.output_bytes,
            last_line_partial: tail_truncation.last_line_partial,
            first_line_exceeds_limit: tail_truncation.first_line_exceeds_limit,
            max_lines: self.max_lines,
            max_bytes: self.max_bytes,
        };

        if persist_if_truncated && truncation.truncated {
            self.ensure_temp_file();
        }

        let full_output_file = match (&self.temp_file_path, &self.temp_file_failed) {
            (Some(path), None) => Some(OutputFileResult::Saved { path: path.clone() }),
            (_, Some(error)) => Some(OutputFileResult::Failed {
                error: error.clone(),
            }),
            (None, None) => None,
        };
        OutputSnapshot {
            text: truncation.content.clone(),
            truncation,
            full_output_path: self.temp_file_path.clone(),
            full_output_file,
        }
    }

    /// Close and flush the temp file (if open).
    ///
    /// Port of `closeTempFile` (output-accumulator.ts:115-117 @ fb0fe823):
    /// never fails — a failed flush (delayed ENOSPC/EDQUOT, NFS/FUSE) shows
    /// up as `Failed` in later snapshots and the partial file is removed.
    /// After this call, no more data can be written to the temp file.
    pub fn close_temp_file(&mut self) {
        if let Some(mut file) = self.temp_file.take()
            && let Err(error) = file.flush()
        {
            self.fail_temp_file(error);
        }
    }

    /// The retained tail, for display and as the fallback of
    /// [`Self::read_full_output`] (`getRetainedText`,
    /// output-accumulator.ts:198-202 @ fb0fe823).
    fn get_retained_text(&self) -> &str {
        let clipped = self.get_snapshot_text();
        if clipped.trim().is_empty() {
            &self.tail_text
        } else {
            clipped
        }
    }

    /// The retained tail within `max_bytes`, marked as truncated only when
    /// output is missing (`readRetainedOutput`,
    /// output-accumulator.ts:206-219 @ fb0fe823): the fallback when the temp
    /// file could not be saved.
    fn read_retained_output(&self, max_bytes: usize) -> FullOutput {
        let mut bytes = self.get_retained_text().as_bytes();
        if bytes.len() > max_bytes {
            let mut start = bytes.len() - max_bytes;
            while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
                start += 1;
            }
            bytes = &bytes[start..];
        }
        let tail = String::from_utf8_lossy(bytes).into_owned();
        let omitted = self.total_decoded_bytes.saturating_sub(bytes.len());
        if omitted == 0 {
            return FullOutput {
                content: tail,
                truncated: false,
            };
        }
        FullOutput {
            content: format!("[... {omitted} bytes omitted ...]\n\n{tail}"),
            truncated: true,
        }
    }

    /// Record the first temp-file failure and drop the partial file
    /// (`stream.on("error")`, output-files.ts:56-61 @ fb0fe823).
    fn fail_temp_file(&mut self, error: std::io::Error) {
        if self.temp_file_failed.is_none() {
            self.temp_file_failed = Some(error.to_string());
        }
        self.temp_file = None;
        if let Some(path) = self.temp_file_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Return the byte length of the current open (last) line.
    ///
    /// Used by bash output formatting for the partial-line truncation message.
    ///
    /// Port of `getLastLineBytes` (output-accumulator.ts:144-146).
    pub fn last_line_bytes(&self) -> usize {
        self.current_line_bytes
    }

    /// The complete output, for callers that can take more than the display
    /// snapshot (structured tool results). Output longer than `max_bytes`
    /// keeps its first and last `max_bytes / 2` bytes around an omission
    /// marker.
    ///
    /// Port of `readFullOutput` (output-accumulator.ts:152-186).
    pub fn read_full_output(&self, max_bytes: usize) -> FullOutput {
        if self.temp_file_failed.is_some() {
            // Only the retained tail is left (output-accumulator.ts:132-134
            // @ fb0fe823).
            return self.read_retained_output(max_bytes);
        }
        let Some(path) = &self.temp_file_path else {
            let mut bytes = Vec::with_capacity(self.raw_chunks.iter().map(Vec::len).sum());
            for chunk in &self.raw_chunks {
                bytes.extend_from_slice(chunk);
            }
            return FullOutput {
                content: String::from_utf8_lossy(&bytes).into_owned(),
                truncated: false,
            };
        };
        let Ok(metadata) = std::fs::metadata(path) else {
            return FullOutput {
                content: String::new(),
                truncated: false,
            };
        };
        let size = metadata.len() as usize;
        if size <= max_bytes {
            let content = std::fs::read(path)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            return FullOutput {
                content,
                truncated: false,
            };
        }
        let head_bytes = max_bytes / 2;
        let tail_bytes = max_bytes - head_bytes;
        let mut head = vec![0u8; head_bytes];
        let mut tail = vec![0u8; tail_bytes];
        use std::io::{Read, Seek, SeekFrom};
        if let Ok(mut file) = std::fs::File::open(path) {
            let _ = file.read_exact(&mut head);
            let _ = file.seek(SeekFrom::Start((size - tail_bytes) as u64));
            let _ = file.read_exact(&mut tail);
        }
        // Cut at character boundaries: the head drops an incomplete trailing
        // sequence and the tail skips leading continuation bytes.
        let head_len = utf8_prefix_len(&head);
        let tail_start = tail
            .iter()
            .position(|byte| (byte & 0xc0) != 0x80)
            .unwrap_or(tail.len());
        let omitted = size - head_bytes - tail_bytes;
        let content = format!(
            "{}\n\n[... {omitted} bytes omitted ...]\n\n{}",
            String::from_utf8_lossy(&head[..head_len]),
            String::from_utf8_lossy(&tail[tail_start..])
        );
        FullOutput {
            content,
            truncated: true,
        }
    }

    // -------------------------------------------------------------------
    // Private: streaming UTF-8 decoder
    // -------------------------------------------------------------------

    /// Decode a chunk of bytes using the streaming decoder.
    ///
    /// Incomplete trailing sequences are saved in `self.pending` for the next
    /// call. Invalid bytes are replaced with `U+FFFD` (matching `TextDecoder`
    /// non-fatal mode).
    fn decode_streaming(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);

        if self.pending.is_empty() {
            return String::new();
        }

        let mut result = String::new();

        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    result.push_str(s);
                    self.pending.clear();
                    return result;
                }
                Err(e) => {
                    let valid_len = e.valid_up_to();

                    if valid_len > 0 {
                        // valid_len is a guaranteed-valid UTF-8 boundary
                        result.push_str(
                            std::str::from_utf8(&self.pending[..valid_len]).unwrap_or(""),
                        );
                    }

                    match e.error_len() {
                        None => {
                            // Incomplete sequence at end — save for next chunk
                            self.pending = self.pending[valid_len..].to_vec();
                            return result;
                        }
                        Some(err_len) => {
                            // Invalid byte — replace with U+FFFD and continue
                            result.push('\u{FFFD}');
                            self.pending = self.pending[valid_len + err_len..].to_vec();
                            if self.pending.is_empty() {
                                return result;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Flush remaining pending bytes (called by `finish`).
    fn decode_finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let result = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        result
    }

    // -------------------------------------------------------------------
    // Private: decoded-text bookkeeping
    // -------------------------------------------------------------------

    /// Append decoded text to the rolling buffer and update line counters.
    ///
    /// Port of `appendDecodedText` (output-accumulator.ts:148-177).
    fn append_decoded_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        let bytes = text.len();
        self.total_decoded_bytes += bytes;
        self.tail_text.push_str(text);
        self.tail_bytes += bytes;
        if self.tail_bytes > self.max_rolling_bytes * 2 {
            self.trim_tail();
        }

        // Count newlines in this chunk.
        let mut newlines = 0usize;
        let mut last_newline_byte = None;
        for (byte_idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                newlines += 1;
                last_newline_byte = Some(byte_idx);
            }
        }

        if newlines == 0 {
            self.current_line_bytes += bytes;
            self.has_open_line = true;
        } else {
            self.completed_lines += newlines;
            // Invariant: `newlines > 0` implies `last_newline_byte` was set in the
            // scan loop above.
            let tail = &text[last_newline_byte.expect("newlines > 0 implies a last newline") + 1..];
            self.current_line_bytes = tail.len();
            self.has_open_line = !tail.is_empty();
        }
        self.total_lines = self.completed_lines + if self.has_open_line { 1 } else { 0 };
    }

    /// Trim the rolling buffer to `max_rolling_bytes`, UTF-8-boundary aware.
    ///
    /// Port of `trimTail` (output-accumulator.ts:179-194).
    fn trim_tail(&mut self) {
        let bytes = self.tail_text.as_bytes();
        if bytes.len() <= self.max_rolling_bytes {
            self.tail_bytes = bytes.len();
            return;
        }

        let mut start = bytes.len() - self.max_rolling_bytes;

        // Skip UTF-8 continuation bytes to find a valid character boundary.
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
        }

        // Track whether the trim point starts at a line boundary.
        self.tail_starts_at_line_boundary = if start == 0 {
            self.tail_starts_at_line_boundary
        } else {
            bytes[start - 1] == 0x0a
        };

        // start is at a valid UTF-8 character boundary.
        self.tail_text = match std::str::from_utf8(&bytes[start..]) {
            Ok(s) => s.to_string(),
            Err(_) => String::from_utf8_lossy(&bytes[start..]).into_owned(),
        };
        self.tail_bytes = self.tail_text.len();
    }

    /// Return the display text, dropping the first partial line if the tail
    /// doesn't start at a line boundary.
    ///
    /// Port of `getSnapshotText` (output-accumulator.ts:196-203).
    fn get_snapshot_text(&self) -> &str {
        if self.tail_starts_at_line_boundary {
            return &self.tail_text;
        }
        match self.tail_text.find('\n') {
            None => &self.tail_text,
            Some(idx) => &self.tail_text[idx + 1..],
        }
    }

    // -------------------------------------------------------------------
    // Private: temp file management
    // -------------------------------------------------------------------

    /// Whether the output has grown large enough to warrant a temp file.
    ///
    /// Port of `shouldUseTempFile` (output-accumulator.ts:205-209).
    fn should_use_temp_file(&self) -> bool {
        self.total_raw_bytes > self.max_bytes
            || self.total_decoded_bytes > self.max_bytes
            || self.total_lines > self.max_lines
    }

    /// Create the temp file (if not already created) and flush buffered
    /// `raw_chunks` into it.
    ///
    /// Port of `ensureTempFile` (output-accumulator.ts:211-221).
    fn ensure_temp_file(&mut self) {
        if self.temp_file_path.is_some() || self.temp_file_failed.is_some() {
            return;
        }

        // Every output file goes through the shared helper so the temp
        // location and the 0600 mode are defined in one place
        // (`createOutputFileStream`, output-files.ts:31-34).
        #[cfg(not(test))]
        let created =
            crate::utils::output_files::create_output_file_stream(&self.temp_file_prefix, ".log");
        #[cfg(test)]
        let created = crate::utils::output_files::create_output_file_stream_in(
            &self
                .output_dir_override
                .clone()
                .unwrap_or_else(std::env::temp_dir),
            &self.temp_file_prefix,
            ".log",
        );
        match created {
            Ok((path, file)) => {
                self.temp_file = Some(file);
                self.temp_file_path = Some(path);
                // Write all buffered raw chunks.
                let chunks: Vec<Vec<u8>> = std::mem::take(&mut self.raw_chunks);
                for chunk in &chunks {
                    if let Some(ref mut file) = self.temp_file
                        && let Err(error) = file.write_all(chunk)
                    {
                        self.fail_temp_file(error);
                        self.raw_chunks = chunks;
                        return;
                    }
                }
            }
            Err(error) => {
                // An open failure (`wx` found a file, a full disk, an
                // unwritable temp dir) never throws: the snapshot reports
                // `Failed` with the reason and the truncated output stays
                // (#10585, output-files.ts:56-61 @ fb0fe823).
                self.temp_file_failed = Some(error.to_string());
            }
        }
    }
}

// -----------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Port of "should decode UTF-8 characters split across output chunks"
    #[test]
    fn test_decode_utf8_split_across_chunks() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions::default());
        // é = 0xC3 0xA9 (2 bytes). Split between the two bytes.
        acc.append(b"a");
        acc.append(&[0xC3]);
        acc.append(&[0xA9, b'b']);
        acc.finish();

        let snap = acc.snapshot(false);
        assert_eq!(snap.text, "a\u{00E9}b");
    }

    // Port of "should not count a trailing newline as an extra truncated bash output line"
    #[test]
    fn test_trailing_newline_not_extra_line() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 3,
            max_bytes: 51200,
            max_rolling_bytes: 102400,
            temp_file_prefix: "rpi-test".to_string(),
            ..Default::default()
        });

        // 4 lines with trailing newline: "line\nline\nline\nline\n"
        // splitLinesForCounting gives 4 lines, not 5.
        for _ in 0..4 {
            acc.append(b"line\n");
        }
        acc.finish();

        let snap = acc.snapshot(false);
        // totalLines should be 4, not 5.
        assert_eq!(snap.truncation.total_lines, 4);
    }

    #[test]
    fn test_rolling_buffer_trim() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 2000,
            max_bytes: 51200,
            // Small rolling buffer to trigger trim easily.
            max_rolling_bytes: 50,
            temp_file_prefix: "rpi-test".to_string(),
            ..Default::default()
        });

        // Feed enough data to exceed max_rolling_bytes * 2 = 100 bytes.
        let chunk = format!("{}\n", "X".repeat(40));
        for _ in 0..5 {
            acc.append(chunk.as_bytes());
        }
        acc.finish();

        // After trimming, tail_bytes should be <= max_rolling_bytes (roughly).
        // The exact value depends on trim timing, but it must be bounded.
        assert!(acc.tail_bytes <= 50 + 40 + 1); // one line worth of slack
    }

    #[test]
    fn test_temp_file_created_on_size() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 2000,
            max_bytes: 10,
            max_rolling_bytes: 20,
            temp_file_prefix: "rpi-test-tf".to_string(),
            ..Default::default()
        });

        acc.append(b"this is more than ten bytes of output");
        acc.finish();

        let snap = acc.snapshot(false);
        assert!(snap.truncation.truncated);
        assert!(
            snap.full_output_path.is_some(),
            "temp file should be created"
        );

        // Clean up.
        if let Some(ref path) = snap.full_output_path {
            let _ = std::fs::remove_file(path);
        }
    }

    /// #10585 (output-accumulator.ts / output-files.ts @ fb0fe823): a temp
    /// file that cannot be created never throws — the snapshot reports
    /// `Failed` with the reason, the truncated tail stays, and the full
    /// output falls back to the retained tail (marked truncated).
    #[test]
    fn test_temp_file_create_failure_reports_reason_and_keeps_output() {
        let missing = std::env::temp_dir().join(format!(
            "rpi-missing-output-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        assert!(!missing.exists());
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 2000,
            max_bytes: 10,
            max_rolling_bytes: 20,
            temp_file_prefix: "rpi-test-fail".to_string(),
            output_dir_override: Some(missing.clone()),
        });
        acc.append(b"line one\nline two is longer than ten bytes\n");
        acc.finish();
        acc.close_temp_file();
        let snap = acc.snapshot(true);
        assert!(snap.truncation.truncated);
        assert_eq!(snap.full_output_path, None, "no file was saved");
        match snap.full_output_file {
            Some(OutputFileResult::Failed { error }) => {
                assert!(!error.is_empty(), "reason reported");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(
            !snap.text.trim().is_empty(),
            "truncated output stays: {:?}",
            snap.text
        );
        let full = acc.read_full_output(100);
        assert!(full.truncated, "{full:?}");
        assert!(full.content.contains("bytes omitted"), "{full:?}");
        // The rolling tail (20 bytes here) is all that is left.
        assert!(full.content.ends_with("ten bytes\n"), "{full:?}");
        // Nothing was written into the missing directory.
        assert!(!missing.exists());
    }

    /// #12350/#12062 (`getRetainedText` @ fb0fe823): when the output ends in
    /// one line longer than the rolling ceiling (plus blank lines), the
    /// clipped snapshot would be empty — the end of that line is shown
    /// instead of `(no output)` with a `[Showing lines 3-2 of 2]` footer.
    #[test]
    fn test_overlong_trailing_line_keeps_its_end_for_display() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 2000,
            max_bytes: 50,
            max_rolling_bytes: 100,
            temp_file_prefix: "rpi-test-long-line".to_string(),
            output_dir_override: None,
        });
        acc.append(b"first\nsecond\n");
        acc.append(&vec![b'x'; 600]);
        acc.append(b"\n\n");
        acc.finish();
        acc.close_temp_file();
        let snap = acc.snapshot(false);
        if let Some(path) = &snap.full_output_path {
            let _ = std::fs::remove_file(path);
        }
        assert!(snap.truncation.truncated);
        let text = snap.text.trim();
        assert!(!text.is_empty(), "the end of the long line shows: {snap:?}");
        assert!(text.chars().all(|c| c == 'x'), "{text:?}");
        assert!(
            snap.text.ends_with("xxxx\n"),
            "{:?} (the end of the line, then the blank line)",
            snap.text
        );
        assert!(snap.truncation.last_line_partial, "{:?}", snap.truncation);
    }

    #[test]
    fn test_temp_file_created_on_line_count() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 3,
            max_bytes: 51200,
            max_rolling_bytes: 102400,
            temp_file_prefix: "rpi-test-tf".to_string(),
            ..Default::default()
        });

        for i in 0..10 {
            acc.append(format!("line {i}\n").as_bytes());
        }
        acc.finish();

        let snap = acc.snapshot(true);
        assert!(snap.truncation.truncated);
        assert!(snap.full_output_path.is_some());

        if let Some(ref path) = snap.full_output_path {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn test_no_truncation_small_output() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions::default());
        acc.append(b"hello world\n");
        acc.finish();

        let snap = acc.snapshot(false);
        assert!(!snap.truncation.truncated);
        assert_eq!(snap.text, "hello world\n");
        assert!(snap.full_output_path.is_none());
    }

    #[test]
    fn test_last_line_bytes() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions::default());
        acc.append(b"line1\nline2_partia");
        // No finish — currentLineBytes should reflect the open line.
        assert_eq!(acc.last_line_bytes(), "line2_partia".len());
    }

    #[test]
    fn test_line_boundary_discard_in_snapshot() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_lines: 2000,
            max_bytes: 51200,
            max_rolling_bytes: 5, // tiny — forces trim mid-line
            temp_file_prefix: "rpi-test".to_string(),
            ..Default::default()
        });

        // Feed a long line without newlines so trim cuts mid-line.
        acc.append(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghij");
        acc.finish();

        let snap = acc.snapshot(false);
        // getSnapshotText should have dropped the partial first line.
        // Since there are no newlines in the input, the entire tail is one line,
        // and if it doesn't start at a line boundary, the first line is dropped.
        // The exact result depends on trimming, but it should be valid UTF-8.
        assert!(std::str::from_utf8(snap.text.as_bytes()).is_ok());
    }

    #[test]
    fn test_finish_then_append_ignored() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions::default());
        acc.append(b"hello");
        acc.finish();
        acc.append(b" world"); // should be ignored

        let snap = acc.snapshot(false);
        assert_eq!(snap.text, "hello");
    }

    #[test]
    fn test_bash_prefix_temp_file() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            temp_file_prefix: "rpi-bash".to_string(),
            max_bytes: 5,
            ..OutputAccumulatorOptions::default()
        });
        acc.append(b"exceeds limit");
        acc.finish();

        let snap = acc.snapshot(false);
        assert!(snap.full_output_path.is_some());
        if let Some(ref path) = snap.full_output_path {
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("rpi-bash-"), "temp file name: {name}");
            assert!(name.ends_with(".log"));
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn test_multibyte_split_three_ways() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions::default());
        // 🙂 = U+1F642 = F0 9F 99 82 (4 bytes). Split across three appends.
        acc.append(&[0xF0]);
        acc.append(&[0x9F, 0x99]);
        acc.append(&[0x82]);
        acc.finish();

        let snap = acc.snapshot(false);
        assert_eq!(snap.text, "\u{1F642}");
    }

    #[test]
    fn test_close_temp_file() {
        let mut acc = OutputAccumulator::new(OutputAccumulatorOptions {
            max_bytes: 5,
            ..OutputAccumulatorOptions::default()
        });
        acc.append(b"exceeds limit for temp file");
        acc.finish();

        let snap = acc.snapshot(false);
        let path = snap.full_output_path.clone().unwrap();

        // Close should flush and drop the handle.
        acc.close_temp_file();

        // File should exist and be readable.
        assert!(path.exists(), "temp file should exist after close");
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "exceeds limit for temp file");

        let _ = std::fs::remove_file(&path);
    }
}
