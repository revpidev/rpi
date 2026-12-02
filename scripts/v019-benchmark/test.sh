#!/usr/bin/env bash
# V19-00 replay/proc harness deterministic self-test. Requires release binaries.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
BINARY="${1:-$ROOT/target/release/rpi-v19-replay}"
OUT="${TMPDIR:-/tmp}/rpi-v19-harness-self-test"
printf 'binary: %s\n' "$BINARY"
sha256sum "$BINARY"
rm -rf "$OUT"
mkdir -p "$OUT"

python3 scripts/v019-benchmark/generate_inputs.py --check
python3 -m unittest discover -s scripts/v019-benchmark -p 'test_*.py' -v

python3 scripts/v019-benchmark/run_replay.py \
  --binary "$BINARY" \
  --bundle fixtures/v019-benchmark/bundles/smoke-text-regular.json \
  --output-dir "$OUT/smoke" \
  --repeat 2 >"$OUT/smoke.log"

# V110-08: the SSE count run round-trips provider events through the
# production decoder; the frames must equal the direct run's byte for byte
# and carry sse_buffer_copies on the provider frames.
python3 scripts/v019-benchmark/run_replay.py \
  --binary "$BINARY" \
  --bundle fixtures/v019-benchmark/bundles/smoke-text-regular.json \
  --output-dir "$OUT/smoke-sse" \
  --repeat 1 --transport sse >"$OUT/smoke-sse.log"
cmp "$OUT/smoke/run-1/terminal.bytes" "$OUT/smoke-sse/run-1/terminal.bytes"
python3 - "$OUT/smoke-sse/run-1/frames.jsonl" <<'PY'
import json, sys
frames = [json.loads(line) for line in open(sys.argv[1]) if line.startswith("{")]
frames = [frame for frame in frames if frame.get("type") == "frame"]
with_copies = [frame for frame in frames if "sse_buffer_copies" in frame]
assert with_copies, "no frame carries sse_buffer_copies"
assert all(frame["sse_buffer_copies"] <= 1 for frame in with_copies), with_copies[:3]
PY

# Evidence paths must not leak into the logical cwd or the frame hashes. This
# is the stable/candidate A/B case, not merely two repeats in one directory.
for root in cross-a cross-b; do
  python3 scripts/v019-benchmark/run_replay.py \
    --binary "$BINARY" \
    --bundle fixtures/v019-benchmark/bundles/smoke-text-regular.json \
    --output-dir "$OUT/$root" \
    --repeat 1 >"$OUT/$root.log"
done
cmp "$OUT/cross-a/run-1/terminal.bytes" "$OUT/cross-b/run-1/terminal.bytes"
python3 - "$OUT/cross-a/run-1/summary.json" "$OUT/cross-b/run-1/summary.json" <<'PY'
import json, sys
left = json.load(open(sys.argv[1]))
right = json.load(open(sys.argv[2]))
for key in ('finalScreenSha256', 'terminalOutputSha256', 'frameHashes'):
    assert left[key] == right[key], key
PY

if python3 scripts/v019-benchmark/run_replay.py \
  --binary "$BINARY" \
  --bundle fixtures/v019-benchmark/bundles/smoke-text-regular.json \
  --output-dir "$OUT/bad-hash" \
  --repeat 1 \
  --input-sha256 0000000000000000000000000000000000000000000000000000000000000000 \
  >"$OUT/bad-hash.log" 2>&1; then
  echo "error: an incorrect input hash was accepted" >&2
  exit 1
fi

INPUT_HASH=$(python3 - <<'PY'
import json
m = json.load(open('fixtures/v019-benchmark/bundles/manifest.json'))
print(m['bundles']['smoke-text-regular.json']['sha256'])
PY
)
LOGICAL_SANDBOX="${TMPDIR:-/tmp}/rpi-v19-replay-sandbox/smoke-text-regular"
# The preceding smoke/cross runs create the logical agent dir. Assert it so a
# reordered script cannot make this negative fail for the wrong reason.
test -f "$LOGICAL_SANDBOX/agent/models.json"
if env -u RPI_V19_BENCHMARK_LOG RPI_OFFLINE=1 "$BINARY" \
  --bundle fixtures/v019-benchmark/bundles/smoke-text-regular.json \
  --agent-dir "$LOGICAL_SANDBOX/agent" \
  --cwd "$LOGICAL_SANDBOX/cwd" \
  --summary "$OUT/missing-log-summary.json" \
  --terminal-output "$OUT/missing-log-terminal.bytes" \
  --input-sha256 "$INPUT_HASH" >"$OUT/missing-log.log" 2>&1; then
  echo "error: replay passed without a frame log" >&2
  exit 1
fi
grep -q 'RPI_V19_BENCHMARK_LOG is required' "$OUT/missing-log.log"

cargo build -q -p rpi --bin rpi-v19-replay --features v19-benchmark
if target/debug/rpi-v19-replay >"$OUT/debug-profile.log" 2>&1; then
  echo "error: replay passed in a debug build" >&2
  exit 1
fi
grep -q 'requires a release-profile build' "$OUT/debug-profile.log"

python3 scripts/v019-benchmark/proc_sample.py capture \
  --pid $$ --label harness-self-test --output "$OUT/proc"
PID=$(python3 - "$OUT/proc/capture.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))['processes'][0]['pid'])
PY
)
python3 scripts/v019-benchmark/proc_sample.py compare \
  --baseline "$OUT/proc/$PID/summary.json" \
  --candidate "$OUT/proc/$PID/summary.json" \
  --output "$OUT/proc/delta.json"
python3 scripts/v019-benchmark/proc_sample.py check-budget --report "$OUT/proc/delta.json"

# V110-00: count judgment end to end (smoke scenario, one run; the slope gate
# needs code-fullscreen-new-100tps and is exercised by the unit tests and the
# formal suites) and two fail-closed negatives: a tampered input hash must be
# refused, and --slope without the gated scenario must not pass vacuously.
python3 scripts/v019-benchmark/run_suite.py --suite cpu --binary "$BINARY" \
  --output-dir "$OUT/judge" --repeat 1 --include-smoke --only smoke-text-regular \
  --source-commit harness-self-test --overlay-sha256 harness-self-test \
  --count-invariants >"$OUT/judge.log"
test -s "$OUT/judge/judgment.json"
if python3 scripts/v019-benchmark/run_suite.py --suite-report "$OUT/judge/suite-report.json" \
  --slope >"$OUT/judge-no-gate.log" 2>&1; then
  echo "error: --slope passed without the gated scenario" >&2
  exit 1
fi
grep -q 'not in the suite' "$OUT/judge-no-gate.log"
python3 - "$OUT/judge/suite-report.json" "$OUT/judge-tampered.json" <<'PY'
import json, sys
suite = json.load(open(sys.argv[1]))
suite["reports"][0]["inputSha256"] = "0" * 64
json.dump(suite, open(sys.argv[2], "w"))
PY
if python3 scripts/v019-benchmark/run_suite.py --suite-report "$OUT/judge-tampered.json" \
  --slope >"$OUT/judge-negative.log" 2>&1; then
  echo "error: a tampered input hash was judged" >&2
  exit 1
fi
grep -q 'input hash' "$OUT/judge-negative.log"

# V110-00: same-measurement-path pair procedure with the same binary on both
# sides (replacement by rename, NxN = 2x2 here) must report a zero code-page
# delta and pass the budget.
PAIRS="$OUT/codepage-pairs"
mkdir -p "$PAIRS/measure"
python3 scripts/v019-benchmark/codepage_pairs.py run \
  --baseline-binary "$BINARY" --candidate-binary "$BINARY" \
  --baseline-extension-dir "$(dirname "$BINARY")" \
  --candidate-extension-dir "$(dirname "$BINARY")" \
  --measure-dir "$PAIRS/measure" \
  --bundle fixtures/v019-benchmark/bundles/memory-empty-default.json \
  --output-dir "$PAIRS" --repeat 2 >"$OUT/codepage-pairs.log"
python3 scripts/v019-benchmark/codepage_pairs.py judge \
  --baseline-dir "$PAIRS/baseline" --candidate-dir "$PAIRS/candidate" \
  --label startup --output "$PAIRS/pairs.json" | tee -a "$OUT/codepage-pairs.log"
test "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pairCount"])' "$PAIRS/pairs.json")" = 4

printf 'ok: V19-00 replay and /proc harness self-test passed; logs: %s\n' "$OUT"
