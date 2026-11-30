# ask-user-question parity harness (TE28/TE29 G3/G12)

Drives the **pinned upstream pure-function modules** (`juicesharp/rpiv-mono` →
`packages/rpiv-ask-user-question/`) against the Rust port in
`crates/rpi-ext-ask-user-question` and diffs the two legs case by case.
**Non-zero exit = any unattributed difference.**

Dual-track rotation (V110-04, ADR-0051; TE51 moved v2.13.8 -> v2.15.0 under
ADR-0038 before it): `target` (default) = the v0.1.10 target pin **v2.16.0**
@ `a410e921`; `regression` = the retired v0.1.8/v0.1.9 pin **v2.15.0** @
`ce6d3530`. Both snapshots are read from the git object database (`git show
<pin>:<path>`), so `external/rpiv-mono` stays read-only and its HEAD may sit
on either pin while the rebase lands.

```bash
# one-time: the orchestrator installs tsx + typebox into the deps dir
# (override with RPI_ASKQ_PARITY_DEPS; default /tmp/rpi-ask-user-question-parity-deps)
node scripts/ask-user-question-parity/run-parity.mjs                    # target
node scripts/ask-user-question-parity/run-parity.mjs --track=regression # archaeology
```

The orchestrator builds this crate's `ask_user_question_parity_runner` example
itself before the Rust leg (two workspace crates ship a parity runner —
ask-user-question / subagents — and both use unique example names, P2-9, so
`target/debug/examples/` has no same-name collision). The in-script
build makes the harness independent of workspace build order (mcp-parity
precedent); a manual `cargo build -p rpi-ext-ask-user-question --example
ask_user_question_parity_runner` step is therefore optional.

Report: `fixtures/generated/ask-user-question-parity-v2160/parity-report.md`
(target) / `fixtures/generated/ask-user-question-parity-v2150/parity-report.md`
(regression), plus the `upstream-<group>.jsonl` / `rust-<group>.jsonl` raw
legs. The target track attributes pending differences through
`expected-diffs-v2160.json` (`{key: "group/case", section, r, owner}`); the
regression track reuses the closed TE51 target manifest `expected-diffs-v2150.json`
(the retired v2.13.8 archaeology manifest `expected-diffs-v2138.json` stays for the record).

## What runs

| File | Role |
|------|------|
| `fixtures.json` | Shared cases, grouped `schema` / `normalize` / `validate` / `envelope` / `row-intent` / `rpc` / `state` / `keys` / `preview` |
| `upstream-runner.mjs` | Imports the upstream TS modules via `tsx` and prints one JSON line per case |
| `run-parity.mjs` | Verifies the submodule HEAD is one of the two track pins, materializes the track snapshot (+ the `@earendil-works/pi-tui` keys stub), runs both legs, normalizes, diffs, attributes pending target diffs, checks the golden-frame baseline (target only), writes the report |
| `gen-golden-frames.mjs` | Re-records `golden-frames/*.jsonl` from the native fixture component (run deliberately; the files are committed) |
| `examples/ask_user_question_parity_runner.rs` (in the crate) | Rust leg over the same fixtures via the `parity` facade |

## Snapshot policy (external/ stays read-only)

Node resolves bare specifiers (`typebox`) by walking up from the importing
file, so running the upstream modules **in place** would require writing a
`node_modules/` into the submodule. Instead `run-parity.mjs` extracts the driven
modules from the tracked pin into `$RPI_ASKQ_PARITY_DEPS/snapshot-<track>/`
(fresh every run, `git show` only) and records each file's sha256 in the
report. The deps dir carries `tsx` + the
`typebox` version from the upstream `package-lock.json` (1.3.6). The submodule
HEAD must be one of the two track pins (`a410e921cd…` target / `ce6d353041…`
regression); snapshots come from the git object database.

Driven modules: `tool/{types,normalize-params,validate-questionnaire,response-envelope,format-answer}.ts`,
`state/{row-intent,i18n-bridge,state-reducer,key-router}.ts` + `rpc-fallback.ts` +
`view/components/preview/{preview-layout-decider,preview-box-renderer}.ts` (type-only imports into
`view/` are erased by tsx; the i18n bridge falls back to its identity `t` when the `rpiv-i18n` SDK is
absent — the harness deps do not install it — so every leg runs on canonical English, and the Rust
leg pins `I18n::for_locale("en")` to match).

`state/key-router.ts` imports `@earendil-works/pi-tui` (`Key`, `matchesKey`). The harness writes a stub
package into `$RPI_ASKQ_PARITY_DEPS/node_modules/@earendil-works/pi-tui/` whose entry is a **verbatim
copy** of `external/pi/packages/tui/src/keys.ts` @ `9841914c`, and a `utils.ts` copy for the preview
layout (both self-contained; their hashes are recorded in the report). The Rust leg matches through `rpi_tui::keys::matches_key`, the port of the same source.

## Normalization whitelist

- **Key order**: both legs are deep-sorted before comparison (JS insertion
  order vs `serde_json` map order). Values, strings and array order are
  compared verbatim — there is no other normalization.
- **Locales**: the vendored `crates/rpi-ext-ask-user-question/locales/*.json`
  are compared **byte-for-byte** (sha256) against the submodule, with no
  whitelist.

## Fixture groups

- `schema` — full `QuestionParamsSchema` + constants + reserved/sentinel
  labels (canonical-JSON equality against live TypeBox output).
- `normalize` — CRLF / lone CR / mixed / astral / absent-vs-empty `preview` /
  `multiSelect` presence.
- `validate` — all six error codes, `reserved_label` before
  `duplicate_option_label`, duplicate-question precedence, case-sensitive
  reserved matching.
- `envelope` — option/custom/multi, `(no input)` placeholders, preview/notes
  suffixes, global note, cancel, partial submission, `null` result,
  out-of-order answers.
- `row-intent` — sentinel append matrix + the full `ROW_INTENT_META` /
  `LABELS_BY_KIND` / reserved-set constants.
- `rpc` (TE29) — `hasDialogUI` judgment table (`{select, input}` flags + `undefined` ui) and the
  sequential dialog walker: each case drives a scripted `DialogUI` (`{reply}` / `{cancel}` entries,
  exhausted script = dismiss) and compares the recorded calls (method/title/options/placeholder) and
  the final `QuestionnaireResult` verbatim — titles (header prefix, preview folding, ≤600 UTF-16-unit
  truncation incl. a clean astral boundary), option lines + sentinel row, multi-select token parsing
  (indices/dedup/space/period/out-of-range/empty commit/custom), cancels and mid-walk partial answers.
  The astral fixture pins a *clean* boundary on purpose — a cut that would split a surrogate pair
  cannot be byte-pinned (JS `slice` keeps a lone surrogate, which is invalid UTF-8 in Rust; the
  walker stops at the previous char instead, see `rpc_fallback.rs::truncate_utf16`).

- `state` (TE30) — dialog state machine vectors: each case runs an action
  sequence through the upstream `state/state-reducer.ts` (`reduce`) and the
  Rust `reducer::apply`, comparing the canonical per-step state snapshot
  (maps/sets as sorted JSON) plus the effect list. Coverage mirrors the
  upstream `state-reducer.test.ts` scenarios (nav/draft restore, tab switch,
  confirm/custom/preview/notes, multi toggle + empty selection, multi_confirm,
  input clear/edit/replace, notes enter/exit/forward, submit/cancel/submit_nav,
  collapse, ignore).
- `keys` (TE30) — key router cascade: each setup state (single/multi question,
  inline input single/multi-line, Submit tab, notes open, collapsed, two
  questions, answered, empty questions, `collapseKey:"off"`) is routed through
  the group-level `keyMatrix` (Enter/Space/`n`/Esc/CSI+SS3 arrows/Tab/Shift+Tab/
  Left/Right/`Ctrl+]`/newline/`Ctrl+U`/`Ctrl+G`/plain text/Kitty sequences) and
  compared action-by-action against the upstream `state/key-router.ts`.
- `preview` — preview layout gates: width/height/focus/notes-affordance
  matrix and the bordered-box/fence-marker renderer vectors.

## Golden frames (TE30)

`golden-frames/<scenario>-<width>.jsonl` (committed) freezes the native
fixture component's `{lines,cursor?,done?}` frames for the Q2 matrix — single
question / four questions / multi-select / inline-input draft / Submit page at
80/100/120 columns. The Rust integration test
(`crates/rpi-ext-ask-user-question/tests/golden_frames.rs`) re-renders and
compares byte-for-byte; `run-parity.mjs` does the same as part of the harness.
Re-record deliberately with `node scripts/ask-user-question-parity/gen-golden-frames.mjs`
and review the diff (TE31 re-records this baseline for the rich-interaction
pass).
