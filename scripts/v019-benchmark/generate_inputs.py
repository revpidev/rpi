#!/usr/bin/env python3
"""Generate deterministic V19-00 replay bundles and their hash manifest."""

from __future__ import annotations

import argparse
import binascii
import hashlib
import json
import struct
import sys
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_OUTPUT = ROOT / "fixtures" / "v019-benchmark" / "bundles"
SCHEMA = "rpi-v19-replay-v1"
CADENCE_MS = 16
# V110-00 100 tps cadence bundles (requirements §1.1): one delta every 10 ms,
# each delta about 3-4 token-equivalent characters, one line of code/text
# completing every 5-7 deltas. Lines are built so that the fence-to-fence
# delta budget is hit exactly; the realized parameters are recorded in the
# manifest (`generator` block) rather than inferred from the hashes.
TPS_CADENCE_MS = 10
TPS_DELTA_CHARS = (3, 4)
TPS_DELTAS_PER_LINE = (5, 6, 7)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def markdown_history(target_bytes: int, code_heavy: bool = False) -> str:
    output = ""
    index = 0
    while len(output.encode("utf-8")) < target_bytes:
        if code_heavy or index % 3 == 0:
            output += (
                f"\n## Historical section {index}\n\n"
                "```rust\n"
                f"fn stable_block_{index}(value: usize) -> usize {{\n"
                f"    value + {index}\n"
                "}\n```\n"
            )
        else:
            output += (
                f"\n## Historical note {index}\n\n"
                "Stable Markdown text with **bold**, [links](https://example.com), "
                "and enough content to exercise wrapping and retained history.\n"
            )
        index += 1
    encoded = output.encode("utf-8")[:target_bytes]
    return encoded.decode("ascii")


CODE_LINE_TEMPLATES = {
    # One plausible line per language for the 240-line language scenarios.
    "rust": "pub fn stream_{i}(value: usize) -> usize {{ value * {n} }}",
    "typescript": "export function stream_{i}(value: number): number {{ return value * {n}; }}",
    "bash": 'stream_{i}() {{ echo "value $(( {i} + 1 ))"; }}',
}


def code_line(lang: str, index: int) -> str:
    """One source line of `lang` for the one-line-per-delta `code` kind."""
    if lang == "python":
        if index % 2 == 0:
            return f"def stream_{index // 2}(value: int) -> int:"
        return f"    return value * {index // 2 + 1}"
    if lang == "json":
        # One object of a JSON array; the caller drops the trailing comma of
        # the last object.
        return (
            f'  {{"index": {index}, "name": "stream-{index}", "value": {index + 1}, '
            f'"tags": ["a", "b"]}},'
        )
    template = CODE_LINE_TEMPLATES.get(lang, CODE_LINE_TEMPLATES["rust"])
    return template.format(i=index, n=index + 1)


# Rust statement templates for the token-sized stream, shortest first. A
# line pads itself with a visible trailing comment (`// xxx`), never with
# whitespace runs: a delta that only extends the open line with spaces does
# not change the rendered screen, and the v0.1.9 renderer then skips most of
# the active-block work, which would bias the slope sample with cheap frames.
TPS_LINE_TEMPLATES = (
    "let a{i:02d}={j:02d};",
    "let s{i:02d}=\"{j:02d}\";",
    "let v{i:02d} = x{i:02d} + {j:02d};",
    "const K{i:02d}: u32 = {j:02d};",
    "if v{i:02d} > {j:02d} {{ v{i:02d} = {j:02d}; }}",
    "fn f{i:02d}(v: u32) -> u32 {{v}}",
)
TPS_COMMENT_PAD = " //"


def tps_rust_line(index: int, length: int) -> str:
    """A Rust line of exactly `length` characters: the longest-fitting
    template for that length (cycling by line index) plus a trailing comment
    that absorbs the remaining characters, so a line splits into 3-4
    character deltas and every delta changes the rendered text."""
    values = {"i": index, "j": (index * 7) % 100}
    fitting = [
        template
        for template in TPS_LINE_TEMPLATES
        if len(template.format(**values)) + len(TPS_COMMENT_PAD) <= length
    ]
    if not fitting:
        raise ValueError(f"no Rust template fits a {length}-character line")
    base = fitting[index % len(fitting)].format(**values)
    pad = length - len(base) - len(TPS_COMMENT_PAD)
    return base + TPS_COMMENT_PAD + "x" * pad


def split_sizes(total: int, parts: int) -> list[int]:
    """Split `total` characters into `parts` pieces of 3 or 4 characters."""
    if not 3 * parts <= total <= 4 * parts:
        raise ValueError(f"cannot split {total} characters into {parts} deltas of 3-4")
    fours = total - 3 * parts
    return [4] * fours + [3] * (parts - fours)


def tps_line_schedule(deltas: int) -> list[int]:
    """Deltas per line, each within TPS_DELTAS_PER_LINE, summing to `deltas`.

    The line count is the one closest to six deltas per line that can carry
    the budget; the surplus over the 5-delta minimum is handed out one delta
    per line and per pass, so lines end up at 5, 6 or 7 deltas.
    """
    low, _, high = TPS_DELTAS_PER_LINE
    lines = max(1, deltas // 6)
    while lines * low > deltas:
        lines -= 1
    while lines * high < deltas:
        lines += 1
    schedule = [low] * lines
    surplus = deltas - low * lines
    index = 0
    while surplus > 0:
        if schedule[index % lines] < high:
            schedule[index % lines] += 1
            surplus -= 1
        index += 1
    assert sum(schedule) == deltas
    return schedule


def tps_deltas(lines: list[str], schedule: list[int]) -> list[str]:
    """Split each line plus its newline into the scheduled 3-4 character deltas."""
    deltas = []
    for line, parts in zip(lines, schedule, strict=True):
        text = line + "\n"
        position = 0
        for size in split_sizes(len(text), parts):
            deltas.append(text[position : position + size])
            position += size
    return deltas


def tps_code_deltas(deltas: int, lang: str) -> tuple[list[str], dict[str, object]]:
    """Token-sized code deltas: the opening fence is one delta, the closing
    fence is the last delta, and complete lines fill the budget in between."""
    schedule = tps_line_schedule(deltas - 2)
    lines = []
    for index, parts in enumerate(schedule):
        # 3n+1 .. 4n characters including the newline, so every piece is 3-4.
        length = 3 * parts + (index % parts)
        lines.append(tps_rust_line(index, length))
    body = tps_deltas(lines, schedule)
    pieces = [f"```{lang}\n", *body, "```\n"]
    assert len(pieces) == deltas
    return pieces, {
        "kind": "code_tokens",
        "lang": lang,
        "deltas": deltas,
        "deltaChars": list(TPS_DELTA_CHARS),
        "deltasPerLine": list(TPS_DELTAS_PER_LINE),
        "lines": len(lines),
        "openingFenceDelta": True,
    }


def tps_text_deltas(deltas: int) -> tuple[list[str], dict[str, object]]:
    """Token-sized plain-text deltas cut from a deterministic prose stream."""
    schedule = tps_line_schedule(deltas)
    stream = ""
    index = 0
    needed = sum(3 * parts + (index % parts) for index, parts in enumerate(schedule))
    while len(stream) < needed:
        stream += f"Plain streaming sentence {index} keeps the final text and wraps at the terminal width. "
        index += 1
    lines = []
    position = 0
    for index, parts in enumerate(schedule):
        length = 3 * parts + (index % parts)
        lines.append(stream[position : position + length])
        position += length
    pieces = tps_deltas(lines, schedule)
    assert len(pieces) == deltas
    return pieces, {
        "kind": "text_tokens",
        "deltas": deltas,
        "deltaChars": list(TPS_DELTA_CHARS),
        "deltasPerLine": list(TPS_DELTAS_PER_LINE),
        "lines": len(lines),
        "textChars": position,
    }


def stream_events(
    kind: str,
    deltas: int,
    *,
    keyboard: bool = True,
    scroll_back: bool = False,
    resize: bool = False,
    cadence_ms: int = CADENCE_MS,
    lang: str = "rust",
) -> tuple[list[dict[str, object]], dict[str, object] | None]:
    generator: dict[str, object] | None = None
    token_pieces: list[str] | None = None
    if kind == "code_tokens":
        token_pieces, generator = tps_code_deltas(deltas, lang)
    elif kind == "text_tokens":
        token_pieces, generator = tps_text_deltas(deltas)
    events: list[dict[str, object]] = [
        {"atMs": 0, "kind": "agent_start"},
        {"atMs": cadence_ms, "kind": "message_start"},
    ]
    at_ms = cadence_ms * 2
    raw_tool = ""
    if kind == "tool":
        payload = "x" * (deltas * 257)
        raw_tool = json.dumps(
            {"path": "/tmp/rpi-v19-replay.txt", "content": payload},
            separators=(",", ":"),
        )

    for index in range(deltas):
        if kind == "text":
            event = {
                "kind": "text_delta",
                "text": f"Plain streaming sentence {index}. The renderer keeps the final text.\n",
            }
        elif kind == "code":
            if lang == "json":
                # An array: the fence and `[` open it, `]` and the fence close it.
                text = "```json\n[\n" if index == 0 else ""
                line = code_line("json", index)
                if index == deltas - 1:
                    text += line[:-1] + "\n]\n```\n"
                else:
                    text += line + "\n"
            else:
                text = ("```" + lang + "\n" if index == 0 else "") + code_line(lang, index) + "\n"
                if index == deltas - 1:
                    text += "```\n"
            event = {"kind": "text_delta", "text": text}
        elif kind in ("code_tokens", "text_tokens"):
            assert token_pieces is not None
            event = {"kind": "text_delta", "text": token_pieces[index]}
        elif kind == "cjk":
            event = {
                "kind": "text_delta",
                "text": f"第 {index} 段：流式输出保持中文、emoji 🚀 与组合字符 cafe\u0301。\n",
            }
        elif kind == "mermaid":
            if index == 0:
                text = "Before the diagram.\n```mer"
            elif index == 1:
                text = "maid\ngraph TD\n"
            elif index == deltas - 1:
                text = "```\nAfter the diagram.\n"
            else:
                text = f"  N{index}[Step {index}] --> N{index + 1}[Next]\n"
            event = {"kind": "text_delta", "text": text}
        elif kind == "tool":
            start = index * 257
            event = {
                "kind": "tool_call_delta",
                "id": "replay-write",
                "name": "write",
                "text": raw_tool[start : start + 257],
            }
        else:
            raise ValueError(kind)
        event["atMs"] = at_ms
        events.append(event)
        at_ms += cadence_ms

        if keyboard and index == deltas // 2:
            events.append({"atMs": at_ms, "kind": "keyboard_input", "text": "x"})
            at_ms += cadence_ms
        if scroll_back and index == (deltas * 2) // 3:
            events.append({"atMs": at_ms, "kind": "scroll_back", "count": 3})
            at_ms += cadence_ms
        if resize and index == deltas // 2:
            events.append(
                {"atMs": at_ms, "kind": "resize", "columns": 200, "rows": 60}
            )
            at_ms += cadence_ms

    if kind == "tool":
        events.extend(
            [
                {"atMs": at_ms, "kind": "message_end"},
                {
                    "atMs": at_ms + cadence_ms,
                    "kind": "tool_execution_start",
                    "id": "replay-write",
                    "name": "write",
                    "arguments": {},
                },
                {
                    "atMs": at_ms + cadence_ms * 2,
                    "kind": "tool_execution_end",
                    "id": "replay-write",
                    "result": {"content": [{"type": "text", "text": "ok"}]},
                },
            ]
        )
        at_ms += cadence_ms * 2
    else:
        events.append({"atMs": at_ms, "kind": "message_end"})
    events.append({"atMs": at_ms + cadence_ms, "kind": "agent_settled"})
    return events, generator


def png_image(seed: int, size: int = 64) -> str:
    import base64

    state = seed
    raw = bytearray()
    for _row in range(size):
        raw.append(0)
        for _ in range(size):
            for _channel in range(3):
                state = (1103515245 * state + 12345) & 0x7FFFFFFF
                raw.append((state >> 8) & 0xFF)

    def chunk(kind: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + kind
            + data
            + struct.pack(">I", binascii.crc32(kind + data) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0)
    encoded = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 1))
        + chunk(b"IEND", b"")
    )
    return base64.b64encode(encoded).decode("ascii")


def memory_events(model_switch: str | None = None) -> list[dict[str, object]]:
    events: list[dict[str, object]] = [
        {"atMs": 0, "kind": "sample", "name": "startup"},
        {"atMs": CADENCE_MS, "kind": "agent_start"},
        {"atMs": CADENCE_MS * 2, "kind": "message_start"},
        {"atMs": CADENCE_MS * 3, "kind": "text_delta", "text": "memory sample "},
        {"atMs": CADENCE_MS * 4, "kind": "sample", "name": "first-tokenizer"},
        {"atMs": CADENCE_MS * 5, "kind": "text_delta", "text": "streaming"},
        {"atMs": CADENCE_MS * 6, "kind": "sample", "name": "streaming"},
        {"atMs": CADENCE_MS * 7, "kind": "message_end"},
        {"atMs": CADENCE_MS * 8, "kind": "sample", "name": "message-end"},
    ]
    at_ms = CADENCE_MS * 9
    for _ in range(50):
        events.append({"atMs": at_ms, "kind": "wait"})
        at_ms += CADENCE_MS
    events.append({"atMs": at_ms, "kind": "sample", "name": "idle-50"})
    at_ms += CADENCE_MS
    events.extend(
        [
            {"atMs": at_ms, "kind": "new_session"},
            {"atMs": at_ms + CADENCE_MS, "kind": "sample", "name": "new-session"},
            {"atMs": at_ms + CADENCE_MS * 2, "kind": "resume_session"},
            {"atMs": at_ms + CADENCE_MS * 3, "kind": "sample", "name": "resume"},
        ]
    )
    at_ms += CADENCE_MS * 4
    if model_switch:
        events.extend(
            [
                {"atMs": at_ms, "kind": "model_switch", "text": model_switch},
                {"atMs": at_ms + CADENCE_MS, "kind": "sample", "name": "model-switch"},
            ]
        )
    return events


def memory_bundle(
    scenario: str,
    *,
    history: str = "",
    extensions: str = "default",
    provider: str = "custom",
    model: str = "m1",
    model_switch: str | None = None,
    images: int = 0,
) -> dict[str, object]:
    result = bundle(
        scenario,
        "text",
        history=history,
        extensions=extensions,
        provider=provider,
        model=model,
        deltas=1,
    )
    result["suite"] = "memory"
    result["events"] = memory_events(model_switch)
    if images:
        result["imageHistory"] = [png_image(index + 1) for index in range(images)]
    return result


def bundle(
    scenario: str,
    kind: str,
    *,
    history: str = "",
    mode: str = "fullscreen",
    columns: int = 80,
    rows: int = 24,
    deltas: int = 80,
    settings: dict[str, object] | None = None,
    extensions: str = "none",
    provider: str = "custom",
    model: str = "m1",
    scroll_back: bool = False,
    resize: bool = False,
    cadence_ms: int = CADENCE_MS,
    lang: str = "rust",
    record_generator: bool = False,
) -> dict[str, object]:
    events, generator = stream_events(
        kind,
        deltas,
        scroll_back=scroll_back,
        resize=resize,
        cadence_ms=cadence_ms,
        lang=lang,
    )
    result: dict[str, object] = {
        "schema": SCHEMA,
        "scenario": scenario,
        "config": {
            "mode": mode,
            "columns": columns,
            "rows": rows,
            "cadenceMs": cadence_ms,
            "provider": provider,
            "model": model,
        },
        "settings": settings or {},
        "extensions": extensions,
        "history": [history] if history else [],
        "events": events,
    }
    if generator is not None or record_generator:
        # Generation parameters of the V110-00 scenarios (requirements §1.1):
        # copied into the manifest so the delta geometry is recorded with the
        # hashes instead of being inferred from them.
        result["generator"] = {
            "kind": kind,
            "deltas": deltas,
            "cadenceMs": cadence_ms,
            **({"lang": lang} if kind in ("code", "code_tokens") else {}),
            **({"deltaChars": 257} if kind == "tool" else {}),
            **({"linesPerDelta": 1} if kind == "code" else {}),
            **(generator or {}),
        }
    return result


def scenarios() -> list[dict[str, object]]:
    history_1mib = markdown_history(1024 * 1024)
    code_history = markdown_history(256 * 1024, code_heavy=True)
    return [
        bundle("smoke-text-regular", "text", mode="regular", deltas=4),
        bundle("text-regular-new-80", "text", mode="regular"),
        bundle("text-fullscreen-new-80", "text"),
        bundle("text-fullscreen-new-200", "text", columns=200, rows=60),
        bundle("code-fullscreen-1mib-main", "code", history=history_1mib, deltas=240),
        bundle("code-regular-1mib-80", "code", history=history_1mib, mode="regular", deltas=160),
        bundle(
            "code-regular-1mib-200",
            "code",
            history=history_1mib,
            mode="regular",
            columns=200,
            rows=60,
            deltas=120,
        ),
        bundle("cjk-fullscreen-1mib-200", "cjk", history=history_1mib, columns=200, rows=60),
        bundle("mermaid-streaming-fullscreen", "mermaid"),
        bundle(
            "mermaid-off-fullscreen",
            "mermaid",
            settings={"markdown": {"mermaid": "off"}},
        ),
        bundle("long-arguments-fullscreen", "tool", deltas=160),
        bundle(
            "code-fullscreen-history-scroll",
            "code",
            history=code_history,
            deltas=120,
            scroll_back=True,
        ),
        bundle("code-fullscreen-resize", "code", history=code_history, deltas=120, resize=True),
        bundle(
            "text-regular-livetokens-off",
            "text",
            mode="regular",
            settings={"statusLine": {"liveTokens": False}},
        ),
        bundle(
            "text-fullscreen-default-statusline",
            "text",
            extensions="default",
            settings={
                "statusLine": {
                    "type": "items",
                    "items": ["live-total-tokens", "live-output-rate"],
                    "liveTokens": True,
                }
            },
        ),
        bundle("text-fullscreen-cumulative-extension", "text", extensions="cumulative"),
        bundle(
            "text-fullscreen-kimi",
            "text",
            extensions="default",
            provider="kimi-coding",
            model="k3.1-pro",
        ),
        bundle(
            "text-fullscreen-glm",
            "text",
            extensions="default",
            provider="zai",
            model="glm-5.3",
        ),
        # V110-00 (requirements §1.1): 100 tps cadence and language scenarios.
        bundle(
            "code-fullscreen-new-100tps",
            "code_tokens",
            deltas=240,
            cadence_ms=TPS_CADENCE_MS,
            record_generator=True,
        ),
        bundle(
            "code-fullscreen-1mib-100tps",
            "code_tokens",
            history=history_1mib,
            deltas=240,
            cadence_ms=TPS_CADENCE_MS,
            record_generator=True,
        ),
        bundle(
            "text-fullscreen-new-100tps",
            "text_tokens",
            deltas=1200,
            cadence_ms=TPS_CADENCE_MS,
            record_generator=True,
        ),
        bundle(
            "long-arguments-fullscreen-100tps",
            "tool",
            deltas=160,
            cadence_ms=TPS_CADENCE_MS,
            record_generator=True,
        ),
        *(
            bundle(
                f"code-fullscreen-lang-{lang}-240",
                "code",
                deltas=240,
                lang=lang,
                record_generator=True,
            )
            for lang in ("rust", "typescript", "python", "bash", "json")
        ),
        memory_bundle("memory-empty-default"),
        memory_bundle("memory-empty-no-extensions", extensions="none"),
        memory_bundle("memory-long-default", history=history_1mib),
        memory_bundle("memory-long-no-extensions", history=history_1mib, extensions="none"),
        memory_bundle(
            "memory-kimi-switch-glm",
            provider="kimi-coding",
            model="k3.1-pro",
            model_switch="zai/glm-5.3",
        ),
        memory_bundle(
            "memory-glm-switch-kimi",
            provider="zai",
            model="glm-5.3",
            model_switch="kimi-coding/k3.1-pro",
        ),
        memory_bundle("memory-png-over-budget", images=40),
    ]


def render(bundle_value: dict[str, object]) -> bytes:
    return (json.dumps(bundle_value, ensure_ascii=False, separators=(",", ":")) + "\n").encode(
        "utf-8"
    )


def expected_files(output: Path) -> dict[str, bytes]:
    return {f"{item['scenario']}.json": render(item) for item in scenarios()}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    output = args.output.resolve()
    expected = expected_files(output)
    suite_by_name = {
        f"{item['scenario']}.json": item.get("suite", "cpu") for item in scenarios()
    }
    generators = {
        f"{item['scenario']}.json": item["generator"]
        for item in scenarios()
        if "generator" in item
    }
    manifest = {
        "schema": "rpi-v19-benchmark-inputs-v1",
        "bundles": {
            name: {
                "sha256": sha256(data),
                "bytes": len(data),
                "suite": suite_by_name[name],
                **({"generator": generators[name]} if name in generators else {}),
            }
            for name, data in sorted(expected.items())
        },
    }
    manifest_bytes = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()
    expected["manifest.json"] = manifest_bytes

    if args.check:
        failures = []
        for name, data in expected.items():
            path = output / name
            if not path.is_file() or path.read_bytes() != data:
                failures.append(name)
        actual = {path.name for path in output.glob("*.json")} if output.is_dir() else set()
        for name in sorted(actual - set(expected)):
            failures.append(f"unexpected:{name}")
        if failures:
            print("stale replay inputs: " + ", ".join(failures), file=sys.stderr)
            return 1
        print(f"ok: {len(expected) - 1} replay bundles and manifest are current")
        return 0

    output.mkdir(parents=True, exist_ok=True)
    for path in output.glob("*.json"):
        if path.name not in expected:
            print(f"refusing to remove unexpected file {path}", file=sys.stderr)
            return 1
    for name, data in expected.items():
        (output / name).write_bytes(data)
    print(f"generated {len(expected) - 1} replay bundles in {output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
