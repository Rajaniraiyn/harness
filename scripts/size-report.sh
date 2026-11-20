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

report() {
  local f=$1
  echo "== $f: $(wc -c <"$f" | tr -d ' ') bytes"
  # Sections: name and size (bytes), the ones worth tracking.
  "$size" -A "$f" | awk 'NR > 2 && $2 > 0 { printf "  %-24s %9d\n", $1, $2 }'
  case "$("$readobj" --file-headers "$f" | sed -n 's/^Format: //p')" in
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
  esac
}

report "$a"
if [ -n "$b" ]; then
  report "$b"
  echo "== delta ($a - $b)"
  join -a1 -a2 -e0 -o 0,1.2,2.2 \
    <("$size" -A "$a" | awk 'NR > 2 && $2 > 0 { print $1, $2 }' | sort) \
    <("$size" -A "$b" | awk 'NR > 2 && $2 > 0 { print $1, $2 }' | sort) |
    awk '$2 != $3 { printf "  %-24s %+9d\n", $1, $2 - $3 }'
  echo "  file total               $(( $(wc -c <"$a") - $(wc -c <"$b") ))"
fi
