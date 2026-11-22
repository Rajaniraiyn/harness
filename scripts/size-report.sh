#!/usr/bin/env bash
# Size anatomy of a binary on any OS (PE, ELF, Mach-O), for hill-climbing the
# levers in docs/OPTIMIZATION.md. Uses llvm-size / llvm-readobj from rustup's
# llvm-tools, so the output reads the same everywhere.
#
#   bash scripts/size-report.sh [binary] [baseline-binary]
#
# Default binary: target/release/harness(.exe). With a baseline, prints both
# and the per-section difference.
set -euo pipefail

cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
bin="$(rustc --print sysroot)/lib/rustlib/$host/bin"
size="$bin/llvm-size"
readobj="$bin/llvm-readobj"
[ -x "$size" ] || [ -x "$size.exe" ] || {
  echo "llvm-tools missing: rustup component add llvm-tools" >&2
  exit 1
}
exe=""
[ -f target/release/harness.exe ] && exe=.exe
a=${1:-target/release/harness$exe}
b=${2:-}

# Non-empty sections of $1 as "name size", one per line. llvm-size -A ends
# with a `Total` row, which is no section; a name seen again (Mach-O
# segments can repeat one) gets `#2`, `#3`, ... so the delta pairs them up.
sections() {
  "$size" -A "$1" | awk '
    NR > 2 && $1 != "Total" && $2 ~ /^[0-9]+$/ && $2 > 0 {
      n[$1]++
      print (n[$1] > 1 ? $1 "#" n[$1] : $1), $2
    }'
}

report() {
  local f=$1
  [ -f "$f" ] || { echo "no such binary: $f" >&2; exit 1; }
  echo "== $f: $(wc -c <"$f" | tr -d ' ') bytes"
  local list
  list=$(sections "$f")
  [ -n "$list" ] || { echo "llvm-size found no sections in $f" >&2; exit 1; }
  echo "$list" | awk '{ printf "  %-24s %9d\n", $1, $2 }'
  local format
  format=$("$readobj" --file-headers "$f" | sed -n 's/^Format: //p')
  case "$format" in
    COFF*)
      # Startup imports vs delay-loaded ones (`Import {` / `DelayImport {` blocks).
      local imp
      imp=$("$readobj" --coff-imports "$f" | awk '
        /^ *Import \{/ { kind = "eager" } /^ *DelayImport \{/ { kind = "delay" }
        /^ *Name: .*\.dll$/ { print kind, $2 }')
      echo "  imports:  $(echo "$imp" | awk '$1 == "eager" { print $2 }' | sort -uf | tr '\n' ' ')"
      echo "  delay:    $(echo "$imp" | awk '$1 == "delay" { print $2 }' | sort -uf | tr '\n' ' ')"
      ;;
    ELF*)
      echo "  needed:   $("$readobj" --needed-libs "$f" | sed -n 's/^ *\(lib.*\)$/\1/p' | tr '\n' ' ')"
      echo "  relocs:   $("$readobj" --relocations "$f" | grep -c 'R_' || true) entries ($("$readobj" --dyn-relocations "$f" | grep -c 'R_' || true) dynamic)"
      ;;
    Mach-O*)
      echo "  dylibs:   $("$readobj" --needed-libs "$f" | sed -n 's/^ *\(\/.*\)$/\1/p' | tr '\n' ' ')"
      ;;
    *)
      echo "  (no import summary for format '${format:-unknown}')"
      ;;
  esac
}

report "$a"
if [ -n "$b" ]; then
  report "$b"
  echo "== delta ($a - $b)"
  join -a1 -a2 -e0 -o 0,1.2,2.2 <(sections "$a" | sort) <(sections "$b" | sort) |
    awk '$2 != $3 { printf "  %-24s %+9d\n", $1, $2 - $3 }'
  echo "  file total               $(( $(wc -c <"$a") - $(wc -c <"$b") ))"
fi
