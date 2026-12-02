"""Slope and R1.2 counter judgments for V110-00 replay suites.

`run_suite.py --suite-report <suite-report.json>` is the entry point. The
judgment reads a `suite-report.json` written by `run_suite.py`, derives the
active code block line count of every replay frame from the bundle itself
(the v0.1.9 binary has no probe field for it), and prints PASS/FAIL tables for
the R1.3.2 slope gate and the R1.2 count invariants. Missing or `null` probe
fields are reported as such, never scored as zero, and nothing is dropped or
re-weighted. Input hashes, build profile and binary identity are verified
first; a mismatch fails closed.
"""

from __future__ import annotations

import hashlib
import json
import math
import statistics
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
BUNDLES = ROOT / "fixtures" / "v019-benchmark" / "bundles"
SLOPE_SCENARIO = "code-fullscreen-new-100tps"
# The v0.1.9 self-check scenario (Rust main scenario, 00-research §4.2:
# about 70 µs per active-block line).
SELF_CHECK_SCENARIO = "code-fullscreen-1mib-main"
SLOPE_LIMIT_NS_PER_LINE = 2_000
LAST_FIRST_P95_LIMIT = 2.0
MATERIALIZED_BYTES_CONSTANT = 4096
PROBE_FIELDS = (
    "active_block_lines",
    "parse_line_calls",
    "highlight_fallbacks",
    "rewrapped_lines",
    "materialized_line_bytes",
)
# Per-frame counters outside the five-key schema, each judged on every frame
# that carries a value against a constant budget (V110-07 / V110-08).
PER_FRAME_FIELDS = ("sync_traversals", "sse_buffer_copies")
# V110-07 (R4.3.1 / R1.2): children the transcript height indexes examine on
# one frame must stay bounded by the children that changed plus the per-frame
# floor (nested documents and untrusted blocks), never by the transcript. The
# suite's transcripts hold at most a dozen direct children and three nested
# documents, so a frame that examined more than this budget re-walked the
# child list; the unit tests (`container_sequence::tests`) and the #9549
# alt-screen anchor pin the zero on an unchanged frame.
SYNC_TRAVERSAL_BUDGET = 16
# V110-08 (R4.4.1 / R1.2): moves of the SSE decoder's remaining buffer noted
# before a frame. The fixed-cadence suite feeds exactly one SSE chunk per
# provider event frame (`--sse`), and the cursor decoder moves the tail at
# most once per chunk (twice only when a chunk both completes a CRLF and
# consumes lines), so a frame above 1 means a rescan per line; the unit tests
# (`api::sse::linear_read_tests`) pin the bound for every chunking.
SSE_BUFFER_COPIES_BUDGET = 1
PER_FRAME_BUDGETS = {
    "sync_traversals": SYNC_TRAVERSAL_BUDGET,
    "sse_buffer_copies": SSE_BUFFER_COPIES_BUDGET,
}
# Rendered labels for a probe field that the running build does not report.
# A `null` value (field defined, not yet instrumented) and an absent key are
# both reported as missing, never scored as a measured zero.
MISSING = "字段缺失（v0.1.9 基线 / 该任务未落地）"
# A per-frame counter that the suite never produced: the build does not
# report it, or (for `sse_buffer_copies`) the suite ran without `--sse`.
NOT_IN_SUITE = "本套件无该字段（非 --sse 套件 / 该构建未上报）"

# R1.3 relative thresholds: candidate/baseline ratio of the process CPU median
# and the pooled pure-compute p95. Unlisted scenarios fall back to the generic
# 10% regression bound (R1.3.5).
R1_3_THRESHOLDS: dict[str, float] = {
    "code-fullscreen-1mib-main": 0.30,
    "code-fullscreen-1mib-100tps": 0.30,
    "code-fullscreen-new-100tps": 0.30,
    "code-fullscreen-lang-typescript-240": 0.25,
    "code-fullscreen-lang-python-240": 0.25,
    "long-arguments-fullscreen": 0.60,
    "long-arguments-fullscreen-100tps": 0.60,
    "mermaid-off-fullscreen": 1.00,
    "mermaid-streaming-fullscreen": 0.90,
    "code-fullscreen-history-scroll": 0.80,
    "code-fullscreen-resize": 0.80,
}
R1_3_DEFAULT = 1.10
R1_3_TRANSITIONAL = {"long-arguments-fullscreen", "long-arguments-fullscreen-100tps"}
R1_3_TRANSITIONAL_LIMIT = 1.00
INPUT_VISIBLE_LIMIT = 1.10


class JudgeError(Exception):
    """A precondition failed; the judgment refuses to score the suite."""


# ---------------------------------------------------------------------------
# Bundle-side derivation of the active code block (00-research §4.2 口径).


def _split_fences(text: str) -> tuple[int, int, str, bool, int, int]:
    """State of the last fenced code block of `text`.

    Returns (block_id, complete_lines, info_string, block_open,
    complete_line_bytes, open_line_bytes). Lines are complete only when they
    end with a newline; the open line of a streaming block is not counted.
    """
    block_id = -1
    in_block = False
    info = ""
    complete = 0
    complete_bytes = 0
    body = text.split("\n")
    for line in body[:-1]:
        stripped = line.lstrip()
        if stripped.startswith("```"):
            if not in_block:
                block_id += 1
                in_block = True
                info = stripped[3:].strip()
                complete = 0
                complete_bytes = 0
            else:
                in_block = False
        elif in_block:
            complete += 1
            complete_bytes += len(line.encode("utf-8")) + 1
    open_line = body[-1]
    if not in_block and open_line.lstrip().startswith("```"):
        # A fence opener needs no trailing newline (CommonMark): the still
        # streaming last line already opens a block with a partial info string.
        block_id += 1
        in_block = True
        info = open_line.lstrip()[3:].strip()
        complete = 0
        complete_bytes = 0
    open_line_bytes = len(open_line.encode("utf-8")) if in_block else 0
    return block_id, complete, info, in_block, complete_bytes, open_line_bytes


def derive_active_block(bundle: dict[str, Any]) -> list[dict[str, Any]]:
    """Active block state after each replay event, aligned with `events`.

    Frame `sequence` of the fixed-cadence replay maps to events as
    `event index = sequence - 2` (frame 1 is the initial render and the last
    regular-mode frame is the harness shutdown re-render).
    """
    text = ""
    states: list[dict[str, Any]] = []
    for event in bundle["events"]:
        kind = event.get("kind")
        if kind == "message_start":
            text = ""
        elif kind == "text_delta":
            text += str(event.get("text", ""))
        block_id, complete, info, is_open, complete_bytes, open_bytes = _split_fences(text)
        states.append(
            {
                "blockId": block_id,
                "lines": complete,
                "info": info,
                "open": is_open,
                "lineBytes": complete_bytes,
                "openLineBytes": open_bytes,
                "streaming": kind not in ("message_end", "agent_settled"),
            }
        )
    return states


def load_frames(path: Path) -> list[dict[str, Any]]:
    frames = []
    for line in path.read_text().splitlines():
        if not line.startswith("{"):
            continue
        event = json.loads(line)
        if event.get("type") == "frame":
            frames.append(event)
    return frames


def streaming_frames(
    frames: list[dict[str, Any]], states: list[dict[str, Any]], mode: str
) -> list[dict[str, Any]]:
    """Frames that render exactly one replay event, with their derived block state.

    The initial frame (sequence 1) and the trailing regular-mode shutdown
    frame are excluded (design §2.1 流式帧口径). A frame/event count mismatch
    fails closed instead of guessing an alignment.
    """
    event_frames = [frame for frame in frames if frame["sequence"] >= 2]
    trailing = 0
    if event_frames and event_frames[-1]["mode"] != mode:
        trailing = 1
    event_frames = event_frames[: len(event_frames) - trailing] if trailing else event_frames
    if len(event_frames) != len(states):
        raise JudgeError(
            f"frame/event mismatch: {len(event_frames)} event frames vs {len(states)} events"
        )
    aligned = []
    for frame, state in zip(event_frames, states, strict=True):
        if frame["sequence"] != len(aligned) + 2:
            raise JudgeError(f"non-contiguous frame sequence at {frame['sequence']}")
        item = dict(frame)
        item["derived"] = state
        aligned.append(item)
    return aligned


# ---------------------------------------------------------------------------
# Statistics.


def p95(values: list[float]) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    return float(ordered[max(0, (len(ordered) * 95 + 99) // 100 - 1)])


def linear_regression(xs: list[float], ys: list[float]) -> dict[str, float | int]:
    """Ordinary least squares of y on x; every sample is kept."""
    if len(xs) < 2 or len(set(xs)) < 2:
        return {
            "n": len(xs),
            "slope": float("nan"),
            "intercept": float("nan"),
            "r2": float("nan"),
            "slopeStandardError": float("nan"),
            "residualSigma": float("nan"),
        }
    mean_x = statistics.fmean(xs)
    mean_y = statistics.fmean(ys)
    sxx = sum((x - mean_x) ** 2 for x in xs)
    sxy = sum((x - mean_x) * (y - mean_y) for x, y in zip(xs, ys, strict=True))
    syy = sum((y - mean_y) ** 2 for y in ys)
    slope = sxy / sxx
    intercept = mean_y - slope * mean_x
    r2 = (sxy * sxy) / (sxx * syy) if syy else float("nan")
    residuals = sum((y - (intercept + slope * x)) ** 2 for x, y in zip(xs, ys, strict=True))
    # Standard error of the slope: residual variance over the x spread. It
    # quantifies how noisy the per-frame estimate is (v0.1.9 has large
    # within-line-count variance on token-sized streams).
    variance = residuals / (len(xs) - 2)
    standard_error = math.sqrt(variance / sxx) if sxx else float("nan")
    return {
        "n": len(xs),
        "slope": slope,
        "intercept": intercept,
        "r2": r2,
        "slopeStandardError": standard_error,
        "residualSigma": math.sqrt(variance),
    }


def slope_judgment(frames: list[dict[str, Any]]) -> dict[str, Any]:
    """R1.3.2: per-frame layout_ns regressed on active block lines."""
    xs = [float(frame["derived"]["lines"]) for frame in frames]
    ys = [float(frame["layout_ns"]) for frame in frames]
    regression = linear_regression(xs, ys)
    first = p95(ys[:20])
    last = p95(ys[-20:])
    ratio = (last / first) if first and last is not None else None
    return {
        "frames": len(frames),
        "maxLines": max(xs) if xs else 0,
        "slopeNsPerLine": regression["slope"],
        "slopeMicrosecondsPerLine": regression["slope"] / 1000,
        "slopeStandardErrorMicroseconds": regression["slopeStandardError"] / 1000,
        "residualSigmaNs": regression["residualSigma"],
        "interceptNs": regression["intercept"],
        "r2": regression["r2"],
        "first20LayoutP95Ns": first,
        "last20LayoutP95Ns": last,
        "lastFirstP95Ratio": ratio,
        "first20LayoutMeanNs": statistics.fmean(ys[:20]) if ys[:20] else None,
        "last20LayoutMeanNs": statistics.fmean(ys[-20:]) if ys[-20:] else None,
        "layoutMeanNs": statistics.fmean(ys) if ys else None,
    }


def _probe(frame: dict[str, Any], field: str) -> tuple[str, float | None]:
    """Status of a probe field: `value`, `null` or `missing`."""
    if field not in frame:
        return "missing", None
    value = frame[field]
    if value is None:
        return "null", None
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        raise JudgeError(f"invalid {field} value {value!r} at frame {frame['sequence']}")
    return "value", float(value)


def count_invariants(frames: list[dict[str, Any]]) -> dict[str, Any]:
    """R1.2 count invariants over the streaming frames of one run.

    Append-path frames are event frames whose active block is the same block
    as in the previous event frame and whose info string did not change; the
    first frame of a new block (and any info-string change) is a listed
    non-append frame, reported separately rather than folded into the count.
    """
    result: dict[str, Any] = {
        "fields": {field: "missing" for field in PROBE_FIELDS},
        "perFrame": {field: "missing" for field in PER_FRAME_FIELDS},
        "appendFrames": 0,
        "nonAppendFrames": [],
        "violations": [],
        "observations": [],
        "totals": {},
        "maxPerFrame": {},
        "probeDerivationMismatch": 0,
        "syncTraversal": {"max": None, "budget": SYNC_TRAVERSAL_BUDGET, "frames": 0},
        "sseBufferCopies": {"max": None, "budget": SSE_BUFFER_COPIES_BUDGET, "frames": 0},
    }
    any_value = {field: False for field in (*PROBE_FIELDS, *PER_FRAME_FIELDS)}
    any_null = {field: False for field in (*PROBE_FIELDS, *PER_FRAME_FIELDS)}
    previous: dict[str, Any] | None = None
    for frame in frames:
        derived = frame["derived"]
        # V110-07 / V110-08: the per-frame counters are judged on every frame
        # with a value (streaming or not), against a constant budget.
        for field, summary in (
            ("sync_traversals", result["syncTraversal"]),
            ("sse_buffer_copies", result["sseBufferCopies"]),
        ):
            status, value = _probe(frame, field)
            if status == "value":
                summary["frames"] += 1
                summary["max"] = int(value) if summary["max"] is None else max(summary["max"], int(value))
                if int(value) > PER_FRAME_BUDGETS[field]:
                    result["violations"].append(
                        {
                            "sequence": frame["sequence"],
                            "field": field,
                            "value": int(value),
                            "limit": PER_FRAME_BUDGETS[field],
                        }
                    )
        if derived["lines"] > 0 and not derived["streaming"]:
            # The message is complete: the block is no longer the active block.
            previous = derived
            continue
        values: dict[str, float | None] = {}
        for field in (*PROBE_FIELDS, *PER_FRAME_FIELDS):
            status, value = _probe(frame, field)
            values[field] = value
            if status == "value":
                any_value[field] = True
                result["maxPerFrame"][field] = max(
                    result["maxPerFrame"].get(field, 0), int(value)
                )
                result["totals"][field] = result["totals"].get(field, 0) + int(value)
            elif status == "null":
                any_null[field] = True
        append = (
            previous is not None
            and derived["blockId"] >= 0
            and derived["blockId"] == previous["blockId"]
            and derived["info"] == previous["info"]
            and derived["lines"] >= previous["lines"]
        )
        if not append:
            if derived["open"] or derived["lines"] > 0:
                result["nonAppendFrames"].append(
                    {
                        "sequence": frame["sequence"],
                        "blockId": derived["blockId"],
                        "info": derived["info"],
                        "lines": derived["lines"],
                        **{field: values[field] for field in PROBE_FIELDS},
                    }
                )
            previous = derived
            continue
        result["appendFrames"] += 1
        new_lines = derived["lines"] - previous["lines"]
        allowed = new_lines + 1
        if values["active_block_lines"] is not None and int(values["active_block_lines"]) != derived["lines"]:
            result["probeDerivationMismatch"] += 1
        if values["parse_line_calls"] is not None and int(values["parse_line_calls"]) > allowed:
            result["violations"].append(
                {
                    "sequence": frame["sequence"],
                    "field": "parse_line_calls",
                    "value": int(values["parse_line_calls"]),
                    "limit": allowed,
                    "newLines": new_lines,
                }
            )
        if values["highlight_fallbacks"] is not None and int(values["highlight_fallbacks"]) > 0:
            result["violations"].append(
                {
                    "sequence": frame["sequence"],
                    "field": "highlight_fallbacks",
                    "value": int(values["highlight_fallbacks"]),
                    "limit": 0,
                }
            )
        if values["rewrapped_lines"] is not None and int(values["rewrapped_lines"]) > allowed:
            result["violations"].append(
                {
                    "sequence": frame["sequence"],
                    "field": "rewrapped_lines",
                    "value": int(values["rewrapped_lines"]),
                    "limit": allowed,
                    "newLines": new_lines,
                }
            )
        if values["materialized_line_bytes"] is not None:
            budget = derived["lineBytes"] * 2 + MATERIALIZED_BYTES_CONSTANT
            if int(values["materialized_line_bytes"]) > budget:
                result["violations"].append(
                    {
                        "sequence": frame["sequence"],
                        "field": "materialized_line_bytes",
                        "value": int(values["materialized_line_bytes"]),
                        "limit": budget,
                    }
                )
        if (
            values["parse_line_calls"] is not None
            and derived["lines"] == 0
            and not derived["open"]
            and int(values["parse_line_calls"]) > 0
        ):
            result["observations"].append(
                {
                    "sequence": frame["sequence"],
                    "note": "parse_line_calls without an active code block",
                    "value": int(values["parse_line_calls"]),
                }
            )
        previous = derived
    for field in (*PROBE_FIELDS, *PER_FRAME_FIELDS):
        target = result["fields"] if field in PROBE_FIELDS else result["perFrame"]
        if any_value[field]:
            target[field] = "value"
        elif any_null[field]:
            target[field] = "null"
        else:
            target[field] = "missing"
    return result


def field_label(status: str, per_frame: bool = False) -> str:
    if status == "value":
        return "value"
    label = NOT_IN_SUITE if per_frame else MISSING
    return f"{status}：{label}"


def json_safe(value: Any) -> Any:
    """Replace NaN/inf floats with `null` so the judgment is strict JSON."""
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, dict):
        return {key: json_safe(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [json_safe(item) for item in value]
    return value


# ---------------------------------------------------------------------------
# Suite verification and judgment.


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify_suite(suite: dict[str, Any], manifest: dict[str, Any]) -> list[str]:
    """Fail closed on input hash, profile or binary identity mismatches."""
    notes = []
    if suite.get("buildProfile") != "release":
        raise JudgeError(f"build profile {suite.get('buildProfile')!r} is not release")
    for report in suite.get("reports", []):
        name = f"{report['scenario']}.json"
        entry = manifest["bundles"].get(name)
        if entry is None:
            raise JudgeError(f"{name} is absent from manifest.json")
        if entry["sha256"] != report["inputSha256"]:
            raise JudgeError(f"{name}: report input hash {report['inputSha256']} != manifest")
        path = Path(report["report"])
        data = json.loads(path.read_text())
        if data.get("inputSha256") != entry["sha256"] or data.get("renderMode") != "fixed":
            raise JudgeError(f"{name}: per-scenario report is stale or not fixed-cadence")
        if not report.get("frameLogs"):
            raise JudgeError(f"{name}: no frame logs")
    binary = Path(suite["binary"])
    if binary.is_file():
        actual = sha256_file(binary)
        if actual != suite["binarySha256"]:
            raise JudgeError(f"binary {binary} hash {actual} != recorded {suite['binarySha256']}")
        notes.append(f"binary {binary.name} sha256 verified")
    else:
        notes.append(f"binary {binary} is not present; recorded sha256 {suite['binarySha256']}")
    return notes


def judge_suite(suite_path: Path, manifest_path: Path = BUNDLES / "manifest.json") -> dict[str, Any]:
    suite = json.loads(suite_path.read_text())
    if suite.get("suite") != "cpu":
        # The throttled backpressure suite renders on the driver's tick
        # schedule, so its frames have no 1:1 mapping to replay events and the
        # harness-side line derivation cannot be aligned; it is reported by
        # run_suite.py's backpressure summary instead of judged here.
        raise JudgeError(
            f"suite type {suite.get('suite')!r} cannot be judged: "
            "slope and count judgments need the fixed-cadence cpu suite"
        )
    manifest = json.loads(manifest_path.read_text())
    notes = verify_suite(suite, manifest)
    # V110-08: an `--sse` suite round-trips every provider event through the
    # SSE decoder, so every scenario with provider deltas must carry
    # `sse_buffer_copies` values; a missing field there means the harness
    # switch or the probe plumbing broke, and fails closed.
    sse_suite = suite.get("transport") == "sse"
    rows = []
    for report in suite["reports"]:
        bundle = json.loads((BUNDLES / f"{report['scenario']}.json").read_text())
        states = derive_active_block(bundle)
        mode = str(bundle["config"]["mode"])
        frame_logs = [Path(str(item)) for item in report["frameLogs"]]
        if not frame_logs:
            raise JudgeError(f"{report['scenario']}: no frame logs")
        run_frames = [streaming_frames(load_frames(path), states, mode) for path in frame_logs]
        slopes = [slope_judgment(frames) for frames in run_frames]
        counts = [count_invariants(frames) for frames in run_frames]
        violations = sum(len(item["violations"]) for item in counts)
        provider_events = any(
            event.get("kind")
            in ("message_start", "text_delta", "thinking_delta", "tool_call_delta", "message_end")
            for event in bundle["events"]
        )
        sse_values = sum(item["sseBufferCopies"]["frames"] for item in counts)
        if sse_suite and provider_events and sse_values == 0:
            violations += 1
        gate = report["scenario"] == SLOPE_SCENARIO
        self_check = report["scenario"] == SELF_CHECK_SCENARIO
        row = {
            "scenario": report["scenario"],
            "runs": len(frame_logs),
            "events": len(states),
            "frames": slopes[0]["frames"],
            "codeBlock": any(state["blockId"] >= 0 for state in states),
            "maxLines": slopes[0]["maxLines"],
            "slopeMicrosecondsPerLine": statistics.fmean(
                [item["slopeMicrosecondsPerLine"] for item in slopes]
            )
            if slopes[0]["frames"] and not math.isnan(slopes[0]["slopeMicrosecondsPerLine"])
            else None,
            "slopePerRun": [item["slopeMicrosecondsPerLine"] for item in slopes],
            "slopeStandardErrorMicroseconds": max(
                item["slopeStandardErrorMicroseconds"] for item in slopes
            )
            if slopes and not math.isnan(slopes[0]["slopeStandardErrorMicroseconds"])
            else None,
            "residualSigmaNs": statistics.fmean([item["residualSigmaNs"] for item in slopes])
            if slopes and not math.isnan(slopes[0]["residualSigmaNs"])
            else None,
            "lastFirstMeanRatio": [
                (
                    item["last20LayoutMeanNs"] / item["first20LayoutMeanNs"]
                    if item["first20LayoutMeanNs"]
                    else None
                )
                for item in slopes
            ],
            "r2": statistics.fmean([item["r2"] for item in slopes]) if slopes else None,
            "layoutMeanNs": statistics.fmean([item["layoutMeanNs"] for item in slopes]),
            "lastFirstP95Ratio": [item["lastFirstP95Ratio"] for item in slopes],
            "fields": counts[0]["fields"],
            "perFrame": counts[0]["perFrame"],
            "appendFrames": counts[0]["appendFrames"],
            "nonAppendFrames": counts[0]["nonAppendFrames"],
            "violations": [item for count in counts for item in count["violations"]],
            "observations": [item for count in counts for item in count["observations"]],
            "totals": counts[0]["totals"],
            "maxPerFrame": counts[0]["maxPerFrame"],
            "syncTraversal": {
                "max": max(
                    (item["syncTraversal"]["max"] for item in counts if item["syncTraversal"]["max"] is not None),
                    default=None,
                ),
                "budget": SYNC_TRAVERSAL_BUDGET,
            },
            "sseBufferCopies": {
                "max": max(
                    (item["sseBufferCopies"]["max"] for item in counts if item["sseBufferCopies"]["max"] is not None),
                    default=None,
                ),
                "budget": SSE_BUFFER_COPIES_BUDGET,
                "frames": sse_values,
            },
            "probeDerivationMismatch": sum(item["probeDerivationMismatch"] for item in counts),
            "slopeGate": gate,
            "selfCheck": self_check,
        }
        if gate:
            ratios = [item for item in row["lastFirstP95Ratio"] if item is not None]
            row["slopePass"] = all(
                item <= SLOPE_LIMIT_NS_PER_LINE / 1000 for item in row["slopePerRun"]
            )
            row["ratioPass"] = all(item <= LAST_FIRST_P95_LIMIT for item in ratios)
        row["countsPass"] = violations == 0 and row["probeDerivationMismatch"] == 0
        rows.append(row)
    gated = [row for row in rows if row["slopeGate"]]
    return {
        "schema": "rpi-v110-judgment-v1",
        "suiteReport": str(suite_path),
        "suite": suite["suite"],
        "sourceCommit": suite.get("sourceCommit"),
        "binarySha256": suite.get("binarySha256"),
        "fixedCadence": suite.get("fixedCadence"),
        "transport": suite.get("transport", "direct"),
        "notes": notes,
        "rows": rows,
        "slopeGate": {
            "scenario": SLOPE_SCENARIO,
            "limitMicrosecondsPerLine": SLOPE_LIMIT_NS_PER_LINE / 1000,
            "lastFirstP95Limit": LAST_FIRST_P95_LIMIT,
            "pass": bool(gated) and all(row["slopePass"] and row["ratioPass"] for row in gated),
            "applicable": bool(gated),
        },
        "countsPass": all(row["countsPass"] for row in rows),
    }


def compare_suites(
    baseline_path: Path,
    candidate_path: Path,
    *,
    long_arguments_final: bool = False,
) -> dict[str, Any]:
    """R1.3 relative table: candidate/baseline ratios per common scenario.

    `long-arguments` keeps the transitional no-regression bound (<= 1.00) until
    V110-07 delivers the incremental wrapping; `long_arguments_final` applies
    the R1.3.4 target (<= 0.60) instead.
    """
    baseline = json.loads(baseline_path.read_text())
    candidate = json.loads(candidate_path.read_text())
    if baseline.get("suite") != candidate.get("suite"):
        raise JudgeError("baseline and candidate suite types differ")
    base_rows = {row["scenario"]: row for row in baseline["reports"]}
    rows = []
    for row in candidate["reports"]:
        name = row["scenario"]
        base = base_rows.get(name)
        if base is None:
            continue
        if base["inputSha256"] != row["inputSha256"]:
            raise JudgeError(f"{name}: baseline and candidate inputs differ")
        limit = R1_3_THRESHOLDS.get(name, R1_3_DEFAULT)
        transitional = name in R1_3_TRANSITIONAL and not long_arguments_final
        if transitional:
            limit = R1_3_TRANSITIONAL_LIMIT
        cpu_ratio = row["processCpuSecondsMedian"] / base["processCpuSecondsMedian"]
        p95_ratio = row["pureComputeP95Ns"] / base["pureComputeP95Ns"]
        base_input = base.get("inputFirstVisibleP95NsMedian")
        cand_input = row.get("inputFirstVisibleP95NsMedian")
        input_ratio = (
            cand_input / base_input
            if base_input and cand_input is not None and baseline.get("fixedCadence")
            else None
        )
        passed = cpu_ratio <= limit and p95_ratio <= limit and (
            input_ratio is None or input_ratio <= INPUT_VISIBLE_LIMIT
        )
        rows.append(
            {
                "scenario": name,
                "cpuRatio": cpu_ratio,
                "pureP95Ratio": p95_ratio,
                "inputVisibleRatio": input_ratio,
                "limit": limit,
                "transitional": transitional,
                "pass": passed,
            }
        )
    return {
        "schema": "rpi-v110-judgment-v1",
        "kind": "r1.3-relative",
        "baseline": str(baseline_path),
        "candidate": str(candidate_path),
        "baselineBinarySha256": baseline.get("binarySha256"),
        "candidateBinarySha256": candidate.get("binarySha256"),
        "rows": rows,
        "pass": bool(rows) and all(row["pass"] for row in rows),
    }


# ---------------------------------------------------------------------------
# Rendering.


def _fmt(value: Any, digits: int = 3) -> str:
    if value is None:
        return "-"
    if isinstance(value, float):
        if math.isnan(value):
            return "nan"
        return f"{value:.{digits}f}"
    return str(value)


def render_judgment(judgment: dict[str, Any]) -> str:
    lines = [f"suite: {judgment['suiteReport']} ({judgment['suite']})"]
    lines.append(f"source commit: {judgment.get('sourceCommit')}  binary: {judgment.get('binarySha256')}")
    for note in judgment["notes"]:
        lines.append(f"note: {note}")
    lines.append("")
    lines.append(
        "scenario | runs | frames | maxLines | slope µs/line (±SE) | r² | last/first p95 | "
        "last/first mean | counts"
    )
    for row in judgment["rows"]:
        slope = row["slopeMicrosecondsPerLine"]
        gate = " (slope gate)" if row["slopeGate"] else ""
        if row["slopeGate"]:
            verdict = f"PASS{gate}" if row["slopePass"] and row["ratioPass"] else f"FAIL{gate}"
        else:
            verdict = "n/a"
        ratios = ",".join(_fmt(item, 2) for item in row["lastFirstP95Ratio"])
        means = ",".join(_fmt(item, 2) for item in row["lastFirstMeanRatio"])
        slope_text = (
            f"{_fmt(slope, 2)} ± {_fmt(row['slopeStandardErrorMicroseconds'], 2)}"
            if slope is not None
            else "-"
        )
        lines.append(
            f"{row['scenario']} | {row['runs']} | {row['frames']} | {row['maxLines']} | "
            f"{slope_text} | {_fmt(row['r2'], 3)} | {ratios} | {means} | {verdict}"
        )
    lines.append("")
    gate = judgment["slopeGate"]
    lines.append(
        f"slope gate ({gate['scenario']}): "
        + ("not applicable" if not gate["applicable"] else "PASS" if gate["pass"] else "FAIL")
        + f" (limit {gate['limitMicrosecondsPerLine']} µs/line, last/first p95 <= {gate['lastFirstP95Limit']})"
    )
    lines.append("")
    lines.append("R1.2 count invariants (status per field; values are per-run maxima / totals over the first run)")
    for row in judgment["rows"]:
        if not row["codeBlock"] and row["scenario"].startswith("text"):
            continue
        fields = ", ".join(
            f"{field}={field_label(row['fields'][field])}" for field in PROBE_FIELDS
        )
        per_frame = ", ".join(
            f"{field}={field_label(row['perFrame'][field], per_frame=True)}"
            for field in PER_FRAME_FIELDS
        )
        lines.append(
            f"{row['scenario']}: append frames {row['appendFrames']}, non-append frames "
            f"{len(row['nonAppendFrames'])}, violations {len(row['violations'])}, "
            f"probe/derivation mismatch {row['probeDerivationMismatch']} -> "
            + ("PASS" if row["countsPass"] else "FAIL")
        )
        lines.append(f"  fields: {fields}; per-frame: {per_frame}")
        sync = row["syncTraversal"]["max"]
        lines.append(
            "  sync traversals max per frame: "
            + ("-" if sync is None else str(sync))
            + f" (budget {row['syncTraversal']['budget']}, V110-07)"
        )
        sse = row["sseBufferCopies"]
        lines.append(
            "  sse buffer copies max per frame: "
            + ("-" if sse["max"] is None else str(sse["max"]))
            + f" over {sse['frames']} frames (budget {sse['budget']}, V110-08)"
        )
        if row["maxPerFrame"]:
            lines.append(f"  max per frame: {row['maxPerFrame']}")
            lines.append(f"  totals: {row['totals']}")
        for item in row["nonAppendFrames"][:12]:
            lines.append(f"  non-append frame {item}")
        for item in row["violations"][:12]:
            lines.append(f"  VIOLATION {item}")
        for item in row["observations"][:6]:
            lines.append(f"  observation {item}")
    lines.append(f"counts: {'PASS' if judgment['countsPass'] else 'FAIL'} (missing/null fields are listed, not scored)")
    return "\n".join(lines)


def render_comparison(comparison: dict[str, Any]) -> str:
    lines = [f"baseline: {comparison['baseline']}", f"candidate: {comparison['candidate']}", ""]
    lines.append("scenario | CPU ratio | pure p95 ratio | input-visible ratio | limit | result")
    for row in comparison["rows"]:
        lines.append(
            f"{row['scenario']} | {_fmt(row['cpuRatio'])} | {_fmt(row['pureP95Ratio'])} | "
            f"{_fmt(row['inputVisibleRatio'])} | {_fmt(row['limit'], 2)}"
            + (" (transitional)" if row["transitional"] else "")
            + f" | {'PASS' if row['pass'] else 'FAIL'}"
        )
    lines.append(f"R1.3 relative table: {'PASS' if comparison['pass'] else 'FAIL'}")
    return "\n".join(lines)
