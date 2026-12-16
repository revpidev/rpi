#!/usr/bin/env bash
# Unified fail-fast, diff-aware local quality gate runner for the rpi workspace.
#
# Key improvements over ad-hoc gate scripts:
#   1. Fail-fast ordering: fast static checks (fmt, G15, verify-upstream,
#      advisories, clippy)
#      run BEFORE the test suite and installers, stopping immediately on error
#      unless --no-fail-fast is passed.
#   2. Parallel test execution: compiles once with unified `--workspace`
#      features and runs the consolidated test binaries concurrently via
#      `scripts/run-test-binaries-parallel.py` (default), or supports
#      `--runner nextest` / `--runner cargo-test`.
#   3. Diff-aware mode (--diff-base <ref>): skips unchanged surfaces during
#      iteration/review rounds (docs-only commits skip Rust tests/installers;
#      installers only run when installer files change or --full is passed).
#   4. /tmp free-space floor check (KI-08) and load snapshots for reproducibility.
#
# Usage:
#   bash scripts/run-gates.sh [options]
#
# Options:
#   --out-dir <dir>       Directory for logs and summary.txt (default: build/logs/gates-<UTC>;
#                         relative paths resolve against the repository root)
#   --diff-base <ref>     Enable diff-aware skipping relative to git ref (e.g. HEAD~1, origin/v0.1.10-baseline)
#   --full                Run every gate unconditionally (tests, doctests, installers)
#   --runner <mode>       Test runner: parallel (default), cargo-test, or nextest
#   --cargo-test          Alias for --runner cargo-test
#   --no-fail-fast        Continue running remaining gates after a failure
#   --tmp-min-gib <N>     Minimum free GiB required on /tmp (default: $RPI_GATES_TMP_MIN_GIB or 8)
#   -h, --help            Show this help message
set -uo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

OUT_DIR=""
DIFF_BASE="${RPI_GATES_DIFF_BASE:-}"
FULL_MODE=0
TEST_RUNNER="parallel"
FAIL_FAST=1
MIN_TMP_GIB="${RPI_GATES_TMP_MIN_GIB:-8}"

while [ $# -gt 0 ]; do
    case "$1" in
        --out-dir|--diff-base|--runner|--tmp-min-gib)
            if [ $# -lt 2 ]; then
                echo "run-gates.sh: $1 requires a value" >&2
                exit 2
            fi
            case "$1" in
                --out-dir) OUT_DIR="$2" ;;
                --diff-base) DIFF_BASE="$2" ;;
                --runner) TEST_RUNNER="$2" ;;
                --tmp-min-gib) MIN_TMP_GIB="$2" ;;
            esac
            shift 2
            ;;
        --full)
            FULL_MODE=1
            shift
            ;;
        --cargo-test)
            TEST_RUNNER="cargo-test"
            shift
            ;;
        --no-fail-fast)
            FAIL_FAST=0
            shift
            ;;
        -h|--help)
            sed -n '2,28p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "run-gates.sh: unknown option: $1" >&2
            exit 2
            ;;
    esac
done

if [ -z "$OUT_DIR" ]; then
    OUT_DIR="$REPO_ROOT/build/logs/gates-$(date -u +%Y%m%dT%H%M%SZ)"
else
    case "$OUT_DIR" in
        /*) ;;
        *) OUT_DIR="$REPO_ROOT/$OUT_DIR" ;;
    esac
fi
mkdir -p "$OUT_DIR"

cd "$REPO_ROOT"
unset RPI_NO_GLOBAL_CONTEXT RPI_SUBAGENT_CHILD AI_AGENT
export TMPDIR="${TMPDIR:-/tmp}"

snapshot() {
    {
        echo "## $1  $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        uptime
        ps -eo pid,pcpu,pmem,etimes,comm --sort=-pcpu | head -12
    } > "$OUT_DIR/load-$1.txt"
}

# Pre-gate /tmp floor check (KI-08).
avail_kib=$(df --output=avail "$TMPDIR" | tail -1 | tr -d ' ')
need_kib=$((MIN_TMP_GIB * 1024 * 1024))
if [ "$avail_kib" -lt "$need_kib" ]; then
    echo "$TMPDIR has $((avail_kib / 1024 / 1024)) GiB free, below the ${MIN_TMP_GIB} GiB pre-gate floor (KI-08); stopping" | tee -a "$OUT_DIR/summary.txt"
    df -h "$TMPDIR" >> "$OUT_DIR/summary.txt"
    exit 3
fi

# Determine which surfaces need to run.
RUN_RUST=1
RUN_INSTALL_SH=1
RUN_INSTALL_PS1=1
SCOPE_NOTE="full"

if [ "$FULL_MODE" -eq 0 ] && [ -n "$DIFF_BASE" ]; then
    changed_files=$(
        {
            git diff --name-only "$DIFF_BASE"...HEAD 2>/dev/null || git diff --name-only "$DIFF_BASE" 2>/dev/null || true
            git diff --name-only 2>/dev/null || true
            git diff --cached --name-only 2>/dev/null || true
            git ls-files --others --exclude-standard 2>/dev/null || true
        } | sort -u
    )
    if [ -n "$changed_files" ]; then
        SCOPE_NOTE="diff-aware($DIFF_BASE)"
        # Check if any non-doc file changed.
        if ! printf '%s\n' "$changed_files" | grep -vqE '^([^/]+\.md$|docs/|changes/)'; then
            RUN_RUST=0
            RUN_INSTALL_SH=0
            RUN_INSTALL_PS1=0
            SCOPE_NOTE="docs-only($DIFF_BASE)"
        else
            if ! printf '%s\n' "$changed_files" | grep -qE '^(install\.sh|scripts/test-install-sh\.sh|scripts/package-profile\.py|scripts/profiles\.json)$'; then
                RUN_INSTALL_SH=0
            fi
            if ! printf '%s\n' "$changed_files" | grep -qE '^(install\.ps1|scripts/test-install-ps1.*\.ps1|scripts/package-profile\.py|scripts/profiles\.json)$'; then
                RUN_INSTALL_PS1=0
            fi
        fi
    fi
fi

# Validate runner mode.
case "$TEST_RUNNER" in
    parallel|cargo-test|nextest) ;;
    *)
        echo "run-gates.sh: unsupported --runner '$TEST_RUNNER' (expected parallel, cargo-test, or nextest)" >&2
        exit 2
        ;;
esac
if [ "$TEST_RUNNER" = "nextest" ] && ! command -v cargo-nextest >/dev/null 2>&1; then
    TEST_RUNNER="parallel"
fi

# Resolve pwsh binary.
PWSH_BIN=""
if command -v pwsh >/dev/null 2>&1; then
    PWSH_BIN=$(command -v pwsh)
elif [ -x "$REPO_ROOT/build/tools/pwsh-7.6.9/pwsh" ]; then
    PWSH_BIN="$REPO_ROOT/build/tools/pwsh-7.6.9/pwsh"
fi

OVERALL_RC=0
GATE_T0=$(date +%s)
{
    echo "head $(git rev-parse HEAD) dirty=$(git status --porcelain | wc -l) start $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "scope=$SCOPE_NOTE runner=$TEST_RUNNER fail_fast=$FAIL_FAST out_dir=$OUT_DIR"
    echo "tmp floor: ${MIN_TMP_GIB} GiB; $(df -h "$TMPDIR" | tail -1)"
    echo "rustc: $(rustc --version)"
} > "$OUT_DIR/summary.txt"
snapshot start

record_step() {
    local name=$1
    local rc=$2
    local secs=$3
    echo "$name exit=$rc seconds=$secs" >> "$OUT_DIR/summary.txt"
    if [ "$rc" -ne 0 ]; then
        OVERALL_RC=1
        if [ "$FAIL_FAST" -eq 1 ]; then
            echo "FAIL-FAST: $name failed (exit=$rc); see $OUT_DIR/$name.log" | tee -a "$OUT_DIR/summary.txt"
            echo "end $(date -u +%Y-%m-%dT%H:%M:%SZ) total_seconds=$(( $(date +%s) - GATE_T0 ))" >> "$OUT_DIR/summary.txt"
            cat "$OUT_DIR/summary.txt"
            exit "$rc"
        fi
    fi
}

# 1. Formatting (fastest check, ~1s).
t0=$(date +%s)
cargo fmt --all -- --check > "$OUT_DIR/fmt.log" 2>&1; rc=$?
record_step fmt "$rc" "$(( $(date +%s) - t0 ))"

# 2. G15 + generator/sync checks (~2-4s).
t0=$(date +%s)
g15_fail=0
g15_check() {
    local name=$1; shift
    { echo "### $name: $*"; "$@"; local rc=$?; echo "### $name exit=$rc"; } >> "$OUT_DIR/g15-and-checks.log" 2>&1
    echo "g15: $name exit=$rc" >> "$OUT_DIR/summary.txt"
    [ "$rc" -ne 0 ] && g15_fail=1
}
g15_check root-editions bash -o pipefail -c 'cargo metadata --no-deps --format-version 1 | python3 -c "import json,sys; eds=sorted({p[\"edition\"] for p in json.load(sys.stdin)[\"packages\"]}); assert eds==[\"2024\"], eds; print(\"root editions 2024 ok\")"'
g15_check wasm-extension-editions bash -o pipefail -c 'cd examples/wasm-extension && cargo metadata --no-deps --format-version 1 | python3 -c "import json,sys; eds=sorted({p[\"edition\"] for p in json.load(sys.stdin)[\"packages\"]}); assert eds==[\"2024\"], eds; print(\"wasm-extension editions 2024 ok\")"'
g15_check msrv bash -c 'grep -q "^rust-version = \"1.95\"" Cargo.toml && echo "rust-version 1.95 ok"'
g15_check no-mod-rs bash -c 'test -z "$(find . -name mod.rs -type f -not -path "./target/*" -not -path "./vendor/*" -not -path "./external/*")" && echo "mod.rs zero hits ok"'
g15_check export-assets python3 scripts/sync-export-html-assets.py --pin 23b38e60d3506a7fefc2b31db65e680f4d7a8350 --check
g15_check benchmark-inputs python3 scripts/v019-benchmark/generate_inputs.py --check
g15_check config-schemas python3 scripts/sync-config-schemas.py --check
record_step g15-and-checks "$g15_fail" "$(( $(date +%s) - t0 ))"

# 3. Upstream pin verification (~1s).
t0=$(date +%s)
bash scripts/verify-upstream.sh > "$OUT_DIR/verify-upstream.log" 2>&1; rc=$?
record_step verify-upstream "$rc" "$(( $(date +%s) - t0 ))"

# 3b. Dependency advisories against Cargo.lock (N-4 of the rc.4 review): a
# release-gate step when cargo-deny is installed (deny.toml holds the
# unmaintained ignore list), reported as skipped otherwise so a machine
# without the tool still runs every other gate. Same fallback location as
# pwsh below.
DENY_BIN=""
if command -v cargo-deny >/dev/null 2>&1; then
    DENY_BIN=$(command -v cargo-deny)
elif [ -x "$REPO_ROOT/build/tools/cargo-tools/bin/cargo-deny" ]; then
    DENY_BIN="$REPO_ROOT/build/tools/cargo-tools/bin/cargo-deny"
fi
if [ -n "$DENY_BIN" ]; then
    t0=$(date +%s)
    # The advisory database is cloned under CARGO_HOME; a shared read-only
    # cargo home (multi-user machines) gets the per-user one for this step
    # only, which also keeps the registry cache of the real CARGO_HOME.
    DENY_ENV=()
    if [ -n "${CARGO_HOME:-}" ] && [ ! -w "$CARGO_HOME" ]; then
        DENY_ENV=(env "CARGO_HOME=$HOME/.cargo")
    fi
    ${DENY_ENV[@]+"${DENY_ENV[@]}"} "$DENY_BIN" --locked check advisories > "$OUT_DIR/advisories.log" 2>&1; rc=$?
    record_step advisories "$rc" "$(( $(date +%s) - t0 ))"
else
    echo "advisories skipped (cargo-deny not installed)" >> "$OUT_DIR/summary.txt"
fi

# 4. Clippy BEFORE tests (catches lints/compile errors without waiting for full test run).
if [ "$RUN_RUST" -eq 1 ]; then
    t0=$(date +%s)
    cargo clippy --workspace --all-targets -- -D warnings > "$OUT_DIR/clippy.log" 2>&1; rc=$?
    record_step clippy "$rc" "$(( $(date +%s) - t0 ))"

    # 5. Workspace tests.
    snapshot workspace-test-before
    t0=$(date +%s)
    RUN_DOCTESTS=0
    if [ "$FULL_MODE" -eq 1 ] || [ -z "$DIFF_BASE" ]; then
        RUN_DOCTESTS=1
    fi
    if [ "$TEST_RUNNER" = "parallel" ]; then
        doc_flag=()
        [ "$RUN_DOCTESTS" -eq 1 ] && doc_flag=(--doc)
        python3 scripts/run-test-binaries-parallel.py "${doc_flag[@]}" > "$OUT_DIR/workspace-test.log" 2>&1; rc=$?
    elif [ "$TEST_RUNNER" = "nextest" ]; then
        # Pre-build workspace cdylibs and binaries with unified workspace features.
        cargo build --workspace --lib --bins > "$OUT_DIR/cdylib-build.log" 2>&1; cdylib_rc=$?
        if [ "$cdylib_rc" -ne 0 ]; then
            rc=$cdylib_rc
            cp "$OUT_DIR/cdylib-build.log" "$OUT_DIR/workspace-test.log"
        else
            cargo nextest run --workspace --no-fail-fast > "$OUT_DIR/workspace-test.log" 2>&1; rc=$?
            if [ "$rc" -eq 0 ] && [ "$RUN_DOCTESTS" -eq 1 ]; then
                cargo test --workspace --doc >> "$OUT_DIR/workspace-test.log" 2>&1; rc=$?
            fi
        fi
    else
        cargo test --workspace --no-fail-fast > "$OUT_DIR/workspace-test.log" 2>&1; rc=$?
    fi
    snapshot workspace-test-after
    record_step workspace-test "$rc" "$(( $(date +%s) - t0 ))"
else
    echo "clippy skipped (docs-only)" >> "$OUT_DIR/summary.txt"
    echo "workspace-test skipped (docs-only)" >> "$OUT_DIR/summary.txt"
fi

# 6. Installers (path-aware unless --full or no --diff-base).
snapshot install-before
if [ "$RUN_INSTALL_SH" -eq 1 ]; then
    t0=$(date +%s)
    sh scripts/test-install-sh.sh > "$OUT_DIR/install-sh.log" 2>&1; rc=$?
    record_step install-sh "$rc" "$(( $(date +%s) - t0 ))"
else
    echo "install-sh skipped (unchanged)" >> "$OUT_DIR/summary.txt"
fi

if [ "$RUN_INSTALL_PS1" -eq 1 ]; then
    t0=$(date +%s)
    if [ -n "$PWSH_BIN" ]; then
        DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 "$PWSH_BIN" -NoProfile -File scripts/test-install-ps1.ps1 > "$OUT_DIR/install-ps1.log" 2>&1; rc=$?
    else
        echo "pwsh not found in PATH or build/tools/pwsh-7.6.9/pwsh" > "$OUT_DIR/install-ps1.log"
        rc=127
    fi
    record_step install-ps1 "$rc" "$(( $(date +%s) - t0 ))"
else
    echo "install-ps1 skipped (unchanged)" >> "$OUT_DIR/summary.txt"
fi

snapshot end
echo "end $(date -u +%Y-%m-%dT%H:%M:%SZ) total_seconds=$(( $(date +%s) - GATE_T0 ))" >> "$OUT_DIR/summary.txt"
cat "$OUT_DIR/summary.txt"
exit "$OVERALL_RC"
