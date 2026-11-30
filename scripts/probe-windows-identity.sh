#!/usr/bin/env bash
# Cross-target compile probe for the Windows file-identity shim of
# crates/rpi-durable/src/env/node_watch.rs (KI-02, V110-02 FR-F R10).
#
# The shim replaced the nightly-only `MetadataExt::file_index()` with a
# `GetFileInformationByHandle` call built on stable `std`. The full
# `cargo check --target x86_64-pc-windows-gnu -p rpi-durable` cannot run on a
# host without a Windows C toolchain (dependency build scripts such as
# zstd-sys need a cross compiler), so this probe extracts the self-contained
# `windows_identity` module verbatim and type-checks it alone for the Windows
# target with a toolchain that has the target's std installed. It does not
# link or run anything; the runtime behaviour stays pending maintainer
# verification on a Windows machine (the V19-09 rule).
#
# Usage: bash scripts/probe-windows-identity.sh
# Exit: 0 when the module type-checks for x86_64-pc-windows-gnu, 1 otherwise.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
src="$root/crates/rpi-durable/src/env/node_watch.rs"
target=x86_64-pc-windows-gnu
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

# Extract between the markers (exclusive), dropping the `#[cfg(windows)]`
# line so the module is unconditionally compiled for the probe.
awk '
  /\/\/ BEGIN windows_identity/ { grab = 1; next }
  /\/\/ END windows_identity/ { grab = 0 }
  grab { print }
' "$src" | sed '1{/^#\[cfg(windows)\]$/d;}' > "$out/windows_identity.rs"
test -s "$out/windows_identity.rs" || { echo "probe: module not found" >&2; exit 1; }
# The extracted text is the `mod windows_identity { ... }` item itself; at
# the crate root its `pub(super)` is crate-visible, so a root-level reference
# type-checks the signature and the body.
{
  echo '#![allow(dead_code)]'
  cat "$out/windows_identity.rs"
  echo 'const _: fn(&std::path::Path) -> Option<(u64, u64)> = windows_identity::file_identity;'
} > "$out/probe.rs"

# Find a toolchain whose rustlib carries the target's std.
candidates=()
[ -n "${RUSTUP_HOME:-}" ] && candidates+=("$RUSTUP_HOME")
candidates+=("$HOME/.rustup" "/usr/local/rust/rustup")
for home in "${candidates[@]}"; do
  [ -d "$home/toolchains" ] || continue
  for tc in "$home"/toolchains/*; do
    [ -d "$tc/lib/rustlib/$target/lib" ] || continue
    if ls "$tc/lib/rustlib/$target/lib"/libstd-*.rlib >/dev/null 2>&1; then
      RUSTUP_HOME="$home" "$tc/bin/rustc" --edition 2024 --crate-type lib \
        --emit=metadata --target "$target" -o "$out/probe.rmeta" "$out/probe.rs"
      echo "probe: windows_identity type-checks for $target ($tc)"
      exit 0
    fi
  done
done
echo "probe: no toolchain with $target std installed (rustup target add $target)" >&2
exit 1
