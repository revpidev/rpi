# Rpi Parity Fixtures

> Landing directory and runbook for the parity/contract test baseline data (golden fixtures).Upstream reference: the five scenario goldens under `generated/` (`single-turn`/`tool-calls`/`abort`/`length-truncation`/`steering-followup`) are recorded against `external/pi` @ **`b4afdddf44e059c67ccf5097e5317d913521b470`** (v1.5.2) — selectively re-recorded in v0.1.9 V19-02 (the target preamble and edit guidelines; the historical V15-06 #9548 entry: the leading system declaration entry joins the transcript; usage numbers shift with the new faux `serializeContext` shape; diff-time `normalize_system_declaration` in `parity_headless_test.rs` absorbs the documented rpi packaging deltas: brand wording, no bundled `docs` section, tool declarations compared as a name set). **The remaining committed goldens** (resource-loader/themes/mcp/subagents tracks; prompt-dsl was selectively re-recorded with the five scenarios) **remain recorded against their previously documented pins** — for the v0.1.4-era baselines that is `9841914c71a74d81abe07f751aefd271fd924e63` (v0.85.0+, v0.1.4 M5; previously `4181f66` / v0.11 T18, `2efa728` / v0.1). The current pin always lives in `UPSTREAM.md`; regenerating fixtures that match the committed data requires the submodule checked out at the recording pin.The v0.1.4 re-record accompanied the eb3e9feed theme-validation split (rpi `themes.rs`: lenient library cast + app-installed validator; the `themes` golden dropped its `pendingSplitCases` meta and every case is compared — the `resource-loader-e2e` theme diagnostics now pin the lenient path's raw TypeError wording). Diff-time canonicalization: the normalizer moves an `errorMessage` key that shares an object with `timestamp` to the object end — upstream's key order is construction-path dependent (fresh literals vs spread-appended abort messages) and not part of the session-format contract.Note: `events.jsonl` holds the **internal** AgentSession event transcript (with cumulative `message`/`partial` on `message_update`); the delta-only wire shape (`toJsonEvent`, json-event.ts @ 9841914) applies only at the print/json + RPC stdout boundary and is covered by the print/RPC tests, not by these fixtures.
>
> The **shared normalization and diff implementation** lives in `rpi-test-support` (`normalize.rs` / `diff.rs`). In addition, each parity test strips numeric keys (`usage`/`details` etc., see the `STRIPPED_KEYS` list at the top of each test file — currently a local implementation in three test files) before diffing.Fixtures store **raw bytes**; timestamp / uuid / session id / cwd stripping happens at diff time, not at generation time.

## 1. Directory layout

```
fixtures/
├── README.md                # This file: runbook + itemized parity baseline list
├── generate-fixtures.mjs    # Generation script (pinned commit + fixed prompt scripts)
├── subagents-v066/          # subagents recorded fixtures (TE27-era v0.66 recording; superseded as the active parity anchor by subagents-parity-v070 with TE39 — see its README)
└── generated/
    ├── <scenario>/
    │   ├── session.jsonl    # Real on-disk session file (file-backed SessionManager)
    │   └── events.jsonl     # AgentSession event transcript (same event shape as json mode)
    └── subagents-parity-v070/  # subagents parity reports (the active track since the TE39 pin switch; v066 reports retired, kept for history)
```

> **The v0.1.5 window (TE37, 2026-09-20; ADR-0029 adopted; re-pinned in place to `19451accd`
> by ADR-0031, v0.86.1+1)**: `external/pi` switched to `d1230ea` (v0.86.0+2) and then to
> **`19451accd`** on the same day (ADR-0031); the plugin pins stayed at their v0.1.4
> baselines until their atomic switch tasks —
> `external/pi-subagents` **switched to `b72714de` (v0.70.0) with TE39 (2026-09-27)**, `external/pi-mcp-adapter`
> **switched to `97435aab` (v2.34.0+9) with TE40 (2026-09-27)**, `external/rpiv-mono` **switched to `0fdf4f8` (v2.10.1+1) with TE41 (2026-09-26)**; `external/agent-smart-fetch` @
> `b0111612` unchanged (upstream HEAD, zero-diff re-verified). The committed goldens above remain
> recorded against `9841914` except the five `generated/` scenarios, re-recorded @ `19451accd`
> with V15-06 (#9548); the pi submodule
> at `19451accd` is the read source for those tasks. New **target tracks** (expectation source = new
> pins, read-only snapshots): `fixtures/generated/subagents-parity-v070/` (v0.70.0 @ `b72714de`);
> the sibling mcp v2.34.0+9 target track (and its tracked record) was
> retired together with the adapter in v0.1.7 (TE49, ADR-0037); the current-pin regression tracks
> (`subagents-parity-v066/`, default driver = submodule)
> stay green as the zero-regression baselines of the window.
>
> **Plugin rebases**: `external/pi-subagents` @ **`b72714de` (v0.70.0)** — switched atomically with TE39
> (2026-09-27; ADR-0029 five-pin table; the fallback/model parity legs re-anchored at v0.70
> `model-resolution.ts`, argv/env stays the frozen v0.48 golden) — and `external/pi-mcp-adapter` @
> **`97435aab` (v2.34.0+9, switched with TE40)**; `external/pi` @ `19451accd` and `external/agent-smart-fetch` @
> `b0111612` are unchanged. `fixtures/generated/subagents-parity-v070/` is the current parity anchor;
> the v0.66 snapshot reports under `subagents-parity-v066/` are retired (kept for history).
> **The old-tag regression tracks (subagents v0.48.0 / mcp v2.24.0) reached end-of-life with the pin switch**:
> historical reports are preserved under `fixtures/generated/subagents-parity/` (subagents — its
> zero-regression red-line mission complete); the mcp track's adapter-leg evidence was kept for
> history until the adapter itself was removed in v0.1.7 (TE49, ADR-0037) — the remaining
> `fixtures/generated/mcp-parity/` evidence is `builtin-parity-*` (built-in `rpi-mcp` vs upstream
> `packages/mcp`). Driving the old subagents track requires an old-pin worktree
> (`git -C external/pi-subagents checkout 56f97234`, reset afterwards).
> The mcp-side target-track record (the v0.1.4-era re-record by TE23/TE24 against v2.32.1/`7a7b01b`,
> and the v0.1.5 re-record @ `97435aab` with TE40) was retired with the adapter; the live runbook
> is `scripts/mcp-parity/README.md` (builtin-only).

`fixtures/read-line-range.json` is a handwritten cross-surface contract fixture (not generated): the TUI read row, session tree and the exported viewer's Node test all assert the same offset/limit matrix (#9887).

## V19-00 replay inputs

`v019-benchmark/bundles/` is generated only by `python3 scripts/v019-benchmark/generate_inputs.py`; do not hand-edit the JSON bundles or `manifest.json`. The generator is deterministic, uses fixed delta boundaries and records each bundle's SHA-256, byte length and `cpu`/`memory` suite (V110-00 bundles also carry a `generator` block with the token-stream geometry). Verify with `--check`. The inputs are rpi-owned measurement data, not upstream golden recordings and not a G14 re-record; the V110-00 additions (4 cadence-10 ms bundles and 5 language bundles, 34 bundles in total) left the 25 earlier bundles byte-identical. The full build/run, stable-overlay and `/proc` evidence protocol is documented in `scripts/v019-benchmark/README.md`.

## 2. Runbook (repeatable generation)

Prerequisites (one-time; `node_modules/` and `dist/` are both in `.gitignore`, so red-line G4 is not touched):

```bash
cd external/pi
# HEAD must equal the pin you intend to record against. The committed goldens
# (five generated/ scenarios and prompt-dsl) were recorded at
# b4afdddf44e059c67ccf5097e5317d913521b470 (v1.5.2); since V110-00 the
# submodule HEAD is fb0fe823 (v1.7.0, ADR-0051), so re-running an unchanged
# scenario needs `git checkout b4afdddf44e059c67ccf5097e5317d913521b470` first.
# Re-recording at v1.7.0 belongs to the porting task and is registered as a
# G2/G14 expectation change (see UPSTREAM.md and the note at the top).
git rev-parse HEAD
npm ci --ignore-scripts
# Hydrate ignored model data, then build all workspace dependencies in order.
# The offline build does not rewrite the pinned generated TypeScript catalog.
npm run hydrate:model-data
npm run build:offline
```

Generate (from this repository root):

```bash
node fixtures/generate-fixtures.mjs            # all scenarios
node fixtures/generate-fixtures.mjs single-turn # a single scenario
```

Generator behavior: each scenario creates an isolated cwd / agentDir in a temporary directory (**does not read or write `~/.pi`**), drives `createAgentSession` with `fauxProvider()` (fixed `api: "faux"`) plus a fixed prompt script, and exports the real session file of the file-backed `SessionManager` together with the event sequence captured via `session.subscribe`.

Verify repeatability (spot-check one scenario): regenerate the same scenario into a temporary copy; after normalization the diff against the in-repo fixtures must be empty:

```bash
cp -r fixtures/generated/single-turn /tmp/single-turn-before
node fixtures/generate-fixtures.mjs single-turn
cargo run -p rpi-test-support --example normalize-diff -- \
  /tmp/single-turn-before/session.jsonl fixtures/generated/single-turn/session.jsonl
```

(`normalize-diff` example — see §4; exit code 0 = identical after normalization.)

> **`session.jsonl` is a byte-level repeatable anchor; `events.jsonl` is not.**The upstream faux provider splits deltas with `Math.random` (`faux.ts` `splitStringByTokenSize`), so delta boundaries and counts differ between runs. The parity granularity for `events.jsonl` is the **event-type sequence plus terminal message content** (delta boundaries are not part of the contract and never land in the session JSONL); the rpi-side faux uses deterministic chunking (deviation note in the header of `rpi-test-support/src/faux.rs`).

**Discipline**: fixture changes must be committed in the same commit as the behavior change, with the change described in the commit message.

## 3. Initial scenarios (delivered by T02)

| Scenario | Script highlights | Contract covered |
|----------|-------------------|------------------|
| `single-turn` | Single prompt → single text response | header/model_change/thinking_level_change/message entries; agent_start→turn_start→message_*→turn_end→agent_end→agent_settled event order |
| `tool-calls` | Two toolCalls (read + bash) → real tool execution → closing text | toolcall_* event order, toolResult entries, tool_execution_* events, source order of both tools |
| `steering-followup` | steer mid-stream, followUp mid-stream afterwards | Queuing semantics: without tool calls both steer and followUp are delivered as subsequent turns (queue_update events, turn sequence) |
| `abort` | `session.abort()` mid-stream | Aborted assistant message persisted (stopReason=aborted), abort event order |
| `length-truncation` | stopReason=length closing | Persisted shape of length-truncated messages |
| `compaction-threshold` | 8192 window / 4096 reserve / 512 keep: three Q&A rounds, threshold triggers two compaction rounds (split-turn prefix + UPDATE iteration), third round's prepare is empty and silent | CompactionEntry (firstKeptEntryId/usage/details/fromHook=false), compaction_start/end event order, tokensBefore recomputation, estimatedTokensAfter |
| `compaction-overflow` | 16384 window: overflow error ("prompt is too long") → recovery compaction → retry succeeds | Overflow recovery path, willRetry=true event order, budget reset after one recovery |

Completion plan (task index): the compaction scenarios shipped with **T08**; RPC coverage ships with **T10** — via in-process per-command contract tests for all 32 commands (`crates/rpi/tests/rpc_mode_test.rs`, anchored to the upstream RPC protocol doc) plus three-mode parity of the scenarios above (`crates/rpi/tests/parity_headless_test.rs`). No separate RPC transcript fixtures are recorded (the 32-command wire protocol is fully enumerated by the contract tests; transcripts would add no coverage).

### 3.1 resources case group (delivered by T09)

`fixtures/generated/resources/`: golden JSON produced by the real upstream modules (skills/prompt-templates/theme/keybindings/settings-manager/resource-loader, dist builds). The Rust-side parity test is `crates/rpi/tests/parity_resources_test.rs` (normalized diff reuses rpi-test-support; absolute paths in the golden data were replaced with `<path>` at generation time, and the Rust side applies the same replacement via `Normalizer::with_path`).

Generate (from this repository root):

```bash
node fixtures/generate-resources-golden.mjs                  # all 6 groups
node fixtures/generate-resources-golden.mjs themes settings  # single group
```

| Case group | Input | Contract covered |
|------------|-------|------------------|
| `skills-battery` | Upstream `test/fixtures/skills/` 13-case directory + read-only copy of `skills-collision/` (`input/`, never modifies external/) | `loadSkills()` name/description/filePath/baseDir/sourceInfo/disableModelInvocation + warning/collision diagnostic shapes; first-come-first-served conflicts |
| `prompt-dsl` | 24 embedded (template body, args string) cases in the script; selectively re-recorded at the v0.1.9 pin (`b4afdddf`, v1.5.2) | `parseCommandArgs` token-leading quote awareness (empty quotes keep their position, #10867; literal unmatched quotes and escaped matching quotes, Pi v1.5.2) + all `substituteArgs` forms (`$1..$N`/`$@`/`$ARGUMENTS`/`${N:-d}`/`${@:-d}`/`${ARGUMENTS:-d}`/`${@:N}`/`${@:N:L}`, missing slots → empty string, no recursion) |
| `themes` | 11 embedded custom theme JSONs + built-in dark/light | ANSI color tables after `loadThemeFromPath` parses both color modes (truecolor/256color): vars references, 256-color integers, `""` defaults, thinkingMax fallback, invalid-value diagnostics; color table snapshot of parsed built-in themes |
| `keybindings` | 5 embedded legacy key-name configs | `migrateKeybindingsConfig`: legacy name migration, new name wins on new/old conflict, definition order + extras alphabetical order, raw values pass through |
| `settings` | 5 embedded deepMerge cases + 8 migration cases | `deepMergeSettings` (single-level shallow merge for nesting / replacement at depth ≥ 2 / arrays and scalars replaced, observed through the `SettingsManager.fromStorage` getter surface) + 4 legacy-format migrations (queueMode/websockets/skills object/retry.maxDelayMs) |
| `resource-loader-e2e` | `input/` multi-level tree (home `.agents/skills`, global agentDir, `.agents/skills` inside a git repo, cwd `.rpi`, settings-declared paths, CLI paths, invalid theme JSON, outside-repo isolation case) | Full `DefaultResourceLoader` pipeline: rank order (project settings > project auto > user settings > user auto > CLI extras), first-come-first-served name conflicts, git repo root ancestor scan upper bound, context files global→root→leaf order, theme/prompt conflicts and full invalid-theme warning diagnostics |

The e2e tree is prepared by the script and the Rust test repeating the same flow (`prepareE2eTree`): copy `input/` to a temp dir, create a `.pi/` twin for every `.rpi/` (upstream reads `.pi`, rpi reads `.rpi` — intentional naming difference; the golden data uniformly records the `.rpi` spelling), and create a `repo/.git` marker directory that git cannot track.

**Engine-related exclusions** (golden data pins only the stable parts; see generation script comments): `invalid-yaml` diagnostic message text (JS yaml vs serde_yaml), trailing newline of block scalars in `multiline-description` (serde_yaml does not keep `|` trailing newlines at EOF), `invalid-color-value-type` (typebox vs handwritten validator wording), `invalid-json-document` (JS SyntaxError vs serde_json error text).

## 4. Normalization / diff usage

```rust
use rpi_test_support::{diff_jsonl, diff_event_sequence, Normalizer};

// Session JSONL parity (line order included):
diff_jsonl(expected_fixture, actual_output)?;

// Event sequence parity (event-type order):
diff_event_sequence(expected_events, actual_events)?;
```

CLI form (spot checks, manual parity):`cargo run -p rpi-test-support --example normalize-diff -- <expected> <actual>` — normalizes each side, diffs, and prints the first difference (line number + context).

Normalization rules (`rpi-test-support/src/normalize.rs`):

- `timestamp` keys → type-preserving constants (number → `0`, string → `"<ts>"`)
- id keys (`id`/`parentId`/`fromId`/`firstKeptEntryId`/`toolCallId`/`sessionId`/`responseId`/`parentSession`) and uuids anywhere → the uniform placeholder `<id:N>` (first-appearance order)
- ISO-8601 timestamps inside strings → `<ts>`
- configured cwd / agentDir path prefixes → `<path>`
- everything else is kept byte-for-byte

In addition, each parity test strips numeric keys per scenario before `diff_jsonl` (`STRIPPED_KEYS`: `parity_headless_test.rs` strips `usage`/`details`, `parity_compaction_test.rs` strips `usage`/`tokensBefore`/`estimatedTokensAfter`, `parity_tools_test.rs` strips `usage`/`willRetry`/`details`) — token accounting numbers do not participate in parity; this stripping currently lives in three test files (not yet moved down into rpi-test-support).

## 5. Itemized parity-level baseline list

Six upstream documents (`external/pi/packages/coding-agent/docs/`) are the byte/behavior-level parity baselines. The table below registers"document item → parity anchor"; anchor status fills in as tasks progress (✅ = anchored, ⏳ = planned task).

### 5.1 `session-format.md` (T07 home)

| Item | Anchor | Status |
|------|--------|--------|
| File location `sessions/--<path>--/<ts>_<uuid>.jsonl` | T07 unit tests + fixtures header | ⏳ T07 |
| Session version (v1→v2→v3 migration, current v3) | T07 migration cases | ⏳ T07 |
| Entry base (`id` 8-hex / `parentId` / ISO `timestamp`) | all `generated/*/session.jsonl` | ✅ T02 |
| SessionHeader (incl. `parentSession` variant) | first line of `generated/*/session.jsonl` | ✅ T02 (parentSession variant ⏳ T07) |
| SessionMessageEntry (user/assistant/toolResult) | `single-turn` / `tool-calls` / `abort` | ✅ T02 |
| ModelChangeEntry / ThinkingLevelChangeEntry | lines 2/3 of each fixture | ✅ T02 |
| CompactionEntry (firstKeptEntryId / retainedTail / usage / details / fromHook) | `compaction-threshold` / `compaction-overflow` fixtures | ✅ T08 (firstKeptEntryId form; retainedTail read compatibility see D-012) |
| BranchSummaryEntry / CustomEntry / CustomMessageEntry / LabelEntry / SessionInfoEntry | — | ⏳ T07/T08 |
| Extended messages (bashExecution / custom / branchSummary / compactionSummary) | — | ⏳ T07/T08 |
| Tree Structure / Context Building algorithm | T07 unit tests | ⏳ T07 |
| Persisted shape of stopReason=length / aborted | `length-truncation` / `abort` | ✅ T02 |

### 5.2 `rpc.md` (T10 home)

| Item | Anchor | Status |
|------|--------|--------|
| Protocol framing (JSONL request/response/event) | RPC transcript fixtures | ⏳ T10 |
| All 32 commands (prompt/steer/follow_up/abort/new_session/get_state/get_messages/set_model/cycle_model/get_available_models/set_thinking_level/cycle_thinking_level/get_available_thinking_levels/set_steering_mode/set_follow_up_mode/compact/set_auto_compaction/set_auto_retry/abort_retry/bash/abort_bash/get_session_stats/export_html/switch_session/fork/clone etc.) | RPC transcript fixtures + contract tests | ⏳ T10 |
| steer/followUp/abort event semantics | `steering-followup` / `abort` event transcripts | ✅ T02 (SDK layer; RPC layer ⏳ T10) |

### 5.3 `compaction.md` (T08 home)

| Item | Anchor | Status |
|------|--------|--------|
| Trigger conditions / cut-point rules / split turns | T08 golden cases (`compaction/golden.json`) + `compaction_runner_test` + compaction fixtures | ✅ T08 |
| CompactionEntry / BranchSummaryEntry structure | `compaction-threshold` / `compaction-overflow` fixtures (CompactionEntry); BranchSummaryEntry preparation/filling in T08 golden unit tests | ✅ T08 (BranchSummaryEntry persistence ⏳ T12/T16) |
| Summary Format section template (Goal/Constraints/Progress/…/Critical Context) | T08 `compaction/prompts/*.txt` byte-for-byte comparison | ✅ T08 |
| Message Serialization | T08 golden cases (serializeConversation) | ✅ T08 |
| session_before_compact / session_before_tree extended semantics | T15 extension event parity | ⏳ T15 |
| Settings (threshold fields) | T08 cases (reserveTokens/keepRecentTokens); settings file wiring `parity_resources_test::parity_settings_*` | ✅ T08 + ✅ T09 |

### 5.4 `keybindings.md` (T11/T12 home)

| Item | Anchor | Status |
|------|--------|--------|
| Key Format parsing | T11 unit tests | ⏳ T11 |
| Default binding tables for all actions (per-table across 12 sections) | T12 binding-table snapshot golden files | ⏳ T12 |
| Custom config merge semantics | T09/T12 cases | ⏳ T12 |

### 5.5 `tmux.md` / 5.6 `terminal-setup.md` (T11/T12 home, byte-sequence level)

| Item | Anchor | Status |
|------|--------|--------|
| tmux recommended config and `csi-u` behavior | T12 terminal capability detection cases | ⏳ T12 |
| Per-terminal (Kitty/iTerm2/Apple/Ghostty/WezTerm/Alacritty/VS Code/Windows Terminal/xfce4/IntelliJ) settings and escape sequences | T11/T12 VirtualTerminal frame parity (CSI 2026 jitter removed) | ⏳ T11/T12 |

## V16-07 note: `tool-calls` bash `structuredContent` (2026-10-02)

The `tool-calls` golden's bash `tool_execution_end.result` carries the
`structuredContent` value upstream v1.0.0 added (`bash.ts:386-407`:
`output` / `truncated` / `exit_code` / `wall_time_seconds`, plus
`full_output_path` when truncated). The committed goldens were recorded
against `19451accd` (v0.86.1+1), so that one line was updated by hand to the
v1.0.0 shape; the field is byte-checked against the v1.0.0 source, and the
agent-level parity stand-in returns the same value
(`crates/rpi-agent/tests/parity_events_test.rs::fixture_bash_tool`). A full
re-record at the v0.1.6 pin (`a13d35a74`) is deferred to the next
fixture-generation pass (the recorder builds upstream, which is out of scope
for V16-07); the value is pin-stable.

## V17-02 note: `tool-calls` read `structuredContent` (2026-10-12)

The same golden's read `tool_execution_end.result` carries the
`structuredContent` value upstream v1.0.4 added (`read.ts` `readOutputSchema`
+ `toReadOutput`, commit `021eae60a`): the text for text files, or an image
block with its note for images. The committed golden was recorded against
`19451accd` (v0.86.1+1), so that one line was updated by hand to the v1.1.0
shape (same approach as the V16-07 note above); the value is pin-stable and
byte-checked during the V17-02 codemode end-to-end test
(`crates/rpi/tests/codemode_test.rs::codemode_read_resolves_images_to_image_blocks`).

## V18-00 export HTML asset synchronization (2026-10-26)

The six embedded assets under `crates/rpi/src/core/export_html/` are generated
from `external/pi/packages/coding-agent/src/core/export-html/`; V19-00 refreshed
them mechanically at Pi v1.5.2 `b4afdddf44e059c67ccf5097e5317d913521b470` and
V110-00 at Pi v1.7.0 `fb0fe823539f6d04850f6e34748c01f01f212e1f` (`template.js`
only). Do not edit them by hand. From the repository root, run:

```bash
python3 scripts/sync-export-html-assets.py --pin fb0fe823539f6d04850f6e34748c01f01f212e1f
python3 scripts/sync-export-html-assets.py --pin fb0fe823539f6d04850f6e34748c01f01f212e1f --check
```

The declared outputs are `template.html`, `template.css`, `template.js`,
`vendor/marked.min.js`, `vendor/marked-cjk-friendly.min.js`, and
`vendor/highlight.min.js`. Everything except `template.js` is copied byte for
byte. `template.js` permits only these three brand renames:
`pi-url-params` → `rpi-url-params`,
`pi-share-base-url` → `rpi-share-base-url`, and
`pi-share:v1:` → `rpi-share:v1:`. The script asserts the exact checkout pin and
fails on missing inputs, undeclared outputs, missing brand tokens, or any diff
in check mode. It never writes under `external/`; `--check` computes expected
bytes in memory without writing. Repeating generation must produce identical
bytes.

`export_html.rs` embeds and substitutes the CJK asset between `MARKED_JS` and
`HIGHLIGHT_JS`, matching upstream `index.ts`. The M0 tests are
`python3 -B scripts/test-sync-export-html-assets.py` for deterministic
synchronization and `export_to_html_writes_placeholder_free_document` for a
real SessionManager → HTML file smoke, including session-data decoding and a
generic placeholder scan. Review of the five behavior-changing upstream files
(`index.ts`, `template.html`, `template.js`, `marked.min.js`, and the new CJK
asset) belongs to V18-04; M0 only restores the deterministic asset baseline and
its consumption path.
