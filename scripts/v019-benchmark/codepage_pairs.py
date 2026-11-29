#!/usr/bin/env python3
"""Same-measurement-path 10x10 code-page pairs (ADR-0049 closeout note, V110-00).

`run` places one binary at a fixed measurement path, replays a memory bundle
N times, then replaces the binary at that same path by rename and replays N
times again. `judge` compares every baseline capture with every candidate
capture (NxN pairs) with `proc_sample.compare`/`check-budget` and reports the
mean, the canonical run-1 pair, the spread and every pair over the budget.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

import proc_sample

ROOT = Path(__file__).resolve().parents[2]
BUDGET_KIB = 2048
HERE = Path(__file__).resolve().parent


def copy_executable(source: Path, staged: Path) -> None:
    """Copy bytes and permission bits (the measurement binary must stay executable)."""
    shutil.copyfile(source, staged)
    shutil.copymode(source, staged)


def sha256_file(path: Path) -> str:
    import hashlib

    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(args: argparse.Namespace) -> dict[str, object]:
    measure = Path(args.measure_dir).resolve()
    measure.mkdir(parents=True, exist_ok=True)
    binary = measure / "rpi-v19-replay"
    lib = measure / "lib"
    lib.mkdir(exist_ok=True)
    identity: dict[str, object] = {}
    for side in ("baseline", "candidate"):
        source_binary = Path(getattr(args, f"{side}_binary")).resolve()
        source_dir = Path(getattr(args, f"{side}_extension_dir")).resolve()
        # Same path for both sides: replace by rename so the measurement path
        # never changes and dev/inode records the generation change.
        staged = measure / f".{side}.rpi-v19-replay"
        copy_executable(source_binary, staged)
        os.replace(staged, binary)
        for name in ("librpi_ext_statusline.so", "librpi_test_native_plugin.so"):
            source = source_dir / name
            if source.is_file():
                staged_lib = lib / f".{side}.{name}"
                copy_executable(source, staged_lib)
                os.replace(staged_lib, lib / name)
        output = Path(args.output_dir).resolve() / side
        command = [
            sys.executable,
            str(HERE / "run_replay.py"),
            "--binary",
            str(binary),
            "--extension-dir",
            str(lib),
            "--bundle",
            str(Path(args.bundle).resolve()),
            "--output-dir",
            str(output),
            "--repeat",
            str(args.repeat),
        ]
        print(f"[{side}] {source_binary} -> {binary}", flush=True)
        completed = subprocess.run(command, cwd=ROOT, check=False, capture_output=True, text=True)
        if completed.returncode != 0:
            raise ValueError(
                f"{side} replay failed ({completed.returncode}): "
                f"{completed.stderr.strip()[-2000:]}"
            )
        report = json.loads((output / "report.json").read_text())
        if report["runs"] != args.repeat:
            raise ValueError(f"{side}: expected {args.repeat} runs, got {report['runs']}")
        identity[side] = {
            "sourceBinary": str(source_binary),
            "sha256": sha256_file(source_binary),
            "report": str(output / "report.json"),
        }
    summary = {
        "schema": "rpi-v110-codepage-pairs-run-v1",
        "measurePath": str(binary),
        "bundle": str(Path(args.bundle).resolve()),
        "repeat": args.repeat,
        "sides": identity,
    }
    (Path(args.output_dir).resolve() / "pairs-run.json").write_text(
        json.dumps(summary, indent=2) + "\n"
    )
    return summary


def captures(side_dir: Path, label: str) -> list[Path]:
    """Per-run main-process summaries for one sample label, in run order."""
    found = []
    for run_dir in sorted(
        (item for item in side_dir.iterdir() if item.is_dir() and item.name.startswith("run-")),
        key=lambda item: int(item.name.split("-")[1]),
    ):
        capture = run_dir / "samples" / label / "capture.json"
        if not capture.is_file():
            raise ValueError(f"missing capture {capture}")
        metadata = json.loads(capture.read_text())
        if not metadata["processes"]:
            raise ValueError(f"no processes in {capture}")
        # The first process is the replay process; children stay separate.
        found.append(Path(metadata["processes"][0]["summary"]))
    return found


def judge(args: argparse.Namespace) -> dict[str, object]:
    baseline = captures(Path(args.baseline_dir).resolve(), args.label)
    candidate = captures(Path(args.candidate_dir).resolve(), args.label)
    pairs = []
    for i, base in enumerate(baseline, 1):
        for j, cand in enumerate(candidate, 1):
            report = proc_sample.compare(base, cand)
            check = report.get("budgetCheck") or proc_sample.check_budget(report)
            pairs.append(
                {
                    "baselineRun": i,
                    "candidateRun": j,
                    "rssFileKib": check["newReadOnlyCodeRssFileKib"],
                    "sharedKib": check["newReadOnlyCodeSharedKib"],
                    "existingSharedKibGrowth": check["existingSharedKibGrowth"],
                    "replacements": sum(1 for delta in report["deltas"] if delta["replacement"]),
                    "overBudget": (
                        check["newReadOnlyCodeRssFileKib"] > BUDGET_KIB
                        or check["newReadOnlyCodeSharedKib"] > BUDGET_KIB
                    ),
                    "budgetError": report.get("budgetError"),
                }
            )
    canonical = next(
        (pair for pair in pairs if pair["baselineRun"] == 1 and pair["candidateRun"] == 1), None
    )
    rss = [pair["rssFileKib"] for pair in pairs]
    shared = [pair["sharedKib"] for pair in pairs]

    def stats(values: list[int]) -> dict[str, float]:
        return {
            "mean": statistics.fmean(values),
            "min": min(values),
            "max": max(values),
            "sd": statistics.pstdev(values) if len(values) > 1 else 0.0,
        }

    result = {
        "schema": "rpi-v110-codepage-pairs-v1",
        "label": args.label,
        "budgetKib": BUDGET_KIB,
        "baseline": str(Path(args.baseline_dir).resolve()),
        "candidate": str(Path(args.candidate_dir).resolve()),
        "pairCount": len(pairs),
        "rssFileKib": stats(rss),
        "sharedKib": stats(shared),
        "canonical": canonical,
        "overBudgetPairs": sum(1 for pair in pairs if pair["overBudget"]),
        "pairs": pairs,
    }
    result["pass"] = bool(
        canonical
        and not canonical["overBudget"]
        and statistics.fmean(rss) <= BUDGET_KIB
        and statistics.fmean(shared) <= BUDGET_KIB
        and all(pair["budgetError"] is None for pair in pairs)
    )
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    runner = sub.add_parser("run", help="run both sides at one measurement path")
    runner.add_argument("--baseline-binary", required=True)
    runner.add_argument("--candidate-binary", required=True)
    runner.add_argument("--baseline-extension-dir", required=True)
    runner.add_argument("--candidate-extension-dir", required=True)
    runner.add_argument("--measure-dir", required=True, help="ext4 dir; the binary lives here")
    runner.add_argument("--bundle", required=True)
    runner.add_argument("--output-dir", required=True)
    runner.add_argument("--repeat", type=int, default=10)
    judge_parser = sub.add_parser("judge", help="NxN pair judgment of two finished sides")
    judge_parser.add_argument("--baseline-dir", required=True, help="run_replay output dir")
    judge_parser.add_argument("--candidate-dir", required=True)
    judge_parser.add_argument("--label", default="startup", help="memory sample label")
    judge_parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "run":
            summary = run(args)
            print(json.dumps(summary, indent=2))
            return 0
        result = judge(args)
        if args.output:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(json.dumps(result, indent=2) + "\n")
        print(
            f"label {result['label']}: {result['pairCount']} pairs; "
            f"RssFile mean {result['rssFileKib']['mean']:.0f} KiB "
            f"(min {result['rssFileKib']['min']}, max {result['rssFileKib']['max']}, "
            f"sd {result['rssFileKib']['sd']:.0f}); "
            f"SHR mean {result['sharedKib']['mean']:.0f} KiB (max {result['sharedKib']['max']}); "
            f"canonical run-1 pair RssFile {result['canonical']['rssFileKib']} KiB / "
            f"SHR {result['canonical']['sharedKib']} KiB; "
            f"over budget {result['overBudgetPairs']}/{result['pairCount']}; "
            f"budget 2048 KiB -> {'PASS' if result['pass'] else 'FAIL'}"
        )
        return 0 if result["pass"] else 1
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
