#!/usr/bin/env python3
"""Compile once and execute workspace Cargo test binaries in parallel.

Why this exists:
  - `cargo test --workspace` executes test binaries strictly serially, leaving
    15/16 cores idle during long single-test integration suites.
  - `cargo-nextest` spawns one OS process per individual test (~10k spawns of
    100-250 MiB binaries), paying heavy execve/mmap overhead on thousands of
    sub-millisecond unit tests.
  - This runner builds all workspace test binaries once (with unified workspace
    features), then executes the ~40 compiled test binaries concurrently in a
    bounded worker pool while preserving each crate's cwd, CARGO_MANIFEST_DIR,
    CARGO_BIN_EXE_* env vars, and standard `test result:` output format.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import subprocess
import sys
import time
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path


@dataclass
class TestBinary:
    package_name: str
    manifest_dir: Path
    target_name: str
    target_kind: list[str]
    src_path: Path
    executable: Path


def build_and_discover(repo_root: Path) -> tuple[list[TestBinary], dict[str, dict[str, str]], float]:
    t0 = time.monotonic()

    # Pre-build workspace cdylibs and binaries with the exact same `--workspace`
    # feature unification so E2E tests find target/debug/rpi and lib*.so
    # without triggering a second feature-hash rebuild.
    pre = subprocess.run(
        ["cargo", "build", "--workspace", "--lib", "--bins"],
        cwd=repo_root,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    if pre.returncode != 0:
        sys.stdout.write(pre.stdout)
        sys.exit(pre.returncode)

    proc = subprocess.run(
        ["cargo", "test", "--workspace", "--no-run", "--message-format=json"],
        cwd=repo_root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if proc.returncode != 0:
        sys.stderr.write(proc.stderr)
        sys.stdout.write(proc.stdout)
        sys.exit(proc.returncode)

    # Also collect compiled binary executables per package for CARGO_BIN_EXE_*.
    bin_proc = subprocess.run(
        ["cargo", "build", "--workspace", "--bins", "--message-format=json"],
        cwd=repo_root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if bin_proc.returncode != 0:
        sys.stderr.write(bin_proc.stderr)
        sys.stdout.write(bin_proc.stdout)
        sys.exit(bin_proc.returncode)
    pkg_bins: dict[str, dict[str, str]] = defaultdict(dict)
    for line in bin_proc.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        exe = msg.get("executable")
        if not exe:
            continue
        target = msg.get("target", {})
        if "bin" in target.get("kind", []) and not msg.get("profile", {}).get("test", False):
            pkg_id = msg.get("package_id", "")
            bin_name = target.get("name", "")
            if pkg_id and bin_name:
                pkg_bins[pkg_id][bin_name] = exe

    binaries: list[TestBinary] = []
    pkg_id_for_exe: dict[Path, str] = {}
    for line in proc.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        exe = msg.get("executable")
        if not exe or not msg.get("profile", {}).get("test", False):
            continue
        manifest_path = Path(msg["manifest_path"])
        target = msg["target"]
        pkg_name = manifest_path.parent.name
        tb = TestBinary(
            package_name=pkg_name,
            manifest_dir=manifest_path.parent,
            target_name=target["name"],
            target_kind=target.get("kind", []),
            src_path=Path(target["src_path"]),
            executable=Path(exe),
        )
        binaries.append(tb)
        pkg_id_for_exe[tb.executable] = msg.get("package_id", "")

    # Map manifest_dir -> bin map for quick lookup.
    dir_bins: dict[str, dict[str, str]] = {}
    for tb in binaries:
        pid = pkg_id_for_exe.get(tb.executable, "")
        if pid in pkg_bins:
            dir_bins[str(tb.manifest_dir)] = pkg_bins[pid]

    # Sort heavier binaries first (largest file / unit libs / known e2e suites)
    # for optimal LPT scheduling across the worker pool.
    def priority(tb: TestBinary) -> tuple[int, int]:
        is_heavy = 0 if tb.target_name in {"rpi", "rpi_tui", "rpi_durable", "integration", "e2e_env"} else 1
        try:
            size = -tb.executable.stat().st_size
        except OSError:
            size = 0
        return (is_heavy, size)

    binaries.sort(key=priority)
    return binaries, dir_bins, time.monotonic() - t0


def run_one(
    tb: TestBinary,
    repo_root: Path,
    bin_map: dict[str, str],
    threads_per_bin: int,
    base_env: dict[str, str],
) -> tuple[TestBinary, int, float, str]:
    env = base_env.copy()
    env["CARGO_MANIFEST_DIR"] = str(tb.manifest_dir)
    env["CARGO_PKG_NAME"] = tb.package_name
    for bname, bexe in bin_map.items():
        env[f"CARGO_BIN_EXE_{bname}"] = bexe
        env[f"CARGO_BIN_EXE_{bname.replace('-', '_')}"] = bexe

    cmd = [str(tb.executable), f"--test-threads={threads_per_bin}"]
    t0 = time.monotonic()
    res = subprocess.run(
        cmd,
        cwd=tb.manifest_dir,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    elapsed = time.monotonic() - t0
    try:
        rel_src = tb.src_path.relative_to(tb.manifest_dir)
    except ValueError:
        rel_src = tb.src_path
    try:
        rel_exe = tb.executable.relative_to(repo_root)
    except ValueError:
        rel_exe = tb.executable
    kind_label = "unittests" if ("lib" in tb.target_kind or "bin" in tb.target_kind) else "tests"
    header = f"     Running {kind_label} {rel_src} ({rel_exe}) [{elapsed:.2f}s]\n"
    return tb, res.returncode, elapsed, header + res.stdout


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    cpus = os.cpu_count() or 4
    default_jobs = max(2, min(6, cpus // 3))
    default_threads = max(2, cpus // default_jobs)
    parser.add_argument("-j", "--jobs", type=int, default=default_jobs, help=f"Concurrent test binaries (default: {default_jobs})")
    parser.add_argument("--test-threads", type=int, default=default_threads, help=f"Threads per test binary (default: {default_threads})")
    parser.add_argument("--doc", action="store_true", help="Also run `cargo test --workspace --doc`")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    binaries, dir_bins, build_secs = build_and_discover(repo_root)
    print(f"Compiled {len(binaries)} test binaries in {build_secs:.2f}s (running with jobs={args.jobs}, test-threads={args.test_threads})", flush=True)

    base_env = os.environ.copy()
    for var in ("RPI_NO_GLOBAL_CONTEXT", "RPI_SUBAGENT_CHILD", "AI_AGENT"):
        base_env.pop(var, None)
    base_env.setdefault("CARGO_TARGET_DIR", str(repo_root / "target"))

    run_t0 = time.monotonic()
    results: list[tuple[TestBinary, int, float, str]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futs = [
            pool.submit(
                run_one,
                tb,
                repo_root,
                dir_bins.get(str(tb.manifest_dir), {}),
                args.test_threads,
                base_env,
            )
            for tb in binaries
        ]
        for fut in concurrent.futures.as_completed(futs):
            tb, rc, elapsed, out = fut.result()
            results.append((tb, rc, elapsed, out))
            sys.stdout.write(out)
            if not out.endswith("\n"):
                sys.stdout.write("\n")
            sys.stdout.flush()

    doc_rc = 0
    doc_out = ""
    if args.doc:
        doc = subprocess.run(
            ["cargo", "test", "--workspace", "--doc"],
            cwd=repo_root,
            env=base_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        doc_rc = doc.returncode
        doc_out = doc.stdout
        sys.stdout.write(doc_out)
        sys.stdout.flush()

    run_secs = time.monotonic() - run_t0

    # Aggregate standard `test result:` lines across all outputs (binaries + doctests).
    all_out = "".join(r[3] for r in results) + doc_out
    suites = passed = failed = ignored = 0
    for m in re.finditer(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored;", all_out):
        suites += 1
        passed += int(m.group(1))
        failed += int(m.group(2))
        ignored += int(m.group(3))

    failed_bins = [r[0] for r in results if r[1] != 0]
    print(
        f"\nSUMMARY: {suites} suites ({len(results)} test binaries) | {passed} passed; {failed} failed; {ignored} ignored | "
        f"build={build_secs:.1f}s exec={run_secs:.1f}s total={build_secs + run_secs:.1f}s",
        flush=True,
    )
    if failed_bins or doc_rc != 0:
        if failed_bins:
            print("FAILED BINARIES:", ", ".join(f"{b.package_name}::{b.target_name}" for b in failed_bins), flush=True)
        if doc_rc != 0:
            print(f"FAILED DOCTESTS (exit={doc_rc})", flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
