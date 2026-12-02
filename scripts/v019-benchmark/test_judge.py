"""Unit tests for the V110-00 slope/count judgment and bundle generators."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
import sys  # noqa: E402

sys.path.insert(0, str(HERE))

import judge  # noqa: E402
import run_suite  # noqa: E402

spec = importlib.util.spec_from_file_location("generate_inputs", HERE / "generate_inputs.py")
generate_inputs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(generate_inputs)


def frame(sequence: int, layout_ns: int, mode: str = "fullscreen", **extra) -> dict:
    return {
        "type": "frame",
        "sequence": sequence,
        "mode": mode,
        "layout_ns": layout_ns,
        "paint_ns": 10,
        "write_compute_ns": 5,
        "pure_compute_ns": layout_ns + 15,
        "terminal_io_ns": 3,
        "frame_interval_ns": None if sequence == 1 else 16_000_000,
        "output_bytes": 100,
        "output_hash": f"{sequence:016x}",
        **extra,
    }


def code_bundle(deltas: list[str]) -> dict:
    events = [{"atMs": 0, "kind": "agent_start"}, {"atMs": 16, "kind": "message_start"}]
    for index, text in enumerate(deltas):
        events.append({"atMs": 32 + 16 * index, "kind": "text_delta", "text": text})
    events.append({"atMs": 32 + 16 * len(deltas), "kind": "message_end"})
    events.append({"atMs": 48 + 16 * len(deltas), "kind": "agent_settled"})
    return {"schema": "rpi-v19-replay-v1", "scenario": "t", "config": {"mode": "fullscreen"}, "events": events}


class ActiveBlockDerivation(unittest.TestCase):
    def test_one_line_per_delta_counts_complete_lines_only(self):
        deltas = ["```rust\nfn a() {}\n", "fn b() {}\n", "fn c() {}\n```\n"]
        states = judge.derive_active_block(code_bundle(deltas))
        # events: agent_start, message_start, d0, d1, d2, message_end, agent_settled
        self.assertEqual([state["lines"] for state in states], [0, 0, 1, 2, 3, 3, 3])
        self.assertEqual([state["blockId"] for state in states], [-1, -1, 0, 0, 0, 0, 0])
        self.assertEqual([state["open"] for state in states], [False, False, True, True, False, False, False])
        self.assertFalse(states[-1]["streaming"])
        self.assertTrue(states[2]["streaming"])

    def test_token_stream_excludes_the_open_line(self):
        pieces, info = generate_inputs.tps_code_deltas(240, "rust")
        self.assertEqual(len(pieces), 240)
        self.assertEqual(info["lines"], 39)
        states = judge.derive_active_block(code_bundle(pieces))
        self.assertEqual(states[2]["open"], True)  # the fence delta opens the block
        self.assertEqual(states[2]["lines"], 0)
        self.assertEqual(states[-3]["lines"], 39)  # after the last line delta
        self.assertEqual(max(state["lines"] for state in states), 39)
        # Complete-line bytes cover the newline of each complete line.
        last = states[-3]
        self.assertGreater(last["lineBytes"], 39 * 15)

    def test_split_fence_changes_the_info_string(self):
        deltas = ["Before.\n```mer", "maid\ngraph TD\n", "  A --> B\n```\n"]
        states = judge.derive_active_block(code_bundle(deltas))
        self.assertEqual(states[2]["info"], "mer")
        self.assertEqual(states[3]["info"], "mermaid")
        self.assertEqual(states[2]["blockId"], 0)
        self.assertEqual(states[3]["lines"], 1)
        self.assertEqual(states[4]["open"], False)


class StreamingFrames(unittest.TestCase):
    def test_initial_and_trailing_regular_frames_are_excluded(self):
        bundle = code_bundle(["```rust\na\n", "b\n```\n"])
        states = judge.derive_active_block(bundle)
        frames = [frame(1, 300_000_000)] + [frame(i, 1000 * i) for i in range(2, 2 + len(states))]
        frames.append(frame(len(states) + 2, 300_000_000, mode="regular"))
        aligned = judge.streaming_frames(frames, states, "fullscreen")
        self.assertEqual([item["sequence"] for item in aligned], [2, 3, 4, 5, 6, 7])
        self.assertEqual([item["derived"]["lines"] for item in aligned], [0, 0, 1, 2, 2, 2])

    def test_count_mismatch_fails_closed(self):
        bundle = code_bundle(["```rust\na\n"])
        states = judge.derive_active_block(bundle)
        frames = [frame(1, 1)] + [frame(i, 1) for i in range(2, 2 + len(states) + 2)]
        frames[-1]["mode"] = "regular"
        with self.assertRaises(judge.JudgeError):
            judge.streaming_frames(frames, states, "fullscreen")


class Regression(unittest.TestCase):
    def test_exact_line_has_zero_error_and_unit_slope(self):
        result = judge.linear_regression([0.0, 1.0, 2.0, 3.0], [5.0, 7.0, 9.0, 11.0])
        self.assertAlmostEqual(result["slope"], 2.0)
        self.assertAlmostEqual(result["intercept"], 5.0)
        self.assertAlmostEqual(result["r2"], 1.0)
        self.assertAlmostEqual(result["slopeStandardError"], 0.0)

    def test_noisy_slope_reports_its_standard_error(self):
        ys = [100.0 + 70.0 * x + (40.0 if index % 2 else -40.0) for index, x in enumerate([float(i) for i in range(40)])]
        result = judge.linear_regression([float(i) for i in range(40)], ys)
        self.assertAlmostEqual(result["slope"], 70.0, delta=0.5)
        self.assertGreater(result["slopeStandardError"], 0.0)
        self.assertLess(result["r2"], 1.0)

    def test_slope_judgment_ratio_uses_first_and_last_twenty(self):
        frames = [
            {"sequence": index + 2, "derived": {"lines": index}, "layout_ns": 1000 * (index + 1)}
            for index in range(60)
        ]
        result = judge.slope_judgment(frames)
        self.assertAlmostEqual(result["slopeMicrosecondsPerLine"], 1.0)
        # p95 of 20 samples is the 19th value: 59 ms over 19 ms.
        self.assertAlmostEqual(result["lastFirstP95Ratio"], 59.0 / 19.0)
        self.assertEqual(result["maxLines"], 59.0)


class CountInvariants(unittest.TestCase):
    def build(self, values_by_sequence: dict[int, dict[str, int]], null_fields=(), extra=()):
        deltas = ["```rust\n"] + [f"line {index}\n" for index in range(10)]
        states = judge.derive_active_block(code_bundle(deltas))
        frames = []
        for index, state in enumerate(states):
            item = frame(index + 2, 1000, **{field: None for field in null_fields})
            for field in extra:
                item[field] = 0
            item.update(values_by_sequence.get(index + 2, {}))
            item["derived"] = state
            frames.append(item)
        return frames

    def test_missing_fields_are_reported_not_scored(self):
        result = judge.count_invariants(self.build({}))
        self.assertEqual(set(result["fields"].values()), {"missing"})
        self.assertEqual(set(result["perFrame"].values()), {"missing"})
        self.assertEqual(result["violations"], [])

    def test_null_fields_are_reported_not_scored(self):
        result = judge.count_invariants(self.build({}, null_fields=judge.PROBE_FIELDS))
        self.assertEqual(set(result["fields"].values()), {"null"})
        self.assertEqual(result["violations"], [])

    def test_append_path_within_limits_passes(self):
        values = {}
        for index in range(4, 14):  # one new complete line per event frame
            values[index] = {
                "active_block_lines": index - 4,
                "parse_line_calls": 2,  # one new line + the open line
                "highlight_fallbacks": 0,
                "rewrapped_lines": 1,
                "materialized_line_bytes": 64,
            }
        result = judge.count_invariants(self.build(values))
        self.assertEqual(result["violations"], [])
        self.assertEqual(result["appendFrames"], 10)
        self.assertEqual(result["probeDerivationMismatch"], 0)
        self.assertEqual(result["nonAppendFrames"][0]["sequence"], 4)

    def test_violations_are_listed_per_frame(self):
        values = {
            5: {"parse_line_calls": 9, "highlight_fallbacks": 1, "rewrapped_lines": 4},
            6: {"materialized_line_bytes": 10**6},
        }
        result = judge.count_invariants(self.build(values))
        fields = sorted(item["field"] for item in result["violations"])
        self.assertEqual(
            fields,
            ["highlight_fallbacks", "materialized_line_bytes", "parse_line_calls", "rewrapped_lines"],
        )

    def test_probe_value_disagreeing_with_the_derivation_is_counted(self):
        result = judge.count_invariants(self.build({6: {"active_block_lines": 99}}))
        self.assertEqual(result["probeDerivationMismatch"], 1)

    def test_per_frame_fields_are_judged_on_frames_with_a_value(self):
        result = judge.count_invariants(
            self.build({6: {"sync_traversals": 5}}, extra=judge.PER_FRAME_FIELDS)
        )
        self.assertEqual(result["perFrame"]["sync_traversals"], "value")
        self.assertEqual(result["perFrame"]["sse_buffer_copies"], "value")
        self.assertEqual(result["totals"]["sync_traversals"], 5)
        self.assertEqual(result["violations"], [])
        # V110-07: the traversal count is judged on every frame with a value
        # against a constant budget.
        self.assertEqual(result["syncTraversal"]["max"], 5)
        self.assertEqual(result["syncTraversal"]["budget"], judge.SYNC_TRAVERSAL_BUDGET)
        self.assertEqual(result["sseBufferCopies"]["max"], 0)
        self.assertEqual(result["sseBufferCopies"]["budget"], judge.SSE_BUFFER_COPIES_BUDGET)

    def test_sync_traversals_over_the_budget_violate(self):
        result = judge.count_invariants(
            self.build(
                {6: {"sync_traversals": judge.SYNC_TRAVERSAL_BUDGET + 1}},
                extra=judge.PER_FRAME_FIELDS,
            )
        )
        self.assertEqual(len(result["violations"]), 1)
        self.assertEqual(result["violations"][0]["field"], "sync_traversals")
        self.assertEqual(
            result["violations"][0]["limit"], judge.SYNC_TRAVERSAL_BUDGET
        )
        self.assertEqual(result["syncTraversal"]["max"], judge.SYNC_TRAVERSAL_BUDGET + 1)

    def test_sse_buffer_copies_are_missing_outside_an_sse_suite_and_judged_within(self):
        # V110-08: a direct suite never carries the field (reported, not
        # scored); an `--sse` suite must carry it on the provider frames and
        # judges each value against one move per chunk.
        result = judge.count_invariants(self.build({}))
        self.assertEqual(result["perFrame"]["sse_buffer_copies"], "missing")
        self.assertEqual(result["sseBufferCopies"]["frames"], 0)
        result = judge.count_invariants(
            self.build({6: {"sse_buffer_copies": 1}}, extra=judge.PER_FRAME_FIELDS)
        )
        self.assertEqual(result["sseBufferCopies"]["max"], 1)
        self.assertEqual(result["violations"], [])
        result = judge.count_invariants(
            self.build({6: {"sse_buffer_copies": 2}}, extra=judge.PER_FRAME_FIELDS)
        )
        self.assertEqual(result["violations"], [
            {"sequence": 6, "field": "sse_buffer_copies", "value": 2, "limit": 1}
        ])
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path, _ = SuiteVerification().write_suite(root, transport="sse")
            judgment = judge.judge_suite(path)
            self.assertFalse(judgment["countsPass"], "an sse suite without the field fails closed")
            self.assertEqual(judgment["transport"], "sse")

    def test_run_suite_refuses_gate_judgments_of_an_sse_suite(self):
        # The `--sse` round trip is harness cost: only the count judgment may
        # run on such a suite. `--slope` and `--baseline-suite` share the
        # refusal branch and are each checked (`run_suite.py --suite-report
        # ...` must exit 2 with the count-run message).
        import contextlib
        import io
        from unittest import mock
        for flags in (["--slope"], ["--baseline-suite", "/nonexistent/suite.json"]):
            with self.subTest(flags=flags), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                path, _ = SuiteVerification().write_suite(root, transport="sse")
                argv = ["run_suite.py", "--suite-report", str(path), *flags]
                out, err = io.StringIO(), io.StringIO()
                with (
                    contextlib.redirect_stdout(out),
                    contextlib.redirect_stderr(err),
                    mock.patch.object(sys, "argv", argv),
                ):
                    code = run_suite.main()
                self.assertEqual(code, 2)
                self.assertIn("count run", err.getvalue())

    def test_invalid_probe_value_fails_closed(self):
        with self.assertRaises(judge.JudgeError):
            judge.count_invariants(self.build({6: {"parse_line_calls": -1}}))


class SuiteVerification(unittest.TestCase):
    def write_suite(self, root: Path, **overrides) -> tuple[Path, dict]:
        # The judged bundle is the real gated scenario; its event count must
        # match the synthetic frames (one frame per event).
        bundle = json.loads((judge.BUNDLES / "code-fullscreen-new-100tps.json").read_text())
        states = judge.derive_active_block(bundle)
        frames = [frame(1, 1)] + [frame(i, 1000 * state["lines"] + 100) for i, state in enumerate(states, 2)]
        frames.append(frame(len(states) + 2, 1, mode="regular"))
        log = root / "run-1.jsonl"
        log.write_text("".join(json.dumps(item) + "\n" for item in frames))
        scenario = root / "code-fullscreen-new-100tps"
        scenario.mkdir()
        manifest = json.loads((judge.BUNDLES / "manifest.json").read_text())
        digest = manifest["bundles"]["code-fullscreen-new-100tps.json"]["sha256"]
        report = {
            "inputSha256": digest,
            "renderMode": "fixed",
            "frameLogs": [str(log)],
        }
        (scenario / "report.json").write_text(json.dumps(report))
        binary = root / "binary"
        binary.write_bytes(b"binary")
        suite = {
            "suite": "cpu",
            "buildProfile": "release",
            "binary": str(binary),
            "binarySha256": hashlib.sha256(b"binary").hexdigest(),
            "sourceCommit": "x",
            "fixedCadence": True,
            "reports": [
                {
                    "scenario": "code-fullscreen-new-100tps",
                    "inputSha256": digest,
                    "report": str(scenario / "report.json"),
                    "frameLogs": [str(log)],
                }
            ],
        }
        suite.update(overrides)
        path = root / "suite-report.json"
        path.write_text(json.dumps(suite))
        return path, suite

    def test_judgment_of_a_minimal_suite(self):
        with tempfile.TemporaryDirectory() as temporary:
            path, _ = self.write_suite(Path(temporary))
            judgment = judge.judge_suite(path)
        gated = [row for row in judgment["rows"] if row["slopeGate"]]
        self.assertEqual(len(gated), 1)
        self.assertEqual(gated[0]["fields"]["active_block_lines"], "missing")
        self.assertTrue(judgment["countsPass"])

    def test_non_release_profile_fails_closed(self):
        with tempfile.TemporaryDirectory() as temporary:
            path, _ = self.write_suite(Path(temporary), buildProfile="debug")
            with self.assertRaises(judge.JudgeError):
                judge.judge_suite(path)

    def test_input_hash_mismatch_fails_closed(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path, suite = self.write_suite(root)
            suite["reports"][0]["inputSha256"] = "0" * 64
            path.write_text(json.dumps(suite))
            with self.assertRaises(judge.JudgeError):
                judge.judge_suite(path)

    def test_binary_hash_mismatch_fails_closed(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path, suite = self.write_suite(root)
            suite["binarySha256"] = "0" * 64
            path.write_text(json.dumps(suite))
            with self.assertRaises(judge.JudgeError):
                judge.judge_suite(path)

    def test_throttled_suite_is_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            path, suite = self.write_suite(Path(temporary), suite="backpressure")
            path.write_text(json.dumps(suite))
            with self.assertRaises(judge.JudgeError):
                judge.judge_suite(path)


class Comparison(unittest.TestCase):
    def suite(self, root: Path, name: str, cpu: float, p95: float) -> Path:
        path = root / f"{name}.json"
        path.write_text(
            json.dumps(
                {
                    "suite": "cpu",
                    "fixedCadence": True,
                    "binarySha256": name,
                    "reports": [
                        {
                            "scenario": "code-fullscreen-1mib-main",
                            "inputSha256": "a",
                            "processCpuSecondsMedian": cpu,
                            "pureComputeP95Ns": p95,
                            "inputFirstVisibleP95NsMedian": 1_000_000.0,
                        },
                        {
                            "scenario": "long-arguments-fullscreen",
                            "inputSha256": "b",
                            "processCpuSecondsMedian": cpu,
                            "pureComputeP95Ns": p95,
                            "inputFirstVisibleP95NsMedian": None,
                        },
                    ],
                }
            )
        )
        return path

    def test_ratios_and_thresholds(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            baseline = self.suite(root, "base", 4.0, 18_000_000.0)
            candidate = self.suite(root, "cand", 1.0, 5_000_000.0)
            comparison = judge.compare_suites(baseline, candidate)
        rows = {row["scenario"]: row for row in comparison["rows"]}
        main = rows["code-fullscreen-1mib-main"]
        self.assertAlmostEqual(main["cpuRatio"], 0.25)
        self.assertAlmostEqual(main["pureP95Ratio"], 5 / 18)
        self.assertAlmostEqual(main["inputVisibleRatio"], 1.0)
        self.assertTrue(main["pass"])
        long_arguments = rows["long-arguments-fullscreen"]
        self.assertTrue(long_arguments["transitional"])
        self.assertAlmostEqual(long_arguments["limit"], 1.00)

    def test_final_long_arguments_target(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            baseline = self.suite(root, "base", 4.0, 18_000_000.0)
            candidate = self.suite(root, "cand", 1.0, 5_000_000.0)
            comparison = judge.compare_suites(
                baseline, candidate, long_arguments_final=True
            )
        rows = {row["scenario"]: row for row in comparison["rows"]}
        self.assertFalse(rows["long-arguments-fullscreen"]["transitional"])
        self.assertAlmostEqual(rows["long-arguments-fullscreen"]["limit"], 0.60)

    def test_input_mismatch_fails_closed(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            baseline = self.suite(root, "base", 4.0, 18_000_000.0)
            candidate = self.suite(root, "cand", 1.0, 5_000_000.0)
            data = json.loads(candidate.read_text())
            data["reports"][0]["inputSha256"] = "other"
            candidate.write_text(json.dumps(data))
            with self.assertRaises(judge.JudgeError):
                judge.compare_suites(baseline, candidate)


class JsonSafetyAndLabels(unittest.TestCase):
    def test_nan_and_inf_become_null_for_strict_json(self):
        payload = {"a": float("nan"), "b": [float("inf"), 1.5], "c": {"d": float("-inf")}}
        safe = judge.json_safe(payload)
        self.assertIsNone(safe["a"])
        self.assertIsNone(safe["b"][0])
        self.assertEqual(safe["b"][1], 1.5)
        self.assertIsNone(safe["c"]["d"])
        json.dumps(safe, allow_nan=False)

    def test_missing_and_per_frame_labels_are_rendered(self):
        self.assertEqual(judge.field_label("value"), "value")
        self.assertIn(judge.MISSING, judge.field_label("missing"))
        self.assertIn(judge.MISSING, judge.field_label("null"))
        self.assertIn(judge.NOT_IN_SUITE, judge.field_label("missing", per_frame=True))
        self.assertEqual(judge.field_label("value", per_frame=True), "value")


class BundleGenerators(unittest.TestCase):
    def test_token_stream_geometry(self):
        pieces, info = generate_inputs.tps_code_deltas(240, "rust")
        self.assertEqual(pieces[0], "```rust\n")
        self.assertEqual(pieces[-1], "```\n")
        body = pieces[1:-1]
        self.assertTrue(all(3 <= len(piece) <= 4 for piece in body))
        text = "".join(pieces)
        self.assertEqual(text.count("\n"), info["lines"] + 2)
        # No whitespace-only delta: every delta changes the rendered text.
        self.assertTrue(all(piece.strip() for piece in body), [p for p in body if not p.strip()])
        self.assertEqual(info["deltaChars"], [3, 4])
        self.assertEqual(info["deltasPerLine"], [5, 6, 7])
        # Lines are 5-7 deltas each by construction.
        self.assertEqual(len(generate_inputs.tps_line_schedule(238)), 39)

    def test_text_stream_geometry(self):
        pieces, info = generate_inputs.tps_text_deltas(1200)
        self.assertTrue(all(3 <= len(piece) <= 4 for piece in pieces))
        self.assertEqual(len(pieces), 1200)
        self.assertEqual("".join(pieces).count("\n"), info["lines"])

    def test_schedule_sums_exactly(self):
        for deltas in (5, 7, 10, 11, 16, 238, 240, 1200):
            schedule = generate_inputs.tps_line_schedule(deltas)
            self.assertEqual(sum(schedule), deltas)
            self.assertTrue(all(5 <= item <= 7 for item in schedule))

    def test_split_sizes_uses_only_three_and_four(self):
        self.assertEqual(generate_inputs.split_sizes(23, 7), [4, 4, 3, 3, 3, 3, 3])
        self.assertEqual(generate_inputs.split_sizes(21, 7), [3] * 7)
        with self.assertRaises(ValueError):
            generate_inputs.split_sizes(29, 7)
        with self.assertRaises(ValueError):
            generate_inputs.split_sizes(20, 7)

    def test_language_lines_are_non_empty_and_fenced(self):
        for lang in ("rust", "typescript", "python", "bash", "json"):
            bundle = generate_inputs.bundle(f"x-{lang}", "code", deltas=240, lang=lang)
            text = "".join(event["text"] for event in bundle["events"] if event["kind"] == "text_delta")
            self.assertTrue(text.startswith(f"```{lang}\n"), lang)
            self.assertTrue(text.endswith("```\n"), lang)
            self.assertEqual(text.count("\n"), 242 if lang != "json" else 244)
            for line in text.split("\n")[1:-2]:
                self.assertTrue(line.strip(), (lang, line))
        json_text = "".join(
            event["text"]
            for event in generate_inputs.bundle("x", "code", deltas=240, lang="json")["events"]
            if event["kind"] == "text_delta"
        )
        json.loads(json_text[len("```json\n") : -len("```\n")])

    def test_existing_bundle_bytes_are_unchanged(self):
        committed = judge.BUNDLES
        stale = []
        for item in generate_inputs.scenarios():
            name = f"{item['scenario']}.json"
            if (committed / name).read_bytes() != generate_inputs.render(item):
                stale.append(name)
        self.assertEqual(stale, [])
        names = {item["scenario"] for item in generate_inputs.scenarios()}
        for required in (
            "code-fullscreen-new-100tps",
            "code-fullscreen-1mib-100tps",
            "text-fullscreen-new-100tps",
            "long-arguments-fullscreen-100tps",
            *(f"code-fullscreen-lang-{lang}-240" for lang in ("rust", "typescript", "python", "bash", "json")),
        ):
            self.assertIn(required, names)
        self.assertEqual(len(names), 34)


if __name__ == "__main__":
    unittest.main()
