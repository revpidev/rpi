#!/usr/bin/env python3
"""Safe disk reclamation for local rpi development workspaces.

Dry-run by default: reports reclaimable bytes across:
  1. Stale hashed artifacts under rpi/target/{debug,release}/{deps,build,incremental}
     older than --target-days (always preserving the newest artifact per prefix
     and top-level binaries/.so files).
  2. Aged subagent artifacts under <workspace>/.rpi/subagents/artifacts and
     <repo>/.rpi/subagents/artifacts older than --artifact-days (preserving
     handoffs/, worktree-diffs/, and *.patch files).
  3. Stale test scratch directories in /tmp owned by the current user older
     than --tmp-hours.
  4. Optional --prune-cache-targets: temporary Cargo target/ build trees under
     ../.v19-cache/ (preserving baseline/candidate/oracle evidence and pwsh).

Pass --apply to delete the reported entries.
"""

from __future__ import annotations

import argparse
import os
import shutil
import sys
import time
from collections import defaultdict
from pathlib import Path

RETAINED_ARTIFACT_DIRS = {"handoffs", "worktree-diffs"}
CACHE_TARGET_PATTERNS = (
    "msrv-target",
    "stable-target",
    "target",
)
TMP_PREFIXES = (
    "rpi-",
    "live-sqlite-",
    "sqlite-benchmark-",
    "sqlite-group-benchmark-",
    "sqlite-document-group-benchmark-",
    "task-migrations-",
    "durable-accept-",
)


def entry_size(path: Path) -> int:
    try:
        st = path.lstat()
    except OSError:
        return 0
    if not path.is_dir() or path.is_symlink():
        return st.st_size
    total = 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for name in files:
            try:
                total += os.lstat(os.path.join(root, name)).st_size
            except OSError:
                pass
    return total


def format_bytes(num: int) -> str:
    value = float(num)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024.0 or unit == "TiB":
            return f"{value:.2f} {unit}"
        value /= 1024.0
    return f"{num} B"


def artifact_group_key(path: Path) -> str:
    """Group hashed Cargo artifacts by (crate source path from .d if present, prefix, ext).

    Multiple workspace crates share the binary name `integration` (`tests/integration/main.rs`),
    so grouping by filename prefix alone would falsely treat different crates' test binaries as
    duplicates of one another. Reading the sibling `.d` depfile disambiguates them by source.
    """
    name = path.name
    stem = name
    ext = ""
    if "." in name:
        stem, ext = name.rsplit(".", 1)
        ext = "." + ext
    if "-" in stem:
        prefix, suffix = stem.rsplit("-", 1)
        if len(suffix) >= 8 and all(c in "0123456789abcdef" for c in suffix):
            depfile = path.parent / f"{stem}.d"
            source_hint = ""
            if depfile.is_file():
                try:
                    first_line = depfile.read_text(errors="ignore").splitlines()[0]
                    if ":" in first_line:
                        deps = first_line.split(":", 1)[1].strip().split()
                        if deps:
                            source_hint = deps[0]
                except (OSError, IndexError):
                    pass
            return f"{source_hint}|{prefix}{ext}"
    return name


def newest_mtime(path: Path) -> float:
    """Return the most recent mtime among `path` and any files inside it."""
    try:
        newest = path.lstat().st_mtime
    except OSError:
        return 0.0
    if not path.is_dir() or path.is_symlink():
        return newest
    for root, _dirs, files in os.walk(path, followlinks=False):
        try:
            newest = max(newest, os.lstat(root).st_mtime)
        except OSError:
            pass
        for name in files:
            try:
                newest = max(newest, os.lstat(os.path.join(root, name)).st_mtime)
            except OSError:
                pass
    return newest


def collect_stale_target_entries(target_root: Path, cutoff: float) -> list[Path]:
    stale: list[Path] = []
    if not target_root.is_dir():
        return stale

    for profile in ("debug", "release"):
        pdir = target_root / profile
        if not pdir.is_dir():
            continue

        # deps/: keep the newest copy of each (source, prefix, ext), prune older
        # copies past cutoff.
        deps = pdir / "deps"
        if deps.is_dir():
            groups: dict[str, list[tuple[float, Path]]] = defaultdict(list)
            for item in deps.iterdir():
                try:
                    mtime = item.lstat().st_mtime
                except OSError:
                    continue
                groups[artifact_group_key(item)].append((mtime, item))
            for items in groups.values():
                items.sort(key=lambda pair: pair[0], reverse=True)
                for mtime, path in items[1:]:
                    if mtime < cutoff:
                        stale.append(path)

        # build/: Cargo keeps TWO active directories per build-script crate:
        # one holding the compiled build-script binary ("bin") and one holding
        # its `out/`/`output` artifacts ("out"). Key by `(prefix, kind)` so
        # both active directories are always retained.
        bdir = pdir / "build"
        if bdir.is_dir():
            groups_dir: dict[tuple[str, str], list[tuple[float, Path]]] = defaultdict(list)
            for item in bdir.iterdir():
                if not item.is_dir():
                    continue
                mtime = newest_mtime(item)
                prefix = item.name.rsplit("-", 1)[0] if "-" in item.name else item.name
                kind = "out" if ((item / "out").is_dir() or (item / "output").is_file()) else "bin"
                groups_dir[(prefix, kind)].append((mtime, item))
            for items in groups_dir.values():
                items.sort(key=lambda pair: pair[0], reverse=True)
                for mtime, path in items[1:]:
                    if mtime < cutoff:
                        stale.append(path)

        # incremental/: prune directories whose newest file is older than cutoff
        # (never group `integration-*` across crates by prefix).
        idir = pdir / "incremental"
        if idir.is_dir():
            for item in idir.iterdir():
                if not item.is_dir():
                    continue
                if newest_mtime(item) < cutoff:
                    stale.append(item)

    return stale


def collect_old_artifacts(artifacts_dir: Path, cutoff: float) -> list[Path]:
    stale: list[Path] = []
    if not artifacts_dir.is_dir():
        return stale
    for item in artifacts_dir.iterdir():
        name = item.name
        if name == ".last-cleanup" or name.endswith(".patch"):
            continue
        if item.is_dir() and name in RETAINED_ARTIFACT_DIRS:
            continue
        try:
            if item.lstat().st_mtime < cutoff:
                stale.append(item)
        except OSError:
            continue
    return stale


def collect_tmp_entries(tmp_dir: Path, cutoff: float) -> list[Path]:
    stale: list[Path] = []
    if not tmp_dir.is_dir():
        return stale
    uid = os.getuid()
    for item in tmp_dir.iterdir():
        if not item.name.startswith(TMP_PREFIXES):
            continue
        try:
            st = item.lstat()
        except OSError:
            continue
        if st.st_uid != uid:
            continue
        if st.st_mtime < cutoff:
            stale.append(item)
    return stale


def collect_cache_targets(cache_root: Path) -> list[Path]:
    stale: list[Path] = []
    if not cache_root.is_dir():
        return stale
    for root, dirs, _files in os.walk(cache_root, followlinks=False):
        rpath = Path(root)
        # Never descend into retained target dirs we already selected.
        for dname in list(dirs):
            if dname in CACHE_TARGET_PATTERNS:
                cand = rpath / dname
                if (cand / "CACHEDIR.TAG").is_file() or (cand / "debug").is_dir() or (cand / "release").is_dir():
                    stale.append(cand)
                    dirs.remove(dname)
    return stale


def remove_path(path: Path) -> None:
    if path.is_symlink() or not path.is_dir():
        path.unlink(missing_ok=True)
    else:
        shutil.rmtree(path, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true", help="Delete reported paths (default is dry-run)")
    parser.add_argument("--target-days", type=float, default=7.0, help="Age threshold in days for stale target/ hashes (default: 7)")
    parser.add_argument("--artifact-days", type=float, default=7.0, help="Age threshold in days for subagent artifacts (default: 7)")
    parser.add_argument("--tmp-hours", type=float, default=24.0, help="Age threshold in hours for user /tmp test scratch (default: 24)")
    parser.add_argument("--prune-cache-targets", action="store_true", help="Also remove temporary Cargo target/ trees inside ../.v19-cache/")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    workspace_root = repo_root.parent
    now = time.time()

    buckets: list[tuple[str, list[Path]]] = [
        ("stale target/ hashes", collect_stale_target_entries(repo_root / "target", now - args.target_days * 86400.0)),
        ("workspace .rpi/subagents/artifacts", collect_old_artifacts(workspace_root / ".rpi/subagents/artifacts", now - args.artifact_days * 86400.0)),
        ("repo .rpi/subagents/artifacts", collect_old_artifacts(repo_root / ".rpi/subagents/artifacts", now - args.artifact_days * 86400.0)),
        ("/tmp test scratch", collect_tmp_entries(Path(os.environ.get("TMPDIR", "/tmp")), now - args.tmp_hours * 3600.0)),
    ]
    if args.prune_cache_targets:
        buckets.append((".v19-cache temporary targets", collect_cache_targets(workspace_root / ".v19-cache")))

    grand_count = 0
    grand_bytes = 0
    mode = "APPLY" if args.apply else "DRY-RUN"
    print(f"clean-workspace-disk.py ({mode})")
    for label, paths in buckets:
        bucket_bytes = sum(entry_size(p) for p in paths)
        grand_count += len(paths)
        grand_bytes += bucket_bytes
        print(f"  {label:36s}: {len(paths):5d} entries  {format_bytes(bucket_bytes)}")
        if args.apply:
            for p in paths:
                remove_path(p)

    action = "Reclaimed" if args.apply else "Reclaimable"
    print(f"Total {action}: {grand_count} entries, {format_bytes(grand_bytes)}")
    if not args.apply and grand_count > 0:
        print("Re-run with --apply to delete these entries.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
