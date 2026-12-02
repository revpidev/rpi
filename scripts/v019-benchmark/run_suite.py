#!/usr/bin/env python3
"""Run every V19-00 formal replay scenario sequentially and index the evidence.

V110-00 adds the slope and R1.2 count judgments (`--slope`,
`----count-invariants`) and the R1.3 relative table (`--baseline-suite`) on
top of a finished run; pass `--suite-report` to judge an existing suite
report without running anything.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import subprocess
import sys
import time
from pathlib import Path

import judge

ROOT = Path(__file__).resolve().parents[2]
BUNDLES = ROOT / "fixtures" / "v019-benchmark" / "bundles"


def hash_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def command_output(command: list[str]) -> str:
    return subprocess.run(command, check=False, capture_output=True, text=True).stdout.strip()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument(
        "--suite", choices=("cpu", "memory", "backpressure"), default="cpu"
    )
    parser.add_argument("--arena")
    parser.add_argument("--only", help="comma-separated scenario names for development")
    parser.add_argument("--include-smoke", action="store_true")
    parser.add_argument("--source-commit")
    parser.add_argument("--overlay-sha256")
    parser.add_argument("--cargo-lock", type=Path)
    parser.add_argument(
        "--extension-dir",
        type=Path,
        default=run_replay_extension_dir(),
        help="release directory of the native extension binaries that "
        "belong to --binary (default: this checkout's target/release)",
    )
    parser.add_argument("--slope", action="store_true", help="judge the R1.3.2 slope gate")
    parser.add_argument(
        "--count-invariants", action="store_true", help="judge the R1.2 count invariants"
    )
    parser.add_argument("--baseline-suite", type=Path, help="R1.3 relative table vs this suite")
    parser.add_argument(
        "--long-arguments-final",
        action="store_true",
        help="apply the R1.3.4 long-arguments target instead of the transitional bound",
    )
    parser.add_argument(
        "--sse",
        action="store_true",
        help="round-trip provider events through the production SSE decoder "
        "(RPI_V19_REPLAY_SSE) so frames carry sse_buffer_copies; a count "
        "run whose CPU numbers never count towards the gate",
    )
    parser.add_argument(
        "--suite-report",
        type=Path,
        help="judge this existing suite report instead of running the suite",
    )
    parser.add_argument(
        "--expect-slope",
        type=float,
        nargs=2,
        metavar=("MIN", "MAX"),
        help="self-check: the gated slope must lie within [MIN, MAX] µs/line",
    )
    args = parser.parse_args()

    if args.suite_report is not None:
        return judge_only(args)
    if args.binary is None or args.output_dir is None:
        parser.error("--binary and --output-dir are required unless --suite-report is given")
    if args.source_commit is None or args.overlay_sha256 is None:
        parser.error("--source-commit and --overlay-sha256 are required for a run")
    if args.suite != "cpu" and (args.slope or args.count_invariants):
        parser.error("--slope/--count-invariants judge the fixed-cadence cpu suite")

    subprocess.run(
        [sys.executable, str(ROOT / "scripts/v019-benchmark/generate_inputs.py"), "--check"],
        cwd=ROOT,
        check=True,
    )
    manifest = json.loads((BUNDLES / "manifest.json").read_text())
    selected = set(args.only.split(",")) if args.only else None
    names = [
        name
        for name in sorted(manifest["bundles"])
        if manifest["bundles"][name].get("suite", "cpu")
        in ({"cpu"} if args.suite == "backpressure" else {args.suite})
        and (
            args.suite == "memory"
            or args.include_smoke
            or name != "smoke-text-regular.json"
        )
        and (selected is None or name.removesuffix(".json") in selected)
    ]
    if not names or (selected is not None and len(names) != len(selected)):
        raise ValueError("unknown or empty scenario selection")

    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    binary = args.binary.resolve()
    reports = []
    started = time.monotonic()
    for name in names:
        scenario = name.removesuffix(".json")
        log = output / f"{scenario}.runner.log"
        command = [
            sys.executable,
            str(ROOT / "scripts/v019-benchmark/run_replay.py"),
            "--binary",
            str(binary),
            "--bundle",
            str(BUNDLES / name),
            "--output-dir",
            str(output / scenario),
            "--repeat",
            str(args.repeat),
        ]
        if args.suite == "backpressure":
            # The backpressure report is a separate measurement: the driver's
            # tick-driven schedule with adaptive 60/30/20 fps tiers enabled.
            command.extend(["--render-mode", "throttled"])
        if args.sse:
            command.extend(["--transport", "sse"])
        if args.arena is not None:
            command.extend(["--arena", args.arena])
        command.extend(["--extension-dir", str(args.extension_dir.resolve())])
        with log.open("w") as log_file:
            subprocess.run(
                command,
                cwd=ROOT,
                stdout=log_file,
                stderr=subprocess.STDOUT,
                check=True,
            )
        report_path = output / scenario / "report.json"
        report = json.loads(report_path.read_text())
        entry = {
            "scenario": scenario,
            "inputSha256": report["inputSha256"],
            "report": str(report_path),
            "frameLogs": report["frameLogs"],
            "processCpuSecondsMedian": report["processCpuSecondsMedian"],
            "processCpuWallRatioMedian": report["processCpuWallRatioMedian"],
            "cpuPerRenderedFrameSecondsMedian": report["cpuPerRenderedFrameSecondsMedian"],
            "cpuPerInputDeltaSecondsMedian": report["cpuPerInputDeltaSecondsMedian"],
            "pureComputeP95Ns": report["pureComputeP95Ns"],
            "frameIntervalP95NsMedian": report["frameIntervalP95NsMedian"],
            "inputFirstVisibleP95NsMedian": report["inputFirstVisibleP95NsMedian"],
            "transport": report.get("transport", "direct"),
        }
        if args.suite == "backpressure":
            entry["backpressurePerRun"] = report["backpressurePerRun"]
            entry["finalScreenSha256"] = report["finalScreenSha256"]
        if args.suite == "memory":
            samples = []
            for run_summary_path in report["runSummaries"]:
                run_summary = json.loads(Path(run_summary_path).read_text())
                for capture_path in run_summary.get("memoryCaptures", []):
                    capture = json.loads(Path(capture_path).read_text())
                    processes = []
                    for process in capture["processes"]:
                        process_summary_path = Path(process["summary"])
                        process_summary = json.loads(process_summary_path.read_text())
                        processes.append(
                            {
                                "pid": process["pid"],
                                "top": process_summary["top"],
                                "status": process_summary["status"],
                                "smapsRollup": process_summary["smapsRollup"],
                                "summary": str(process_summary_path),
                            }
                        )
                    samples.append(
                        {
                            "runSummary": run_summary_path,
                            "capture": capture_path,
                            "label": capture["label"],
                            "processes": processes,
                        }
                    )
            entry["memorySamples"] = samples
        reports.append(entry)

    cpu_model = ""
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.is_file():
        for line in cpuinfo.read_text().splitlines():
            if line.startswith("model name"):
                cpu_model = line.split(":", 1)[1].strip()
                break
    suite = {
        "schema": "rpi-v19-benchmark-suite-v1",
        "suite": args.suite,
        "arena": args.arena,
        "sourceCommit": args.source_commit,
        "overlaySha256": args.overlay_sha256,
        "binary": str(binary),
        "binarySha256": hash_file(binary),
        "extensionDir": str(args.extension_dir.resolve()),
        "extensionBinaries": extension_identity(reports),
        "cargoLock": str((args.cargo_lock or ROOT / "Cargo.lock").resolve()),
        "cargoLockSha256": hash_file(args.cargo_lock or ROOT / "Cargo.lock"),
        "buildProfile": "release",
        # V110-08: `sse` suites round-trip provider events through the SSE
        # decoder (count runs); their CPU numbers never count towards the
        # gate.
        "transport": "sse" if args.sse else "direct",
        # The CPU gate runs at a fixed cadence with adaptive backpressure
        # disabled; the backpressure suite is the separate throttled report.
        "fixedCadence": args.suite != "backpressure",
        "adaptiveBackpressure": (
            "enabled-throttled" if args.suite == "backpressure" else "disabled-by-test-switch"
        ),
        "runsPerScenario": args.repeat,
        "scenarioCount": len(reports),
        "wallSeconds": time.monotonic() - started,
        "hardware": {
            "hostname": platform.node(),
            "os": platform.platform(),
            "kernel": platform.release(),
            "architecture": platform.machine(),
            "libc": " ".join(platform.libc_ver()),
            "cpuModel": cpu_model,
            "logicalCpus": os.cpu_count(),
        },
        "rust": {
            "rustc": command_output(["rustc", "--version"]),
            "cargo": command_output(["cargo", "--version"]),
        },
        "reports": reports,
        "note": "Baseline facts only; no v0.1.9 target is claimed. Memory-suite timings include sampling pauses and are not CPU-gate measurements. Backpressure-suite frame boundaries depend on wall-clock frame costs and never count towards the fixed-cadence CPU gate.",
    }
    suite_path = output / "suite-report.json"
    suite_path.write_text(json.dumps(suite, indent=2) + "\n")
    print(f"ok: {len(reports)} scenarios x {args.repeat} runs; report: {suite_path}")
    if args.slope or args.count_invariants or args.baseline_suite:
        return judge_only(args, suite_path)
    return 0


def run_replay_extension_dir() -> Path:
    # Kept as a function so the default resolves after run_replay is importable.
    import run_replay

    return run_replay.DEFAULT_EXTENSION_DIR


def extension_identity(reports: list[dict[str, object]]) -> dict[str, str]:
    """SHA-256 of every native extension binary the suite copied (first run)."""
    identity: dict[str, str] = {}
    for entry in reports:
        for summary_path in json.loads(Path(entry["report"]).read_text())["runSummaries"]:
            for name, digest in json.loads(Path(summary_path).read_text()).get(
                "extensionBinaries", {}
            ).items():
                if identity.setdefault(name, digest) != digest:
                    raise ValueError(f"extension binary {name} changed during the suite")
    return identity


def _fmt_slope(value: float | None) -> str:
    return "-" if value is None else f"{value:.2f}"


def judge_only(args: argparse.Namespace, suite_path: Path | None = None) -> int:
    suite_path = suite_path or args.suite_report
    try:
        judgment = judge.judge_suite(suite_path)
        if judgment.get("transport") == "sse" and (args.slope or args.baseline_suite):
            # An `--sse` suite round-trips provider events through the SSE
            # decoder: its CPU numbers are harness cost, never gate numbers,
            # so the slope gate and the R1.3 table refuse it (count-only).
            raise judge.JudgeError(
                "an --sse suite is a count run: judge it with --count-invariants only"
            )
        if args.slope and not judgment["slopeGate"]["applicable"]:
            # Fail closed rather than reporting a vacuous pass: the gated
            # scenario must be part of the judged suite.
            raise judge.JudgeError(
                f"slope gate scenario {judge.SLOPE_SCENARIO} is not in the suite"
            )
        result = {
            "slope": judgment["slopeGate"]["pass"] if args.slope else True,
            "counts": judgment["countsPass"] if args.count_invariants else True,
        }
        output = [judge.render_judgment(judgment)]
        payload = {"judgment": judgment}
        if args.baseline_suite:
            comparison = judge.compare_suites(
                args.baseline_suite,
                suite_path,
                long_arguments_final=args.long_arguments_final,
            )
            result["r13"] = comparison["pass"]
            output += ["", judge.render_comparison(comparison)]
            payload["comparison"] = comparison
        if args.expect_slope:
            # The v0.1.9 self-check is the Rust main scenario only; the gated
            # 100 tps scenario is printed for information because its per-frame
            # estimate is noisy by nature (see README).
            checked = [row for row in judgment["rows"] if row["selfCheck"]]
            if not checked:
                raise judge.JudgeError(
                    f"--expect-slope requires {judge.SELF_CHECK_SCENARIO} in the suite"
                )
            low, high = args.expect_slope
            slope = checked[0]["slopeMicrosecondsPerLine"]
            result["expectSlope"] = slope is not None and low <= slope <= high
            output.append(
                f"self-check: {checked[0]['scenario']} slope {_fmt_slope(slope)} µs/line "
                f"within [{low}, {high}]: {'PASS' if result['expectSlope'] else 'FAIL'}"
            )
            for row in judgment["rows"]:
                if row["slopeGate"]:
                    output.append(
                        f"info: gated {row['scenario']} slope {_fmt_slope(row['slopeMicrosecondsPerLine'])} "
                        f"µs/line (±{_fmt_slope(row['slopeStandardErrorMicroseconds'])}, "
                        f"r² {row['r2']:.3f})"
                    )
        output_path = suite_path.parent / "judgment.json"
        if args.output_dir is not None:
            output_path = args.output_dir / "judgment.json"
            output_path.parent.mkdir(parents=True, exist_ok=True)
        # Strict JSON: NaN/inf are normalized to null by judge.json_safe and
        # json.dumps refuses them outright (allow_nan=False).
        output_path.write_text(
            json.dumps(judge.json_safe(payload), indent=2, ensure_ascii=False, allow_nan=False) + "\n"
        )
        output.append(f"judgment: {output_path}")
    except (judge.JudgeError, KeyError, OSError, ValueError, json.JSONDecodeError) as error:
        print(f"judgment error: {error}", file=sys.stderr)
        return 2
    print("\n".join(output))
    return 0 if all(result.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
