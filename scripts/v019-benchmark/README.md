# V19-00 replay and Linux memory harness

This directory provides the shared measurement harness for v0.1.9 and v0.1.10 (V110-00 extends it in place; no parallel framework). It drives the real interactive `UiCommand` tree and regular/fullscreen renderers with recorded inputs; it does not call a provider, read real credentials, or require a physical terminal. It is a development/test tool, not a distributed CLI command or a packaging path.

## Build

The replay target requires the release profile and the `v19-benchmark` feature. The feature exposes the existing `VirtualTerminal` to the replay binary; normal `rpi` builds do not include the target.

```bash
cargo build --release -p rpi-ext-statusline -p rpi-test-native-plugin
cargo build --release -p rpi --bin rpi-v19-replay --features v19-benchmark
```

The same workspace `Cargo.lock`, compiler, target and release profile must be used for an A/B comparison. Record the source commit and the hash of the reviewed measurement overlay separately.

## Inputs and scenarios

Generate or verify the immutable replay inputs:

```bash
python3 scripts/v019-benchmark/generate_inputs.py
python3 scripts/v019-benchmark/generate_inputs.py --check
```

`fixtures/v019-benchmark/bundles/manifest.json` records each bundle's byte length, SHA-256 and suite; the V110-00 bundles additionally carry a `generator` block (kind, delta count, cadence, language and the token-stream geometry). There are 26 formal CPU scenarios (17 from V19-00 plus 9 from V110-00), one smoke scenario and seven memory scenarios. They cover:

- new, approximately 1 MiB Markdown, and code-heavy retained histories;
- plain text, code, CJK, Mermaid and long tool-call arguments;
- regular/fullscreen, follow/scroll-back, 80×24, 200×60 and mid-stream resize;
- Mermaid streaming/off, existing statusline auto behavior and `liveTokens` off;
- no extensions, the real default statusline extension, and a real cumulative `message_update` native test extension;
- custom, Kimi/Tiktoken and GLM/HF model families;
- 100 tps cadence (10 ms) streams: `code-fullscreen-new-100tps` (240 token-sized code deltas, no history), `code-fullscreen-1mib-100tps` (the same stream over 1 MiB of history), `text-fullscreen-new-100tps` (1200 token-sized text deltas, about 4 KiB of prose) and `long-arguments-fullscreen-100tps` (the 16 ms long-arguments content at 10 ms cadence);
- one 240-line active block per language at 16 ms cadence: `code-fullscreen-lang-{rust,typescript,python,bash,json}-240`.

Token-sized deltas follow requirements §1.1: 3–4 characters per delta, one line completing every 5–7 deltas, the opening fence as the first delta and the closing fence as the last. Lines pad themselves with visible trailing comments, never with whitespace runs — a delta that only appends spaces to the open line leaves the rendered screen unchanged and the v0.1.9 renderer then skips most of the active-block work, which would bias the slope sample with cheap frames.

The v0.1.8 baseline has no `estimate` mode; no such baseline is synthesized. V19-07 adds candidate-only estimate measurements using these same inputs.

## Run

```bash
python3 scripts/v019-benchmark/run_replay.py \
  --binary target/release/rpi-v19-replay \
  --bundle fixtures/v019-benchmark/bundles/code-fullscreen-1mib-main.json \
  --output-dir /tmp/rpi-v19-main-baseline \
  --repeat 3
```

`--extension-dir` names the release directory that holds `librpi_ext_statusline.so` and `librpi_test_native_plugin.so` of the same build as `--binary` (default: this checkout's `target/release`). Pass it whenever the replay binary comes from another source tree, for example the v0.1.9 stable worktree of V110-00; the run summary and the suite report record the SHA-256 of every extension binary that was copied.

Every repeat is a fresh process. The logical cwd is `<sandbox-root>/<scenario>` (default `/tmp/rpi-v19-replay-sandbox/<scenario>`), not a child of the evidence output directory. The footer renders that logical cwd, so `finalScreenSha256` and `terminalOutputSha256` depend on the sandbox path: only compare hashes produced under the same `--sandbox-root` (the default for the formal suites); a run under another root is compared against an oracle run under that same root. The runner resets that dedicated sandbox before each process, so separate baseline/candidate output roots still render identical paths. Use `--sandbox-root` only for another dedicated, non-shared location; do not run the same scenario concurrently. The runner:

- verifies the input against the manifest and passes the expected SHA-256 to the child;
- sets `RPI_V19_DISABLE_ADAPTIVE_BACKPRESSURE=1` for the candidate-side internal switch (the stable build simply ignores it);
- rejects non-release builds, missing/malformed logs, broken frame sequences and incorrect hashes;
- requires every cumulative-extension delta to be observed exactly once;
- requires identical final VT screen hashes and frame-output hash sequences across repeats;
- saves raw frames, terminal bytes, stdout/stderr, per-run summaries and an aggregate `report.json`.

`RPI_V19_BENCHMARK_LOG` is set by the runner. The renderer's opt-in probe writes JSONL with layout, paint, output-buffer construction, pure-compute, terminal-I/O, frame-interval and output-hash fields. Pure compute excludes terminal write/VirtualTerminal work; `terminal_io_ns` is reported separately.

Reports include process CPU/wall medians, `CPU/rendered_frame`, `CPU/input_delta`, pooled pure-compute p95, frame-interval p95, input-to-visible p95, statusline worker CPU when the named thread exists, and VirtualTerminal cost. `/proc/<pid>/task` samples preserve tid/comm/jiffies for attribution instead of guessing at worker cost. The VirtualTerminal is in-process, so its cost is measured by `terminal_io_ns`, not assigned to a fictitious external process.

For an arena attribution run, pass `--arena 1`, `--arena 2` or `--arena 4`; this sets the standard `MALLOC_ARENA_MAX` value for that child only. The default run does not set it. V19-02's replay binary applies the same early `mallopt(M_ARENA_MAX, 1)` default as the production entries, so an unset variable now measures the explicit default-1 behavior. Set `RPI_V19_ARENA_PROBE=1` to run the development-only early-entry heap/child-environment probe instead of a replay; `cargo test -p rpi --features v19-benchmark --test arena_early_init_test` exercises its default/override/invalid matrix.

Run the complete CPU or memory matrix sequentially:

```bash
python3 scripts/v019-benchmark/run_suite.py --suite cpu \
  --binary target/release/rpi-v19-replay --output-dir /tmp/rpi-v19-cpu \
  --repeat 3 --source-commit <source-commit> --overlay-sha256 <harness-patch-sha256>
python3 scripts/v019-benchmark/run_suite.py --suite memory \
  --binary target/release/rpi-v19-replay --output-dir /tmp/rpi-v19-memory \
  --repeat 1 --source-commit <source-commit> --overlay-sha256 <harness-patch-sha256>
```

The suite runner writes a host/build/binary/Cargo.lock identity index and links every raw report. Memory bundles use a file-backed SessionManager and the production session factory, so `/new` and `/resume` are real lifecycle transitions. Named sample events synchronize with the runner through marker/ack files; the runner captures the live process before acknowledging, and missing captures fail the run. Memory timing includes those sampling pauses and is never used for the CPU gate.

## Backpressure report (V19-06)

The fixed-cadence CPU gate renders exactly once per replay event through `render_now`, so it never sees the driver's tick-driven schedule. The adaptive 60/30/20 fps backpressure (ADR-0049 decision 5) is measured separately, and its numbers never count towards the gate:

```bash
python3 scripts/v019-benchmark/run_suite.py --suite backpressure \
  --binary target/release/rpi-v19-replay --output-dir /tmp/rpi-v19-backpressure \
  --repeat 3 --source-commit <source-commit> --overlay-sha256 <harness-patch-sha256>
```

The backpressure suite runs the CPU scenarios with `--render-mode throttled`: the replay leaves `RPI_V19_DISABLE_ADAPTIVE_BACKPRESSURE` unset, drives `tick` after every event instead of `render_now`, waits for the frame a `keyboard_input` event owes (measuring input-to-visible latency on the real schedule) and drains the final frame before reading the terminal. Frame boundaries then depend on measured frame costs, so the runner only requires identical final screens across repeats and reports the per-run frame sequences.

Each frame event carries the schedule state at frame start: `backpressureTier` (60/30/20), `requestedGenerations`/`renderedGenerations` (latest-wins), `supersededRequests` (requests folded into a pending frame), `latencyPromotions` (input frames that bypassed the backoff), `tierChanges` and `lastFrameCostNs`. The run summary exposes them as `backpressure` (`tierFrames` counts frames per tier); the suite report lists them per run under `backpressurePerRun`. Compare the report with the fixed-cadence report of the same binary: the throttled run keeps the same final screens while trading intermediate frames for lower CPU.

## V110-00 slope and count judgments

`run_suite.py` judges a finished fixed-cadence CPU suite, either right after the run or on an existing report (`--suite-report`, no run). The judgment derives the active code block line count of every frame from the bundle itself — frame 1 is the initial render, frame *n+1* renders event *n*, the trailing regular-mode frame is the harness shutdown re-render — so the v0.1.9 binary, which has no probe field for it, is judged on the same footing as a candidate:

```bash
python3 scripts/v019-benchmark/run_suite.py --suite cpu --binary <bin> --output-dir <dir> \
  --repeat 3 --source-commit <commit> --overlay-sha256 <sha> --slope --count-invariants \
  --expect-slope 60 80 [--baseline-suite <v0.1.9 suite-report.json>] [--long-arguments-final]
python3 scripts/v019-benchmark/run_suite.py --suite-report <dir>/suite-report.json \
  --slope --count-invariants --baseline-suite <v0.1.9 suite-report.json>
python3 scripts/v019-benchmark/run_suite.py --suite cpu --binary <bin> --output-dir <dir> \
  --repeat 1 --source-commit <commit> --overlay-sha256 <sha> --sse --count-invariants
```

- **Slope gate (R1.3.2)**: per-frame `layout_ns` of `code-fullscreen-new-100tps` regressed on the derived active-block lines, every frame kept, first frame and shutdown frame excluded; PASS when each run's slope is ≤ 2 µs/line and the last-20/first-20 layout p95 ratio is ≤ 2. The table prints the slope with its standard error and r² for every scenario. `--expect-slope MIN MAX` is the v0.1.9 self-check on the Rust main scenario `code-fullscreen-1mib-main` (about 60–80 µs/line) and also prints the gated scenario.
- **Count invariants (R1.2)**: on append-path frames (same block, same info string, lines not shrinking) `parse_line_calls` and `rewrapped_lines` must be ≤ new complete lines + 1, `highlight_fallbacks` must be 0, and `materialized_line_bytes` must be ≤ active-block line bytes × 2 + 4096. The first frame of a new block or an info-string change is listed as a non-append frame, never folded into the counts. A probe `active_block_lines` that disagrees with the derivation is counted and fails the judgment.
- **Field status**: every probe key is reported as `value`, `null` or `missing`; `null`/`missing` print as 「字段缺失（v0.1.9 基线 / 该任务未落地）」 and are never scored as zero. The two per-frame counters outside the five-key schema — `sync_traversals` (V110-07) and `sse_buffer_copies` (V110-08) — are judged on every frame that carries a value against a constant budget and print as 「本套件无该字段（非 --sse 套件 / 该构建未上报）」 when the suite never produced them. V110-07 reports `sync_traversals` (written on frames where a transcript sync ran, V110-07 R4.3.1) against `SYNC_TRAVERSAL_BUDGET` (16: the suite's transcripts hold at most a dozen direct children and three nested documents, so a larger count means the child list was walked); an unchanged frame's zero is pinned by the `container_sequence` unit tests and the #9549 alt-screen anchor, and `run_suite.py --long-arguments-final` applies the final 60% limit to the `long-arguments` scenarios once V110-07 has delivered the incremental preview wrap. The judgment JSON is strict JSON (NaN/inf become `null`).
- **SSE decoder counts (V110-08, R4.4.1 / R1.2)**: `sse_buffer_copies` is the number of moves of the SSE decoder's remaining buffer noted since the previous frame (`rpi_tui::benchmark::note_sse_buffer_copies`; the decoder runs off the render thread, so the counter is process-wide). The fixed-cadence replay does not open a provider stream, so a direct suite never carries the field; `run_suite.py --sse` (or `run_replay.py --transport sse`) makes the harness encode every provider event (`message_start`, `text_delta`, `thinking_delta`, `tool_call_delta`, `message_end`) as one server-sent event and decode it with the production `rpi_ai::api::sse::SseDecoder` before applying it — the decoded event must equal the bundle event, so the frames stay byte-identical to the direct suite and the oracle chain — and notes the decoder's moves for the frame. One chunk per event frame means the judgment requires `sse_buffer_copies ≤ 1` (`SSE_BUFFER_COPIES_BUDGET`) on every frame with a value, and an `--sse` suite in which a scenario with provider deltas carries no value fails closed. The encode/decode round trip is harness cost: `--sse` suites are count runs only, their CPU numbers never count towards the gate, and `--slope`/`--baseline-suite` refuse such a suite (`run_suite.py` exits 2: judge it with `--count-invariants` only). The bound for every chunking and line ending is pinned by `api::sse::linear_read_tests` (one move per chunk; scanned bytes ≤ fed bytes).
- **R1.3 relative table** (`--baseline-suite`): candidate/baseline ratios of the process CPU median and pooled pure-compute p95 per scenario against the R1.3 limits (30% main and 100 tps code, 25% TypeScript/Python, 60% long-arguments — transitional ≤ 100% until V110-07, 100%/90% Mermaid, 80% scroll/resize, 10% default regression bound) and the fixed-cadence input→visible p95 ratio ≤ 1.10. Inputs must match hash-for-hash.
- **Fail closed**: a non-release profile, an input hash that differs from `manifest.json`, a stale per-scenario report, a binary whose recorded SHA-256 no longer matches, or a frame/event count mismatch refuses the judgment with a non-zero exit. The throttled backpressure suite has no 1:1 frame/event mapping and is not judged.

v0.1.9 facts measured with these judgments: the main scenario regresses at about 69 µs/line (r² ≈ 0.88). The token-sized 100 tps stream is noisier per frame because most frames change the open line rather than add a complete line (about 42 µs/line, r² ≈ 0.19, slope standard error about 5–6 µs/line at 240 deltas), and its first 20 streaming frames contain the one-time syntect initialization (about 20 ms over two frames), so the last/first p95 ratio is below 1 on v0.1.9; the slope and the CPU/p95 ratios are the discriminating conditions for that scenario.

## V110-00 memory report and code-page pairs

`memory_report.py` turns a memory suite report into one Markdown table and one JSON document with every scenario × sampling point × process: VIRT/RES/SHR (`top`), VmSize/VmRSS/VmHWM/RssAnon/RssFile/RssShmem (`status`), PSS/private/shared (`smaps_rollup`) and the mapping summary grouped by path + permissions with read-only executable mappings first. Parent and child processes stay separate rows.

```bash
python3 scripts/v019-benchmark/memory_report.py --suite-report <memory>/suite-report.json --output <memory>/memory-report.md
```

`codepage_pairs.py` is the ADR-0049 closeout judgment as a command: `run` places the binary at one measurement path on the same filesystem as the baseline, replays a memory bundle N times, replaces it by rename and replays N times again; `judge` compares every baseline capture with every candidate capture at a sample label (10×10 pairs by default) with `proc_sample.compare`/`check_budget` and reports the mean, the canonical run-1 pair, the spread and every pair over the 2 MiB budget. PASS needs the mean and the canonical pair within budget for both RssFile and SHR.

```bash
python3 scripts/v019-benchmark/codepage_pairs.py run --baseline-binary <a> --candidate-binary <b> \
  --baseline-extension-dir <a-lib> --candidate-extension-dir <b-lib> \
  --measure-dir <ext4-dir> --bundle fixtures/v019-benchmark/bundles/memory-empty-default.json \
  --output-dir <pairs> --repeat 10
python3 scripts/v019-benchmark/codepage_pairs.py judge --baseline-dir <pairs>/baseline \
  --candidate-dir <pairs>/candidate --label startup --output <pairs>/pairs.json
```

`codepage-attribution-template.json` is the v0.1.10 attribution object for `proc_sample.py compare --attribution`: the two validated `source` slots plus one informational row per V110 task. The rpi binary is a single file mapping, so per-source numbers come from each task's own same-path A/B, never from `/proc/maps`; every row is filled with an evidence path as its task lands, and V110-10 sums them against the shared budget.

## Stable v0.1.8 source identity and instrumentation

Keep an independent detached worktree at stable commit `16062830e9aa4ee305c41dbc811d91995885b5b1` for read-only source verification. To obtain the same internal frame metrics from stable, use a separate disposable measurement worktree at that commit and apply the reviewed V19-00 measurement overlay. The overlay explicitly contains replay/probe/test-fixture instrumentation, mechanical pin-provenance updates and the user-approved export `template.css/template.js` synchronization; it contains no later functional or optimization commits. Do not describe it as instrumentation-only.

For each stable measurement, record:

- stable source commit and worktree diff;
- harness commit/patch SHA-256;
- an itemized diff proving the overlay is limited to the V19-00 instrumentation, pin provenance and approved mechanical export assets;
- the build commands above and identical input manifest.

The unmodified stable checkout remains the source-of-truth; the instrumented measurement build is explicitly described as stable plus observability, never as an unrelated release or an rc.5/debug baseline.

## Linux `/proc` capture and mapping budgets

Capture one process and its direct children at a named sampling point:

```bash
python3 scripts/v019-benchmark/proc_sample.py capture \
  --pid <pid> --label streaming --output /tmp/rpi-v19-memory/streaming
```

The capture preserves raw `status`, `smaps_rollup`, `smaps` and `top` output for every PID, plus host/OS/libc/terminal metadata. Summaries include VmSize/VmRSS/VmHWM, RssAnon/RssFile/RssShmem, Threads, PSS, private/shared fields and path+permissions mapping groups with dev/inode identity, including `---p` guard mappings. Parent and child reports remain separate; SHR is never added to RES.

Compare two one-process mapping summaries and execute the shared new-read-only-code budget:

```bash
python3 scripts/v019-benchmark/proc_sample.py compare \
  --baseline /tmp/.../baseline/summary.json \
  --candidate /tmp/.../candidate/summary.json \
  --output /tmp/.../mapping-delta.json
python3 scripts/v019-benchmark/proc_sample.py check-budget \
  --report /tmp/.../mapping-delta.json
```

All positive read-only executable mapping deltas share one budget: SHR and file-backed RSS (RssFile) must each be ≤2048 KiB. Binary size is not added to either value. Deltas remain net changes per path+permissions; a same-path replacement binary is identified by dev/inode and excluded from `existingSharedKibGrowth`, rather than counting the whole candidate as new code or hiding its delta under existing growth. The report has explicit attribution slots for jsonschema codegen, other v0.1.9 code, existing mappings and new non-code mappings; V19-01 and later tasks must fill in source attribution rather than hiding growth in an unassigned bucket. New non-code mappings are reported, not automatically exempted. PSS deltas remain available to detect shared-page privatization.

`proc_sample.py compare --attribution <file>` accepts one attribution object. The schema-probe commands accept `--attribution-dir <dir>`: `compare` reads `<mode>-run-<N>.json`, while `compare-replay` reads `run-<N>.json`. Each object supplies non-empty `jsonschemaCodegen.source` and `otherV019ReadOnlyCode.source`, plus `existingMappings` and `newNonCodeMappings` lists. Every positive existing or new non-code Shared_Clean delta needs a matching `path` + `permissions` entry with a non-empty `reason`; comparison fails closed when coverage is missing. Completed reports carry `budgetAttribution` and `attributionComplete: true`. This completeness check is separate from `budgetError`: both must pass, and explained resident-page growth stays visible in `budgetCheck` rather than being zeroed or hidden.

Required memory sampling points are startup-stable, first tokenizer, streaming, message_end, 50-turn idle, `/new`, `/resume`, model-family switch and PNG-over-budget. The memory matrix includes empty/long history, default/no extensions, bidirectional Kimi/GLM switches and 40 real PNG images. Run default and no-extension variants for attribution, but only default-extension results can satisfy the candidate gate. For arena overrides, append `--arena 1`, `--arena 2` or `--arena 4` to the memory suite command; the default run does not set `MALLOC_ARENA_MAX`.

## V19-01 schema-validation probe

Build the `v19-benchmark`-only probe in each A/B source tree with the same workspace release profile. Record the build log and process resource usage separately. The probe accepts `none`, `models`, `settings` and `both`; models calls `ModelConfig::load` and therefore the real `ModelsJson::validator`, while settings executes both public settings validation entry points and their scoped runtime validators.

```bash
cargo build --release -p rpi --bin rpi-v19-schema-probe --features v19-benchmark
python3 scripts/v019-benchmark/schema_probe.py run \
  --binary /tmp/rpi-v19-01-ab/rpi-v19-schema-probe \
  --output-dir /tmp/rpi-v19-01-schema-candidate \
  --repeat 3 --source-commit <source-commit> --overlay-sha256 <patch-sha256> \
  --cargo-lock <path-to-the-actual-source-tree-Cargo.lock>
python3 scripts/v019-benchmark/schema_probe.py compare \
  --baseline /tmp/rpi-v19-01-schema-baseline/suite-report.json \
  --candidate /tmp/rpi-v19-01-schema-candidate/suite-report.json \
  --output /tmp/rpi-v19-01-schema-comparison
python3 scripts/v019-benchmark/schema_probe.py compare-replay \
  --baseline /tmp/rpi-v19-01-replay-baseline/suite-report.json \
  --candidate /tmp/rpi-v19-01-replay-candidate/suite-report.json \
  --scenario memory-empty-default --label startup \
  --output /tmp/rpi-v19-01-replay-comparison
```

Run baseline and candidate binaries from the same measurement path and replace the measurement binary by rename so dev/inode records the generation change without charging the entire candidate as new code. Preserve both binaries and their hashes outside that path. `--cargo-lock` is supported by both `schema_probe.py run` and `run_suite.py`; it is optional for a current-tree run and required when replaying a binary from another source tree, and defaults to the checkout's `Cargo.lock`. Use the same filesystem as the stable baseline for file-backed code-page evidence; a tmpfs executable moves those pages to `RssShmem` and is not valid for the RssFile budget. Each fresh process pauses before and after initialization for full `/proc` capture. Reports include top/status/smaps metrics, initialization CPU/wall time, allocation counts and bytes, binary size and mapping-level code-page deltas. The four modes are independent measurements; never add their memory deltas together. Source inspection of `jsonschema 0.61.2` `meta_codegen`/`validator_for_draft` must accompany the memory evidence for the native generated-meta-validator claim; `evaluate`, `AsRef` and wasm fallbacks are outside that claim.

## Self-test

After the release build:

```bash
bash scripts/v019-benchmark/test.sh
```

The self-test runs input verification, the `/proc` parser/budget and V110-00 judgment/generator unit tests, two deterministic smoke replays, incorrect-hash and missing-log negative tests, a debug-profile rejection, a real `/proc` capture, a zero-delta budget check, the slope/count judgment end to end with a tampered-hash negative, and a 2×2 same-measurement-path pair run. It needs the release statusline extension of the same build next to the binary. Logs default to `/tmp/rpi-v19-harness-self-test`.

## Full-workspace gate environment

Run the workspace gate from a clean shell. Inherited agent/subagent markers change resource-loader and extension behavior and make unrelated targets fail (for example `ask_user_question_e2e`, `parity_resources_test`, `resource_loader_test`, `context_with_system` and `l0_load`):

```bash
env -u RPI_SUBAGENT_CHILD -u RPI_NO_GLOBAL_CONTEXT -u AI_AGENT \
  TMPDIR=/tmp cargo test --workspace --no-fail-fast
```

Use the standard `/tmp` filesystem (not a long ancestor path) so repo-ancestor discovery and fixed-width path assertions match the recorded gates. Do not set `MALLOC_ARENA_MAX` for the default gate: the production default is applied in-process, and forcing `MALLOC_ARENA_MAX=1` changes test-thread scheduling; the Kitty cache tests are serialized through the shared test caps lock, but the recorded default gate remains the no-override run.
