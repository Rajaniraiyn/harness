#!/usr/bin/env bash
# Gate G9 (SPEC §10.5): the package graph and the library / CLI surface rules.
# Read-only: cargo metadata, jq, grep, awk. Runs from Git Bash or Linux.
#
#   bash scripts/check-graph.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export LC_ALL=C

FAILED=0
command -v jq >/dev/null 2>&1 || { echo "FAIL: setup: jq is not on PATH"; exit 1; }
# jq on Windows writes CRLF: every jq result goes through nocr.
nocr() { tr -d '\r'; }
META=$(cargo metadata --format-version 1 --no-deps | nocr)

# The library side: the SDK root and its modules, plus the internal packages.
LIB=(src/lib.rs src/agent src/proc.rs crates/rt/src crates/net/src)
# The CLI side: the binary root and its own modules.
CLI=(src/main.rs src/cli)

# Print "ok: <check>", or one "FAIL: <check>: <line>" per offending line.
report() {
  local name=$1 offending
  offending=$(sed '/^$/d' <<<"$2")
  if [[ -z $offending ]]; then
    echo "ok: $name"
    return
  fi
  sed "s|^|FAIL: $name: |" <<<"$offending"
  FAILED=1
}

# Rust files under the given paths.
files() { find "$@" -name '*.rs' 2>/dev/null | sort; }

# Lines matching an ERE, outside `#[cfg(test)]` modules (everything after a line that is
# `#[cfg(test)]` at any indentation counts as test code) and outside `//` comments.
scan() {
  local pat=$1
  shift
  awk -v pat="$pat" '
    FNR == 1 { in_test = 0 }
    /^[[:space:]]*#\[cfg\(test\)\]/ { in_test = 1 }
    !in_test && $0 !~ /^[[:space:]]*\/\// && $0 ~ pat { printf "%s:%d: %s\n", FILENAME, FNR, $0 }
  ' $(files "$@")
}

# §B.2: the workspace edges (normal + build) are exactly the graph; dev edges are testkit
# plus net with `testing` (from harness, and from net itself so its integration tests see
# MockTransport).
check_edges() {
  local want have diffs
  want=$(printf '%s\n' "harness net" "harness rt" "net rt" | sort)
  have=$(jq -r '.packages | map(select(.source == null)) as $ws | ($ws | map(.name)) as $names
    | $ws[] as $p | $p.dependencies[] | select(.name as $d | $names | any(. == $d))
    | select(.kind != "dev") | "\($p.name) \(.name)"' <<<"$META" | nocr | sort -u)
  diffs=$(comm -3 <(echo "$want") <(echo "$have") | sed 's/^\t/unexpected edge: /;t;s/^/missing edge: /')
  diffs+=$'\n'$(jq -r '.packages | map(select(.source == null)) as $ws | ($ws | map(.name)) as $names
    | $ws[] as $p | $p.dependencies[] | select(.kind == "dev") | select(.name as $d | $names | any(. == $d))
    | select(.name != "testkit" and (($p.name != "harness" and $p.name != "net") or .name != "net" or (.features | index("testing")) == null))
    | "dev edge not allowed: \($p.name) -> \(.name)"' <<<"$META" | nocr)
  report "edges: rt <- net <- harness; testkit dev-only (SPEC §B.2)" "$diffs"
}

# §B.2: the library never reaches the CLI's modules (term, find).
check_lib_not_cli() {
  report "the library does not use the CLI's modules (SPEC §B.2)" \
    "$(scan '(^|[^a-z_])(mod cli;|cli::)' "${LIB[@]}")"
}

# §C.7: the CLI uses only the library's public items: rt and net through `harness::`.
check_cli_through_lib() {
  report "the CLI reaches rt and net only through harness:: (SPEC §C.7)" \
    "$(scan '^[[:space:]]*(pub([(]crate[)])? )?use (::)?(rt|net)(::|;|[[:space:]])' "${CLI[@]}")"
  report "no #[doc(hidden)] anywhere (SPEC §C.7)" \
    "$(grep -rnF '#[doc(hidden)]' src crates || true)"
}

# §B.2: the finder and the pure editor touch no OS and no runtime.
check_pure() {
  report "find and term::edit are pure: no OS crate, no rt / net, no unsafe (SPEC §B.2)" \
    "$(scan '(windows_sys|rustix|libc|std::os|harness::(rt|net)|unsafe)' src/cli/find src/cli/term/edit)"
}

# §D.3: no thread is created anywhere but rt::work's Linux job thread.
check_threads() {
  report "no thread::spawn / thread::Builder outside rt::work (SPEC §D.3)" \
    "$(scan 'thread::(spawn|Builder)|thread::scope' "${LIB[@]}" "${CLI[@]}" | grep -v '^crates/rt/src/sys/linux/work\.rs:' || true)"
}

# §B.2: block_on is the CLI's executor; no library calls it (rt defines it).
check_block_on() {
  report "no block_on call in the library (SPEC §B.2)" \
    "$(scan 'block_on[(]' src/lib.rs src/agent src/proc.rs crates/net/src)"
}

# §C: the custom traits are exactly Transport, Provider, Tool (plus rt's sealed WaitObject).
check_traits() {
  local extra
  extra=$(grep -rnoE 'pub( unsafe)? trait [A-Za-z_][A-Za-z0-9_]*' src crates/rt/src crates/net/src \
    | grep -vE 'trait (Transport|Provider|Tool|WaitObject|Sealed)$' || true)
  report "every custom trait is listed in SPEC §C" "$extra"
}

# Informational (Phase 0, SPEC §10.2): the todo!() bodies left per area. Never fails.
census() {
  local area
  for area in crates/rt/src crates/net/src src/agent src/proc.rs src/cli/term src/cli/find; do
    echo "info: todo!() in $area: $(grep -rF 'todo!(' "$area" | wc -l)"
  done
}

check_edges
check_lib_not_cli
check_cli_through_lib
check_pure
check_threads
check_block_on
check_traits
census
exit "$FAILED"
