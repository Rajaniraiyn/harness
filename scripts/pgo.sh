#!/usr/bin/env bash
# Profile-guided release build of `harness` (`mise run build-pgo`; `NIGHTLY=1`
# for the build-min lane on top; `FEATURES=winsock` for the Winsock stack).
# Steps: instrumented build of the binary and examples/pgo-train (in a target
# directory of its own), a training run, `llvm-profdata merge`, then the
# optimized build.
#
# Output: <target>/<host>/release/harness(.exe), <target> being
# $CARGO_TARGET_DIR or ./target. Profiles and the instrumented build:
# <target>/pgo/.
set -euo pipefail

cd "$(dirname "$0")/.."
toolchain=${NIGHTLY:+nightly}
toolchain=${toolchain:-stable}
host=$(rustc "+$toolchain" -vV | sed -n 's/^host: //p')
sysroot=$(rustc "+$toolchain" --print sysroot)
profdata="$sysroot/lib/rustlib/$host/bin/llvm-profdata"
[ -x "$profdata" ] || [ -x "$profdata.exe" ] || {
  echo "llvm-profdata missing: rustup +$toolchain component add llvm-tools" >&2
  exit 1
}

target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target"
target=$(cd "$target" && (pwd -W 2>/dev/null || pwd))
pgo="$target/pgo"
rm -rf "$pgo"
mkdir -p "$pgo/raw"

# Shared flags: the same for both builds so function hashes line up.
base=()
build=(--release --target "$host")
# FEATURES="winsock": the same pipeline for that stack.
[ -n "${FEATURES:-}" ] && build+=(--features "$FEATURES")
if [ -n "${NIGHTLY:-}" ]; then
  base+=(-Zlocation-detail=none)
  # As `mise run build-min` (optimize_for_size breaks std on Windows, 1.102).
  build+=(-Zbuild-std=std,panic_abort)
fi

# Flags go encoded (0x1f-separated): paths with spaces stay whole, and an
# inherited CARGO_ENCODED_RUSTFLAGS cannot silently replace them.
flags() {
  local IFS=$'\x1f'
  echo "$*"
}
unset RUSTFLAGS

echo "== instrumented build"
CARGO_TARGET_DIR="$pgo/target" \
  CARGO_ENCODED_RUSTFLAGS=$(flags "${base[@]}" "-Cprofile-generate=$pgo/raw" -Cllvm-args=-vp-counters-per-site=8) \
  cargo "+$toolchain" build "${build[@]}" --bin harness --example pgo-train

echo "== training"
"$pgo/target/$host/release/examples/pgo-train"

echo "== merge"
"$profdata" merge -o "$pgo/harness.profdata" "$pgo"/raw/*.profraw

echo "== optimized build"
# shellcheck disable=SC2086 # PGO_LLVM_ARGS: extra flags, split on purpose.
CARGO_TARGET_DIR="$target" \
  CARGO_ENCODED_RUSTFLAGS=$(flags "${base[@]}" "-Cprofile-use=$pgo/harness.profdata" -Cllvm-args=-pgo-warn-missing-function=false ${PGO_LLVM_ARGS:-}) \
  cargo "+$toolchain" build "${build[@]}" --bin harness --example pgo-train 2>&1 | tee "$pgo/use.log"

# Profiles match functions by symbol and control-flow hash: a mismatch means
# the training build differed from this one and that profile was dropped.
mismatches=$(grep -c "control flow change\|hash mismatch" "$pgo/use.log" || true)
echo "profile hash mismatches: $mismatches"
ls -l "$target/$host/release/harness"*
