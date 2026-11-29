#!/usr/bin/env python3
"""Memory and mapping report for a V19-00 memory suite (V110-00 template).

Reads the `suite-report.json` of `run_suite.py --suite memory` and writes one
Markdown table and one JSON document: every scenario x sampling point x
process with VIRT/RES/SHR (top), VmSize/VmRSS/VmHWM/RssAnon/RssFile/RssShmem
(status), PSS/private/shared (smaps_rollup) and the mapping summary grouped by
path + permissions, read-only executable mappings listed first. Parent and
child processes stay separate; SHR is never added to RES.
"""

from __future__ import annotations

import argparse
import json
import sys
from collections import defaultdict
from pathlib import Path

MAPPING_CLASSES = ("r-x", "r--", "rw-", "---p")


def is_code(mapping: dict[str, object]) -> bool:
    permissions = str(mapping["permissions"])
    return permissions.startswith("r") and "x" in permissions


def mapping_summary(mappings: list[dict[str, object]], limit: int) -> dict[str, object]:
    grouped: dict[tuple[str, str], dict[str, int]] = defaultdict(
        lambda: {"rssKib": 0, "sharedKib": 0, "privateKib": 0, "segments": 0}
    )
    for mapping in mappings:
        key = (str(mapping["path"]), str(mapping["permissions"]))
        for field in ("rssKib", "sharedKib", "privateKib"):
            grouped[key][field] += int(mapping.get(field, 0))
        grouped[key]["segments"] += 1
    code = sorted(
        (
            {"path": key[0], "permissions": key[1], **values}
            for key, values in grouped.items()
            if key[1].startswith("r") and "x" in key[1]
        ),
        key=lambda item: -item["rssKib"],
    )
    classes = defaultdict(lambda: {"mappings": 0, "rssKib": 0, "sharedKib": 0})
    for mapping in mappings:
        permissions = str(mapping["permissions"])
        name = next((prefix for prefix in MAPPING_CLASSES if permissions.startswith(prefix)), permissions[:3])
        classes[name]["mappings"] += 1
        classes[name]["rssKib"] += int(mapping.get("rssKib", 0))
        classes[name]["sharedKib"] += int(mapping.get("sharedKib", 0))
    return {
        "readOnlyCode": code[:limit],
        "readOnlyCodeCount": len(code),
        "readOnlyCodeRssKib": sum(item["rssKib"] for item in code),
        "readOnlyCodeSharedKib": sum(item["sharedKib"] for item in code),
        "byPermissionClass": dict(classes),
        "totalMappings": len(mappings),
    }


def build(suite_path: Path, limit: int) -> dict[str, object]:
    suite = json.loads(suite_path.read_text())
    if suite.get("suite") != "memory":
        raise ValueError(f"not a memory suite report: {suite_path}")
    rows = []
    for report in suite["reports"]:
        for sample in report.get("memorySamples", []):
            for index, process in enumerate(sample["processes"]):
                summary = json.loads(Path(process["summary"]).read_text())
                status = process["status"]
                rollup = process["smapsRollup"]
                top = process["top"]
                rows.append(
                    {
                        "scenario": report["scenario"],
                        "label": sample["label"],
                        "role": "main" if index == 0 else "child",
                        "pid": process["pid"],
                        "virtKib": top["virtKib"],
                        "resKib": top["resKib"],
                        "shrKib": top["shrKib"],
                        "vmSizeKib": status.get("VmSize"),
                        "vmRssKib": status.get("VmRSS"),
                        "vmHwmKib": status.get("VmHWM"),
                        "rssAnonKib": status.get("RssAnon"),
                        "rssFileKib": status.get("RssFile"),
                        "rssShmemKib": status.get("RssShmem"),
                        "pssKib": rollup.get("Pss"),
                        "privateKib": (rollup.get("Private_Clean") or 0) + (rollup.get("Private_Dirty") or 0),
                        "sharedKib": (rollup.get("Shared_Clean") or 0) + (rollup.get("Shared_Dirty") or 0),
                        "threads": status.get("Threads"),
                        "mappings": mapping_summary(summary["mappings"], limit),
                        "summary": process["summary"],
                    }
                )
    return {
        "schema": "rpi-v110-memory-report-v1",
        "suiteReport": str(suite_path),
        "hardware": suite.get("hardware"),
        "rust": suite.get("rust"),
        "binarySha256": suite.get("binarySha256"),
        "cargoLockSha256": suite.get("cargoLockSha256"),
        "arena": suite.get("arena"),
        "rows": rows,
        "note": "Facts only. Values are KiB; parent and child processes are separate rows; SHR is never added to RES. Code-page deltas between two builds are judged by codepage_pairs.py, not by this report.",
    }


def kib(value: object) -> str:
    return "-" if value is None else f"{int(value)}"


def render(document: dict[str, object]) -> str:
    lines = [
        f"memory suite: {document['suiteReport']}",
        f"binary: {document['binarySha256']}  arena: {document['arena'] or 'default'}",
        "",
        "VIRT/RES/SHR = top; status = /proc/<pid>/status; rollup = smaps_rollup (all KiB)",
        "",
        "| scenario | label | role | VIRT | RES | SHR | VmSize | VmRSS | VmHWM | RssAnon | RssFile | RssShmem | PSS | private | shared | r-x mappings | r-x RSS | r-x shared |",
        "|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for row in document["rows"]:
        mappings = row["mappings"]
        lines.append(
            f"| {row['scenario']} | {row['label']} | {row['role']} {row['pid']} | "
            f"{row['virtKib']:.0f} | {row['resKib']:.0f} | {row['shrKib']:.0f} | "
            + " | ".join(
                kib(row[field]) for field in ("vmSizeKib", "vmRssKib", "vmHwmKib", "rssAnonKib", "rssFileKib", "rssShmemKib", "pssKib", "privateKib", "sharedKib")
            )
            + f" | {mappings['readOnlyCodeCount']} | {mappings['readOnlyCodeRssKib']} | {mappings['readOnlyCodeSharedKib']} |"
        )
    lines.append("")
    lines.append("Read-only executable mappings (top entries by RSS; the rpi binary and the statusline cdylib carry the code-page budget):")
    lines.append("")
    lines.append("| scenario | label | role | path | perms | RSS KiB | shared KiB | private KiB | segments |")
    lines.append("|---|---|---|---|---|---:|---:|---:|---:|")
    for row in document["rows"]:
        for mapping in row["mappings"]["readOnlyCode"]:
            lines.append(
                f"| {row['scenario']} | {row['label']} | {row['role']} | {mapping['path']} | {mapping['permissions']} | {mapping['rssKib']} | {mapping['sharedKib']} | {mapping['privateKib']} | {mapping['segments']} |"
            )
    lines.append("")
    lines.append("Mapping classes per process (mappings / RSS KiB / shared KiB):")
    lines.append("")
    for row in document["rows"]:
        classes = "; ".join(
            f"{name} {values['mappings']}/{values['rssKib']}/{values['sharedKib']}"
            for name, values in sorted(row["mappings"]["byPermissionClass"].items())
        )
        lines.append(f"- {row['scenario']} / {row['label']} / {row['role']} {row['pid']}: {classes}")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite-report", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="Markdown report path")
    parser.add_argument("--json-output", type=Path)
    parser.add_argument("--limit", type=int, default=12, help="read-only code mappings listed per row")
    args = parser.parse_args()
    try:
        document = build(args.suite_report, args.limit)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(render(document))
        json_path = args.json_output or args.output.with_suffix(".json")
        json_path.write_text(json.dumps(document, indent=2) + "\n")
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    print(f"ok: {len(document['rows'])} process rows; report: {args.output}; json: {json_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
