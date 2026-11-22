#!/usr/bin/env bash
# Gate G9 (SPEC §10.5): graph and surface checks for the next/ workspace.
# Read-only: cargo metadata, cargo tree, jq, grep, awk. Runs from Git Bash or Linux.
set -euo pipefail
cd "$(dirname "$0")/.."
export LC_ALL=C

FAILED=0
LIBS=(rt net term find proc agent libharness)

command -v jq >/dev/null 2>&1 || { echo "FAIL: setup: jq is not on PATH"; exit 1; }
META=$(cargo metadata --format-version 1 --no-deps) || { echo "FAIL: setup: cargo metadata failed"; exit 1; }
# Every crates/<name>/src directory (testkit included; checks skip it where noted).
mapfile -t SRC_DIRS < <(find crates -mindepth 2 -maxdepth 2 -type d -name src | sort)

# Print "ok: <check>", or one "FAIL: <check>: <line>" per offending line.
report() {
  local name=$1 offending line
  offending=$(sed '/^$/d' <<<"$2")
  if [[ -z $offending ]]; then
    echo "ok: $name"
    return 0
  fi
  while IFS= read -r line; do
    if [[ -n $line ]]; then echo "FAIL: $name: $line"; fi
  done <<<"$offending"
  FAILED=1
}

sorted() { sed '/^$/d' | sort; }

# Matching lines of the given files (awk ERE), skipping everything after a
# line that is exactly `#[cfg(test)]` in the same file: the test-module approximation of G9.
scan_non_test() {
  local pat=$1
  shift
  [[ $# -gt 0 ]] || return 0
  awk -v pat="$pat" '
    FNR == 1 { in_test = 0 }
    /^#\[cfg\(test\)\]/ { in_test = 1 }
    !in_test && $0 ~ pat { printf "%s:%d: %s\n", FILENAME, FNR, $0 }
  ' "$@"
}

# Rust sources of the given crates' src/ trees, minus any tests/ directory.
lib_files() {
  local c
  for c in "$@"; do
    find "crates/$c/src" -name '*.rs' 2>/dev/null || true
  done | { grep -v '/tests/' || true; }
}

# §B.2 "Invariants": no library depends on the bin `harness`, in any kind.
check_no_dep_on_bin() {
  local hits
  hits=$(jq -r '.packages[] | select(.source == null and .name != "harness") | .name as $p
    | .dependencies[] | select(.name == "harness") | "\($p) depends on harness (\(.kind // "normal"))"' <<<"$META")
  report "check 1: no library depends on the harness bin (SPEC §B.2)" "$hits"
}

# §B.2 crate graph table: normal+build workspace edges are exactly the table;
# dev edges are testkit, plus agent -> net with feature `testing`.
check_edges() {
  declare -A expect=(
    [harness-rt]="" [harness-net]="harness-rt" [harness-term]="harness-rt"
    [harness-find]="" [harness-proc]="harness-rt"
    [harness-agent]="harness-net harness-proc harness-rt harness-find"
    [libharness]="harness-rt harness-net harness-term harness-find harness-proc harness-agent"
    [harness]="libharness harness-rt" [testkit]=""
  )
  local pkg dep want="" ws known actual have diffs
  for pkg in "${!expect[@]}"; do
    for dep in ${expect[$pkg]}; do want+="$pkg $dep"$'\n'; done
  done
  ws=$(jq -r '.packages[] | select(.source == null) | .name' <<<"$META" | sorted)
  known=$(printf '%s\n' "${!expect[@]}" | sorted)
  diffs=$(comm -3 <(printf '%s\n' "$ws") <(printf '%s\n' "$known") | tr -d '\t' | sed '/^$/d;s/^/package set differs from SPEC §B.2: /')
  # One row per workspace edge: "<pkg> <kind> <dep> <features,...>".
  actual=$(jq -r '.packages | map(select(.source == null)) as $ws
    | ($ws | map(.name)) as $names
    | $ws[] as $p | $p.dependencies[] | select(.name as $d | $names | any(. == $d))
    | "\($p.name) \(.kind // "normal") \(.name) \((.features // []) | join(","))"' <<<"$META")
  have=$(awk '$2 != "dev" { print $1, $3 }' <<<"$actual")
  diffs+=$'\n'$(comm -23 <(printf '%s\n' "$want" | sorted) <(printf '%s\n' "$have" | sorted) | sed '/^$/d;s/^/missing edge: /')
  diffs+=$'\n'$(comm -13 <(printf '%s\n' "$want" | sorted) <(printf '%s\n' "$have" | sorted) | sed '/^$/d;s/^/unexpected edge: /')
  diffs+=$'\n'$(awk '$2 == "dev" && $3 != "testkit" && !($1 == "harness-agent" && $3 == "harness-net" && $4 ~ /testing/) \
    { print "dev-dependency not allowed by SPEC §B.2: " $1 " -> " $3 }' <<<"$actual")
  report "check 2: workspace edges match SPEC §B.2" "$diffs"
}

# §B.2 invariant: the normal-dependency closure of one package, all targets, is exactly `want`.
check_tree_closure() {
  local name=$1 pkg=$2 flags=$3 want=$4 got
  got=$(cargo tree -p "$pkg" -e normal $flags --target all --prefix none | awk 'NF { print $1 }' | sort -u) \
    || got="(cargo tree failed)"
  report "$name" "$(if [[ $got != "$want" ]]; then echo "closure is [$(echo $got)], want [$(echo $want)]"; fi)"
}

check_os_free() {
  check_tree_closure "check 3a: find has no OS dependency (SPEC §B.2)" harness-find "" \
    "$(printf 'harness-find\nmemchr')"
  check_tree_closure "check 3b: term::edit (no tty feature) has no OS dependency (SPEC §B.2)" \
    harness-term "--no-default-features" "$(printf 'harness-term\nmemchr')"
}

# §B.2 / §D.3: no thread creation in library src, except rt::work* (Linux/Android).
check_no_thread_spawn() {
  local files=() hits
  mapfile -t files < <(lib_files "${LIBS[@]}" | { grep -v 'crates/rt/src/.*work' || true; })
  hits=$(scan_non_test 'thread::(spawn|Builder)' "${files[@]}")
  report "check 4: no thread::spawn or thread::Builder outside rt::work (SPEC §B.2, §D.3)" "$hits"
}

# §B.2 invariant: no block_on call in libraries. rt is skipped: it defines block_on.
check_no_block_on() {
  local files=() hits
  mapfile -t files < <(lib_files net term find proc agent libharness)
  hits=$(scan_non_test 'block_on[(]' "${files[@]}")
  report "check 5: no block_on call inside libraries (SPEC §B.2)" "$hits"
}

# §C.7: the CLI uses public items only; no #[doc(hidden)] anywhere in crates/*/src.
check_no_doc_hidden() {
  local hits
  hits=$(grep -rnF '#[doc(hidden)]' "${SRC_DIRS[@]}" || true)
  report "check 6: no #[doc(hidden)] in crates/*/src (SPEC §C.7)" "$hits"
}

# §C: the only `pub trait`s are the three custom traits plus WaitObject and its private Sealed (§C.1).
check_custom_traits() {
  local dirs=() d line name extra=""
  for d in "${SRC_DIRS[@]}"; do
    if [[ $d != crates/testkit/src ]]; then dirs+=("$d"); fi
  done
  while IFS= read -r line; do
    [[ -z $line ]] && continue
    name=${line##* }
    case $name in
      Transport|Provider|Tool|WaitObject|Sealed) ;;
      *) extra+="unlisted custom trait $name at $line"$'\n' ;;
    esac
  done < <(grep -rnoE 'pub( unsafe)? trait [A-Za-z_][A-Za-z0-9_]*' "${dirs[@]}" || true)
  report "check 7: every custom trait is listed in SPEC §C" "$extra"
}

# Informational only (Phase 0 todo!() census, SPEC §10.2): never fails.
check_todo_census() {
  local dir n crate
  for dir in "${SRC_DIRS[@]}"; do
    crate=${dir%/src}
    crate=${crate#crates/}
    n=$(grep -rF 'todo!(' "$dir" | wc -l) || true
    echo "info: todo!( census: $crate $n"
  done
}

check_no_dep_on_bin
check_edges
check_os_free
check_no_thread_spawn
check_no_block_on
check_no_doc_hidden
check_custom_traits
check_todo_census

exit "$FAILED"
