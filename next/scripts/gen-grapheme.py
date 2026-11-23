#!/usr/bin/env python3
"""Generate next/src/cli/term/edit/grapheme/table.rs from the Unicode Character Database.

    python next/scripts/gen-grapheme.py <ucd-dir> > next/src/cli/term/edit/grapheme/table.rs

<ucd-dir> holds GraphemeBreakProperty.txt, emoji-data.txt, DerivedCoreProperties.txt and
EastAsianWidth.txt of one Unicode version (https://www.unicode.org/Public/
<version>/ucd/, the first under auxiliary/, the second under emoji/).

The table is one sorted `u32` per run of code points that share a class:
`start << 7 | width << 5 | class`; a run ends where the next begins. The class
folds the three properties UAX #29 needs (Grapheme_Cluster_Break,
Extended_Pictographic, Indic_Conjunct_Break) into one value; the width is the
terminal columns of the character alone (0..=3), by the character rules of the
`unicode-width` crate (Default_Ignorable_Code_Point, Grapheme_Extend, Hangul
medial and final jamo and a few marks are 0; East_Asian_Width F and W
are 2; control characters are 0; the rest 1). Hangul syllables are one run: LV vs LVT
is arithmetic (every 28th syllable is LV). `BLOCKS` indexes the runs by
256-code-point block below U+20000 (the dense planes), so a lookup searches a
handful of runs instead of all of them.
"""
import re
import sys
from pathlib import Path

# Class numbers: must match `CLASSES` in next/src/cli/term/edit/grapheme.rs.
CLASSES = [
    "Other", "CR", "LF", "Control", "Extend", "ExtendInCB", "Linker", "ZWJ",
    "RegionalIndicator", "Prepend", "SpacingMark", "L", "V", "T", "Syllable",
    "Pictographic", "Consonant",
]
NUM = {name: i for i, name in enumerate(CLASSES)}
MAX = 0x110000
SYLLABLES = (0xAC00, 0xD7A3)
BLOCK_SHIFT = 8
BLOCKS_END = 0x20000
# Widths that no property decides: the Hangul choseong filler and Khmer qaa are wide, the
# Tifinagh consonant joiner is narrow, the Khmer beyyal is three columns, the Devanagari
# caret and five prepended concatenation marks are zero (all as in `unicode-width`).
WIDTHS = {0x115F: 2, 0x17A4: 2, 0x2D7F: 1, 0x17D8: 3, 0xA8FA: 0,
          0x605: 0, 0x70F: 0, 0x890: 0, 0x891: 0, 0x8E2: 0}


def ranges(path, want=None):
    """(first, last, value) rows of a UCD property file, optionally one property only."""
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        fields = [f.strip() for f in line.split(";")]
        if want and fields[1] != want:
            continue
        lo, _, hi = fields[0].partition("..")
        yield int(lo, 16), int(hi or lo, 16), fields[1:]


def main():
    sys.stdout.reconfigure(newline="\n")
    ucd = Path(sys.argv[1])
    version = re.search(r"-(\d+\.\d+\.\d+)\.txt",
                        (ucd / "GraphemeBreakProperty.txt").read_text(encoding="utf-8")).group(1)
    gcb = ["Other"] * MAX
    for lo, hi, (v,) in ranges(ucd / "GraphemeBreakProperty.txt"):
        gcb[lo:hi + 1] = [v] * (hi - lo + 1)
    pict = bytearray(MAX)
    for lo, hi, _ in ranges(ucd / "emoji-data.txt", "Extended_Pictographic"):
        pict[lo:hi + 1] = b"\1" * (hi - lo + 1)
    incb = [None] * MAX
    for lo, hi, rest in ranges(ucd / "DerivedCoreProperties.txt", "InCB"):
        incb[lo:hi + 1] = [rest[1]] * (hi - lo + 1)

    dcp = bytearray(MAX)
    for lo, hi, _ in ranges(ucd / "DerivedCoreProperties.txt", "Default_Ignorable_Code_Point"):
        dcp[lo:hi + 1] = b"" * (hi - lo + 1)
    gext = bytearray(MAX)
    for lo, hi, _ in ranges(ucd / "DerivedCoreProperties.txt", "Grapheme_Extend"):
        gext[lo:hi + 1] = b"" * (hi - lo + 1)
    eaw = ["N"] * MAX
    for lo, hi, (v,) in ranges(ucd / "EastAsianWidth.txt"):
        eaw[lo:hi + 1] = [v] * (hi - lo + 1)

    def width(c):
        if c in WIDTHS:
            return WIDTHS[c]
        if c < 0x20 or 0x7F <= c < 0xA0 or dcp[c] or gext[c] or gcb[c] in ("V", "T"):
            return 0
        return 2 if eaw[c] in ("F", "W") else 1

    cls = [0] * MAX
    wid = [width(c) for c in range(MAX)]
    for c in range(MAX):
        g, i = gcb[c], incb[c]
        if g == "Other":
            assert not (pict[c] and i), hex(c)
            name = "Pictographic" if pict[c] else "Consonant" if i == "Consonant" else "Other"
            assert i in (None, "Consonant"), hex(c)
        elif g == "Extend":
            assert not pict[c], hex(c)
            name = {"Linker": "Linker", "Extend": "ExtendInCB", None: "Extend"}[i]
        elif g == "ZWJ":
            assert i == "Extend" and not pict[c], hex(c)
            name = "ZWJ"
        elif g in ("LV", "LVT"):
            assert SYLLABLES[0] <= c <= SYLLABLES[1], hex(c)
            assert (g == "LV") == ((c - SYLLABLES[0]) % 28 == 0), hex(c)
            name = "Syllable"
        else:
            assert i is None and not pict[c], (hex(c), g)
            name = {"Regional_Indicator": "RegionalIndicator"}.get(g, g)
        cls[c] = NUM[name]
    # ASCII is decided before the table is consulted (`class` in grapheme.rs).
    key = [cls[c] | wid[c] << 5 for c in range(MAX)]
    runs = [c for c in range(0x80, MAX) if key[c] != key[c - 1]]
    if runs[:1] != [0x80]:
        runs.insert(0, 0x80)
    assert max(wid) < 4 and MAX << 7 <= 1 << 32
    table = [c << 7 | key[c] for c in runs]
    # BLOCKS[b]: the run holding the first code point of block b (or the first run).
    blocks, i = [], 0
    for b in range(BLOCKS_END >> BLOCK_SHIFT):
        while i + 1 < len(runs) and runs[i + 1] <= b << BLOCK_SHIFT:
            i += 1
        blocks.append(i)
    assert len(runs) < 1 << 16

    print(f"// Generated by next/scripts/gen-grapheme.py from Unicode {version}; do not edit.")
    print(f"// {len(table)} runs from U+0080: `start << 7 | width << 5 | class`, sorted.")
    print()
    print("/// The Unicode version the table was generated from (checked against the test reference).")
    print("#[cfg(test)]")
    print(f"pub(super) const UNICODE_VERSION: (u8, u8, u8) = ({version.replace('.', ', ')});")
    print()
    print(f"pub(super) static RUNS: [u32; {len(table)}] = [")
    for v in table:
        print(f"    0x{v >> 16:04x}_{v & 0xffff:04x},")
    print("];")
    print()
    print(f"pub(super) const BLOCK_SHIFT: u32 = {BLOCK_SHIFT};")
    print()
    print(f"pub(super) static BLOCKS: [u16; {len(blocks)}] = [")
    # Filled to rustfmt's 100 columns, so `cargo fmt --check` leaves the file alone.
    line = "   "
    for v in blocks:
        if len(line) + len(f" {v},") > 100:
            print(line)
            line = "   "
        line += f" {v},"
    print(line)
    print("];")


main()
