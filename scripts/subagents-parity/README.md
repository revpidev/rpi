# subagents parity harness (TE04 G3; dual-track V110-04 rotation)

Drives the pinned upstream pi-subagents and this crate's `build_rpi_args` / frontmatter parser /
`get_finalOutput` / context-overflow classifier / model-resolution vectors / discovery entry
points with the same fixture set, then diffs the normalized outputs item by item.

## Dual tracks (V110-04 rotation, ADR-0051)

| Track | Upstream | Purpose | Report directory |
|----|------|------|----------|
| `target` (**default**) | the v0.1.10 target pin v0.90.0 (`f8248a7d`, an out-of-repo snapshot) | active parity baseline (full mode set) | `fixtures/generated/subagents-parity-v0900/` |
| `regression` | the retired v0.88.1 snapshot (`83cf25f8`, the v0.1.9 zero-regression baseline) | zero-regression baseline | `fixtures/generated/subagents-parity-v0881/` |

Track names rotate each rebase cycle (TE13 convention): the v0.1.5 window named the then-current
pin `regression` (default) and the new pin `target`; **TE45 kept the default on `target` and moved
the tracks one release window forward** (2026-10, pin v0.70.0 -> v0.74.0 with M0.75), and **TE48
moved them again** (2026-10-16, pin v0.74.0 -> v0.76.1 with V17-00), **TE51** moved them for
the v0.1.8 window (2026-11-01, pin v0.76.1 -> v0.83.0 under ADR-0038; the gitlink was switched
atomically by TE51), **V19-03** moved them for the v0.1.9 window (2026-11-21, pin
v0.83.0 -> v0.88.1 under ADR-0048; the gitlink switched atomically with V19-03), and
**V110-04** moved them for the v0.1.10 window (2026-11-30, pin v0.88.1 -> v0.90.0 under
ADR-0051; the gitlink switches atomically with V110-04). The retired v0.48
archaeology face (live `pi-args.ts`) was removed with the TE37 rotation — the args leg is the
frozen v0.48 golden on both tracks. The two fixture files (`fixtures.json`, `fixtures-target.json`)
are shared and concatenated on both tracks. Both upstream legs read **snapshots** extracted by
`setup-target-source.sh` (the live worktree cannot serve: the discovery chain imports `yaml`,
unresolvable from a pristine `external/`).

## Running

```bash
# One-time prep: tsx installed externally; never written into external/
mkdir -p /tmp/rpi-subagents-parity-deps && cd /tmp/rpi-subagents-parity-deps \
  && npm init -y && npm install tsx@4 --no-save

cd <repo-root>

# Default track (v0.90.0 snapshot = the v0.1.10 target pin, ADR-0051)
bash scripts/subagents-parity/setup-target-source.sh   # extracts BOTH snapshots (target v0.90.0 + regression v0.88.1) + prod deps
node scripts/subagents-parity/run-parity.mjs

# The retired v0.88.1 snapshot track (zero-regression baseline)
node scripts/subagents-parity/run-parity.mjs --track=regression

# Re-record the argv/env frozen baseline ([RPI-OWN], ADR-0025 §4; v0.48-era worktree + RPI_SUBAGENTS_PARITY_ARGS_LEGACY=1 required)
node scripts/subagents-parity/run-parity.mjs --record-args-golden
```

The Rust leg is built by `run-parity.mjs` itself (near-zero cost on cargo cache hits) and **executed from a private copy**:
each plugin crate's parity example is uniquely named (here `subagents_parity_runner`), so `target/debug/examples/`
no longer suffers name collisions (P2-9), where the example would belong to whichever crate built
last and the mcp harness would overwrite it (a harness defect found during TE13 testing).
The private copy keeps the two harnesses out of each other's way while keeping example names compatible with existing docs.

Exit code: non-zero = **unattributed** differences exist (both tracks); `ATTRIBUTED-OK` = every
difference is triaged in the track's manifest.

### Target-track discovery leg (TE15, R7.1.3)

`--track=target` runs an extra `discovery` mode: the same tree case is materialized **by both sides** —
the upstream leg places the fixture's `<CFGDIR>` as `.pi`, the Rust leg as `.rpi`, and the output normalizes that
segment back to `<CFGDIR>`; both sides call the **real discovery entry points** (upstream
`discoverAgents(cwd, "user")` from each track snapshot, rpi `discover_agents_with_user_dirs_with_diagnostics`), comparing
`agents` (name/source/path) and `diagnostics` (path/source/error) filtered to that tree. The upstream leg points HOME /
USERPROFILE / `PI_CODING_AGENT_DIR` at an out-of-repo sandbox and sets `PI_OFFLINE=1` (skipping
`npm root -g`); scope `user` makes the upstream snapshot take the `discoverAgentsUncached` path, so multiple cases
within one process don't pollute each other; built-in agents and `~/.agents` are filtered out by
path on both sides. Symlink cases are created on non-Windows platforms only (both sides skip
them consistently; see `fixtures/subagents-v066/discovery/materialize.json`).

## Target-track upstream source (out-of-repo; zero writes to external/)

`setup-target-source.sh` uses `git -C external/pi-subagents archive <pin>` to extract BOTH snapshots —
the v0.90.0 target into `/tmp/rpi-subagents-parity-target-v0900` and the v0.88.1
regression source into `/tmp/rpi-subagents-parity-regression-v0881` (each overridable via
`RPI_SUBAGENTS_TARGET_SRC` / `RPI_SUBAGENTS_REGRESSION_SRC`; `--skip-regression` skips the latter) —
no checkout,
no `git worktree add`, no submodule HEAD changes — so
`git -C external/pi-subagents status --porcelain`
stays empty. Inside each snapshot, `npm install --omit=dev` installs the prod dependencies of the snapshot's own
`package.json` (the frontmatter/agents chain imports `yaml` at runtime). The fetch range needs only one
`git -C external/pi-subagents fetch --deepen=350 origin` (read-only).

## The [RPI-OWN] argv/env baseline

Upstream v0.65+ deleted `src/runs/shared/pi-args.ts` / `buildPiArgs` (sub agents moved to in-process
AgentSession), so the rpi subprocess model's argv/env assembly has no upstream counterpart (R7.1.0.4, ADR-0025 §4):

- both tracks compare against the **frozen golden file** `args-golden-v048.json` — recorded from
  the v0.48 upstream leg by `--record-args-golden` (session-base placeholders normalized to `<SESSION_BASE>`;
  only the non-inline cases of fixtures.json are re-recorded; re-recording requires a v0.48-era
  worktree and `RPI_SUBAGENTS_PARITY_ARGS_LEGACY=1` since every reachable pin deleted pi-args.ts);
- when M2/M3 change argv/env via the R7.1.4 series, the corresponding task updates the golden file and registers
  "old expectation → new expectation + evidence" per G2;
- **TE18 addendum**: new semantics with no upstream recorder (`--exclude-tools` and other behaviors upstream never
  had on the argv surface) land as **inline [RPI-OWN] goldens** in the `expected` field of
  `fixtures-target.json` cases, compared by the orchestrator's `compareArgsTarget` directly against the Rust leg
  (bypassing the upstream leg);
  semantic correctness is pinned by the task's §3.3 rules + crate unit tests, with the inline goldens guarding
  against future regressions.

### TE18 addition: the model-resolution leg (target track)

`--track=target` runs an extra `model` mode: shared fixtures (registry/parentModel/origin) drive both the v0.66
snapshot's `resolveSubagentModelOverride` / `buildModelCandidates` and the corresponding rpi implementations
(`parity::resolve_subagent_model_override_public` /
`build_model_candidates_public`), both sides emitting `{resolved|candidates}` or `{error}`
(fail-closed throws diff identically on both sides), covering empty-registry passthrough / hit normalization /
thinking-suffix retry / miss fail-closed (#1093) and the origin-aware candidate chain.

## Attribution rules (target track)

Every target-track difference must hit `expected-target-diffs-v0900.json` (the v0.1.10 target manifest; the regression
track uses the V19-03 target manifest `expected-target-diffs-v0881.json`), or the report lands in `### unattributed` with a non-zero exit code:

- `upstream-semantics`: new-tag behavior rpi hasn't adopted yet (attached R entry + owning task);
- `rpi-deviation`: deviations where rpi's existing implementation disagrees with both pins;
- each entry carries `mode/case`, `section`, `r`, `owner`; the report summarizes in two sections.
- A difference field of `null` means the Rust-side function isn't implemented yet (e.g. M0's `isContextOverflow` /
  `isRetryableModelFailureAttempt`), attributed through the same two sections — never silently skipped.

> **TE14 landing note (2026-09-09)**: `expected-target-diffs.json` has been emptied —
> after R7.1.2.1's five mode-table entries landed (`REQUEST_LIMIT_EXCEEDED`/`usage limit`/
> `connection (error|reset|closed|aborted)`/`\b500\b`/`internal server error`) together with
> `isContextOverflow` (R7.1.2.2) and `isRetryableModelFailureAttempt` (R7.1.2.3),
> all 16 fallback cases `MATCH` (target track 43/43), with the report at
> `fixtures/generated/subagents-parity-v066/parity-report.md` (`RESULT: MATCH`).
> If TE15–TE18 produce new differences later, attribute them by appending to the list under the original rules.

## Composition

| File | Responsibility |
|------|------|
| `fixtures.json` | Shared baseline cases: 9 groups of argv/env inputs, 6 groups of frontmatter content, 5 groups of message arrays |
| `fixtures-target.json` | Target-track additions: frontmatter (inherit/false, excludeTools, broken frontmatter, thinking), final-output, fallback vectors (post-#2270/TE39: context-overflow only), discovery tree (TE15), notify (TE17), **inline argv [RPI-OWN] goldens (TE18: the excludeTools surface, no upstream recorder; expectations inline in the cases) and model-resolution vectors (TE18 R7.1.4.4/.5, re-anchored by TE39 at v0.70 `model-resolution.ts`)** |
| `args-golden-v048.json` | The frozen argv/env golden file ([RPI-OWN]; covers only the 9 cases of fixtures.json; `--record-args-golden` re-records only the non-inline cases) |
| `expected-target-diffs.json` | The regression-track difference attribution list (historical, emptied by TE14) |
| `expected-target-diffs-v0900.json` | The v0.1.10 target-track attribution manifest (V110-04; the S10 provider hint stays `rpi-deviation`) |
| `expected-target-diffs-v0881.json` | The v0.1.9 target-track attribution manifest (V19-03), reused as the v0.1.10 regression-track manifest (S10 hint as `rpi-deviation`) |
| `expected-target-diffs-v0830.json` | The v0.1.8 target-track attribution manifest, reused as the v0.1.9 regression-track manifest (S10 hint as `upstream-semantics`; historical) |
| `expected-target-diffs-v0761.json` | The v0.1.7 target-track manifest, reused as TE51's regression-track manifest: it carries the two `upstream-semantics` frontmatter cases (#2995/#3017) the v0.83.0 implementation intentionally changes |
| `expected-target-diffs-v074.json` | The v0.1.6 target-track attribution manifest (TE45 seed; closed empty; historical) |
| `expected-target-diffs-v070.json` | The v0.1.5 target-track attribution manifest (TE37 seed; closed empty by TE38/TE39; historical) |
| `upstream-runner.mjs` | Runs upstream modules directly via tsx from the track root (v0.90.0 snapshot = target; v0.88.1 snapshot = regression); args via the golden file on both tracks; fallback/model anchored at the target's `model-resolution.ts` (TE39 followed the #2270 removal; TE45 re-anchored the `scoped` token + provider-prefixed id work; TE48 recorded the v0.76.1 virtual-model verification branch; TE51 drives the #2913 reply-text split and records the closest-registry-model candidates as an undriven face) |
| `setup-target-source.sh` | Extracts the v0.90.0 target and v0.88.1 regression snapshots out-of-repo + installs their prod dependencies (zero writes to external/) |
| `examples/subagents_parity_runner.rs` | Drives this crate with the same fixtures (parity facade, `lib.rs::parity`); built by the orchestrator and executed from a private copy |
| `run-parity.mjs` | Orchestration + normalized diff + attribution + report writing; fixture materialization and the Rust binary copy land in out-of-repo temp directories |

The historical `fixtures/generated/subagents-parity/`, `…-v066/`, `…-v070/` and `…-v074/`
reports are frozen artifacts and retain their original `generated:` timestamps; the TE51
tracks (`…-v0830/`, `…-v0761/`) are timestamp-free and byte-reproducible.

### v0.90.0 skeleton facts (V110-04 close reads, ADR-0051)

- Of the driven faces only three changed between v0.88.1 and v0.90.0: `src/agents/agents.ts` (+5: the
  `agentRunDescription` helper for lifecycle-event descriptions, not on the discovery path), `src/shared/utils.ts`
  (+9: `isStatusAccessError`, not on the `getFinalOutput` path) and `src/runs/background/notify.ts` (+13/−3: the
  completion notice now renders the parallel handoff through `formatParallelHandoffLines(path, keptBranches)` and
  parses the kept-branch lines back). `src/agents/frontmatter.ts`, `src/runs/shared/model-resolution.ts`,
  `src/runs/shared/model-scope.ts` and `src/runs/shared/pi-args.ts` (absent) are byte-identical, so the
  frontmatter/fallback/model/args legs are fixture-neutral; the notify leg keeps matching because no notify fixture
  carries `keptBranches` (R110-S06 is pinned Rust-side by the worktree/notice unit tests).
- Upstream v0.90.0 still ships no `pi-args.ts`, so the argv/env face remains the frozen v0.48 golden ([RPI-OWN],
  ADR-0025 §4).

`PI_CODING_AGENT_PACKAGE_ROOT=/tmp` short-circuits upstream `resolvePiPackageRoot`'s
`import.meta.resolve` (the function throws when the package isn't installed; upstream prioritizes the env).

## Normalization allowlist (exemptions and rationale)

1. **Session-path concretization**: the fixture's `/sess/root` is rewritten by the orchestrator to a shared
   temp directory (compared as-is with the same value on both sides; `--session-dir`/`--session` values byte-identical);
   at comparison time `${SESSION_BASE}/sess/root` → `<SESSION_BASE>`, letting the
   frozen golden files recorded across runs compare directly.
2. **Temp directory names**: mkdtemp prefixes `pi-subagent-*` / `rpi-subagent-*`
   (the ADR-0001 rename) → `<TMPDIR>`.
3. **`--extension` values**: upstream injects its own source files (prompt-runtime.ts /
   fanout-child.ts / the permission system), rpi injects this plugin's cdylib (one library serving
   both prompt-runtime and fanout-child roles, TE-D17) → all normalized to `<EXT>`;
   consecutive `<EXT> --extension <EXT>` runs collapse into one entry (a known difference:
   upstream's two source files vs rpi's single cdylib).
4. **env key order**: JS insertion order vs Rust BTreeMap order → both sides compared sorted by key.
5. **Upstream-exclusive env keys dropped**: `PI_SUBAGENT_RUNTIME_ACKNOWLEDGED_EXTENSIONS`
   (the runtime-ack extension receipt, P1), `PI_CODING_AGENT_PACKAGE_ROOT` /
   `PI_SUBAGENTS_PI_CODING_AGENT_PACKAGE_ROOT` (node package-root propagation; rpi has no
   counterpart — both historical names dropped). All other keys align through the
   `PI_SUBAGENT_*` → `RPI_SUBAGENT_*` rename.
6. **rpi-exclusive env keys dropped (added in TE05; TE18 addendum)**: `RPI_SUBAGENT_STEER_INBOX` and
   `RPI_SUBAGENT_SUPERVISOR_CHANNEL_DIR` — rpi-native slots for the steer inbox and the
   supervisor channel directory (FR-P1-04/10); `RPI_NO_GLOBAL_CONTEXT` (TE18 /
   ADR-0026 — the env-switch form on the rpi side of upstream #1560's in-process
   `inheritGlobalContext:false` default; neither pin has an argv/env counterpart; its presence is
   pinned by crate unit tests + an e2e env dump, not by this diff). The above keys are excluded from the diff.
7. **Prompt temp-file contents not compared**: rpi additionally prepends a boundary-instruction block at the
   file head (after `<active_agent>`, before the body — the TE-D17 mechanism-equivalent replacement);
   path-and-flag equality at the argv/env layer suffices.
8. **Brand-mapped strings (ADR-0028)**: the debrand pass renamed model-visible strings on the rpi side
   (e.g. `"the active Pi model registry"` → `"the active rpi model registry"` in launch/model.rs); the
   upstream leg emits the upstream spelling, so `normalizeOutput` maps the pair onto each other before
   diffing (error fields; extend `BRAND_MAP` as more debranded surfaces enter the fixtures). Surfaced by
   the TE37 rotation re-run — the drift existed since the debrand commit but the pre-rotation baseline
   report predated it.

## v0.70 skeleton facts (TE37 close reads, ADR-0029)

- `src/runs/shared/model-fallback.ts` **deleted** (#2270 / f58dfcb5, "remove automatic model
  fallback") — no replacement module; `isRetryableModelFailure` has no src occurrence at v0.70.
  **TE39 ruling (2026-09-27, user-approved): follow the removal** — the rpi fallback surface
  was deleted with it, the retryable/attempt fixtures retired, and the fallback/model legs
  now drive v0.70 `model-resolution.ts` (`isContextOverflow`, `resolveSubagentModelOverride`,
  and `resolveModelSelection` for the surviving single-candidate vectors).
- `src/runs/shared/pi-args.ts` stays absent (deleted v0.65) — the argv/env face remains the frozen
  v0.48 golden ([RPI-OWN], ADR-0025 §4).
- Unchanged faces at v0.70 (verified): `src/agents/frontmatter.ts` (`parseFrontmatter`),
  `src/shared/utils.ts` (`getFinalOutput`); `src/agents/agents.ts` and
  `src/runs/background/notify.ts` were unchanged at v0.70 but changed by v0.74 (below).

## v0.83.0 skeleton facts (TE51 close reads, ADR-0038)

- The four driven faces still exist at v0.83.0 with the same exported entry points
  (`parseFrontmatter`/`parseFrontmatterList`/`parseUnquotedList`, `getFinalOutput`,
  `discoverAgents`, `formatSingleCompletion`/`parseSubagentNotifyContent`,
  `isContextOverflow`/`resolveSubagentModelOverride`/`resolveModelSelection`,
  `resolveModelScopesForAgent`). `src/agents/frontmatter.ts` (+26/−3), `src/shared/utils.ts`
  (+27/−6), `src/runs/shared/model-resolution.ts` (+40/−2), `src/runs/background/notify.ts`
  (+254/−30) and `src/agents/agents.ts` (+127/−48) changed in the range; the legs were
  re-anchored by symbol, not line.
- TE51 adds target-track cases for #2995 (YAML comments in frontmatter lists) and #3017
  (quoted names in tool/extension lists) — `comments-in-tool-lists`,
  `hash-inside-quoted-and-block-scalars`, `quoted-tool-names`, `quoted-block-list-names` — and
  for #2913 (provider stop text / reply-text split in `isContextOverflow`) —
  `overflow-with-appended-reply-text`, `provider-stop-reply-text-is-not-classified`. All MATCH.
- The v0.83.0 model-resolution `closestModelCandidates` addition (#2792, launch-error
  suggestions) and `assistantMessageError` itself are not driven by this harness: the launch-error
  payload is not a pure `(model, registry)` function on the fixture surface, and `utils.ts` is
  driven only through `getFinalOutput`. Both are covered Rust-side (unit tests) and registered in
  the TE51 four-tuple.
- Upstream v0.83.0 still ships no `pi-args.ts`, so the argv/env face remains the frozen v0.48
  golden ([RPI-OWN], ADR-0025 §4).

## v0.76.1 skeleton facts (TE48 close reads, ADR-0036)

- `src/agents/frontmatter.ts` and `src/shared/utils.ts` are **byte-identical** v0.74→v0.76.1
  (`git diff b6bda32f 7d072b91d -- <file>` empty) — the frontmatter/final-output legs are unaffected.
- `src/agents/agents.ts` changed (+121/−82): the builtin-override save/remove/merge writers gained
  the atomic replacement (#2627) and the shared settings file lease (#2680), plus the profile
  `machine` validation (#2619) — the user-scope `discoverAgents` path the discovery leg drives is
  unchanged (the fixture compares name/source/path items only).
- `src/runs/background/notify.ts` changed (+56/−7, #2687/#2689/#2683): the notifier gained queued-wake
  ownership across reloads and the prompt-lifecycle wake path; the `formatSingleCompletion` /
  `parseSubagentNotifyContent` shapes the notify leg drives are unchanged.
- `src/runs/shared/model-resolution.ts` changed (+9/−1, #2638): `formatSubagentModelVerificationError`
  gained the virtual-model branch (`observedVirtualModel`); the fallback/model legs do not drive that
  function, so the rotation is fixture-neutral (rpi has no model-response verification — see the TE48
  four-tuple).
- The MCP direct-tool naming forms (#2607/#2671), the settings/schedule leases (#2675/#2679/#2680/#2682),
  the worktree cleanup apply path (#2655) and the schedule/JS-workflow faces are registered in the TE48
  four-tuple as [DEFER]/[N/A-struct]/[N/A-js]; they are not driven by this harness.

## v0.74 skeleton facts (TE45 close reads, ADR-0034)

- `src/agents/frontmatter.ts` and `src/shared/utils.ts` are **byte-identical** v0.70→v0.74
  (`git diff b72714de b6bda32f -- <file>` empty) — the frontmatter/final-output legs are unaffected.
- `src/agents/agents.ts` changed (advertise through `agentOverrides` #2534, runtime-agent settings
  #2369, the `globalNpmRoot` option for non-blocking startup discovery #2477, `completionGuard`
  removal #2356) — the discovery fixture compares name/source/path items only and the user-scope
  `discoverAgents` path it drives is unchanged.
- `src/runs/background/notify.ts` gained an optional `revival` child line and an internal
  completion-send dedupe registry (#2543-adjacent fixes); the `formatSingleCompletion` /
  `parseSubagentNotifyContent` shapes the notify leg drives are unchanged.
- `src/runs/shared/model-resolution.ts` / `model-scope.ts` gained the `scoped` model-scope token
  and the provider-prefixed id fallback (#2491/#2538) — **implemented in rpi (TE45 W1/W2)** and
  covered by new target-track parity cases; the model leg runs against the target's
  `model-resolution.ts` on both tracks.
- `src/runs/shared/git-environment.ts` is new (#2440, strip Git routing env) — rpi implements the
  same filter in the child spawn env (TE45 W4); the face is not part of the argv golden
  (the golden records the v0.48 argv/env contract, and the filter applies to the spawned process
  environment, not to `buildPiArgs` output).
- `src/extension/(agentOverrides|schemas)/…`, `child-session.ts`, `child-tool-plan.ts`, and the
  `mcp-*` family carry the v0.74 faces owned by the MCP/adapter rebase (TE46: MCP direct tool
  resolution, builtin-MCP priority, config hash) — registered in the TE45 four-tuple as
  [DEFER→TE46] so TE45's parity scope stays on the faces it can drive.

## v0.66 shared-surface changes (target-track close reads, ADR-0025 appendix D)

- `src/runs/shared/pi-args.ts` **deleted** → argv/env moved to [RPI-OWN] (previous section);
- `src/agents/frontmatter.ts` is **byte-identical** v0.48→v0.66 (frontmatter cases share one shape across tracks);
- `src/shared/utils.ts`: `getFinalOutput` gained `stripPiTurnTimingFooter` (#1792; rpi has no such output,
  [N/A], hence no footer cases); `hasEmptyTerminalAssistantResponse` extended with the "empty-text terminal state"
  semantics (R7.1.1.2, TE14);
- `src/runs/shared/model-fallback.ts`: new `REQUEST_LIMIT_EXCEEDED`/`usage limit`/
  `connection (error|reset|closed|aborted)`/`500`/`internal server error` patterns plus
  `isRetryableModelFailureAttempt`/`isContextOverflow`/`recordRetryableModelFailure`
  (R7.1.2.1–.3, TE14); `isRetryableModelFailure` and `formatModelAttemptNote` semantics unchanged.
- `src/agents/agents.ts` discovery surface: `DISCOVERY_PRUNED_DIR_NAMES` gained `.pi`/`sync-backups`
  (#1596/671bc27c); symlinked directories followed as directories + a `visitedDirectories` realpath set
  (#1505/#1510/9433419a); single-file try/catch → `AgentDiscoveryDiagnostic`
  (#1200/e973fa3c). rpi substitutes `.rpi` for `.pi` (ADR-0001); everything else is parity-checked with
  the same semantics (TE15).

## Environment isolation (read before running)

`run-parity.mjs` starts both legs' subprocesses with a **cleaned environment**: every environment key
prefixed `PI_SUBAGENT*` / `RPI_SUBAGENT*` is deleted (`cleanSessionEnv`; the harness's own
`RPI_SUBAGENTS_PARITY_TRACK` is added after cleaning). Reasons:

- the upstream leg's `pi-args.ts` falls back to reading `PI_*` values from the shell, while the Rust leg reads
  `RPI_*` (the bridge renames `PI_SUBAGENT_*` to `RPI_SUBAGENT_*`) — if any of those keys were exported
  in the outer shell, its value would reach only one leg and the args mode would show false MISMATCHes
  (every case except `fork-session-file` goes through the environment fallback). Harnesses before
  2026-08-15 lacked this isolation; to reproduce the old behavior, export a key manually and watch
  the false positives.
- **pi subagent sessions** forward the parent environment to sub agents with a `PI_SUBAGENTS_` prefix
  (seen in the wild: `PI_SUBAGENTS_PI_CODING_AGENT_PACKAGE_ROOT`, the package-root key copied into the
  child's env by `pi-args.ts:641`), so cleaning only `PI_SUBAGENT_PARENT_SESSION` is not enough — running
  the parity inside a pi subagent session used to produce 8 args false MISMATCHes. After the
  2026-09-09 fix all prefix keys are cleaned and both environments (plain shell / pi subagent)
  report `MATCH`.

## Known non-applicable surfaces

- Full tool descriptions: the entry point changed from workflowScript to structured parameters (ADR-0016),
  so the copy necessarily differs; the custom-template mechanism and SAFETY-section structure are covered by
  crate unit tests.
- Session entry filtering: upstream filters inside the subprocess context event, rpi filters on the fork branch's
  file (design §3.4) — equivalent results at different layers (e2e scenario 3 covers it).
- The turn-timing footer (#1792): rpi has no such output; no parity cases per [N/A]
  (03 appendix C.3).
