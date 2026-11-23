#!/usr/bin/env python3
"""Generate next/src/cli/term/edit/grapheme/table.rs from the Unicode Character Database.

    python next/scripts/gen-grapheme.py <ucd-dir> > next/src/cli/term/edit/grapheme/table.rs

<ucd-dir> holds GraphemeBreakProperty.txt, emoji-data.txt, emoji-variation-sequences.txt,
DerivedCoreProperties.txt, PropList.txt and EastAsianWidth.txt of one Unicode version
(https://www.unicode.org/Public/<version>/ucd/; the first is under auxiliary/, the next two
under emoji/).

The table is one sorted `u32` per run of code points that share a class:
`flags << 28 | start << 7 | width << 5 | class`; a run ends where the next begins. The class
folds the three properties UAX #29 needs (Grapheme_Cluster_Break, Extended_Pictographic,
Indic_Conjunct_Break) into one value. The width is the terminal columns of the character
alone (0..=3), derived as `unicode-width`'s unicode.py derives it (Default_Ignorable_Code_Point,
Grapheme_Extend, Hangul vowel and trailing jamo, Prepend marks that are not
Prepended_Concatenation_Mark, a few exceptions: 0; East_Asian_Width F and W, default emoji
presentation and modifiers: 2; regional indicators: 1; the rest 1). The flags are what its string
rules read: bit 0 default emoji presentation (but not a modifier or regional indicator), bit 1
Emoji_Modifier_Base, bit 2 starts an emoji presentation sequence, bit 3 starts a text
presentation sequence that narrows it. Hangul syllables are one run: LV vs LVT is arithmetic
(every 28th syllable is LV). `BLOCKS` indexes the runs by 256-code-point block below U+20000
(the dense planes), so a lookup searches a handful of runs instead of all of them.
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

    def marked(path, want):
        out = bytearray(MAX)
        for lo, hi, _ in ranges(path, want):
            out[lo:hi + 1] = bytes([1]) * (hi - lo + 1)
        return out

    props = ucd / "PropList.txt"
    emoji = ucd / "emoji-data.txt"
    dcp = marked(ucd / "DerivedCoreProperties.txt", "Default_Ignorable_Code_Point")
    gext = marked(ucd / "DerivedCoreProperties.txt", "Grapheme_Extend")
    pcm = marked(props, "Prepended_Concatenation_Mark")
    ep = marked(emoji, "Emoji_Presentation")
    emb = marked(emoji, "Emoji_Modifier_Base")
    emod = marked(emoji, "Emoji_Modifier")
    ri = marked(props, "Regional_Indicator")
    eaw = ["N"] * MAX
    for lo, hi, (v,) in ranges(ucd / "EastAsianWidth.txt"):
        eaw[lo:hi + 1] = [v] * (hi - lo + 1)
    evs, tvs = bytearray(MAX), bytearray(MAX)
    for line in (ucd / "emoji-variation-sequences.txt").read_text(encoding="utf-8").splitlines():
        m = re.match(r"([0-9A-F]+) (FE0[EF])\s*; (emoji|text) style", line)
        if m:
            (evs if m[2] == "FE0F" else tvs)[int(m[1], 16)] = 1

    def width(c):
        """Columns of `c` alone, by the character rules of `unicode-width`'s unicode.py."""
        zero = (dcp[c] or gext[c] or (0x1160 <= c <= 0x11FF or 0xD7B0 <= c <= 0xD7C6 or 0xD7CB <= c <= 0xD7FB)
                or (gcb[c] == "Prepend" and not pcm[c]) or c in (0x605, 0x70F, 0x890, 0x891, 0x8E2, 0xA8FA))
        if c in (0x115F, 0x2D7F):
            zero = False
        if c < 0x20 or 0x7F <= c < 0xA0:
            return 0
        if c in (0xFE0F, 0xFE0E, 0xFE01):
            return 0
        if c == 0x17D8:
            return 3
        if ri[c]:
            return 1
        if c == 0x17A4 or ep[c] or emod[c]:
            return 2
        if c in (0x16D67, 0x16D68):
            return 1
        if zero:
            return 0
        return 2 if eaw[c] in ("F", "W") else 1

    # What the string-width rules ask of a character (see `Props` in grapheme.rs): default
    # emoji presentation (not a modifier or regional indicator), modifier base, emoji
    # presentation sequence base, and non-ideographic text presentation sequence base.
    def flags(c):
        return (ep[c] and not emod[c] and not ri[c]) | emb[c] << 1 | evs[c] << 2 | (
            tvs[c] and ep[c] and not 0x1F200 <= c < 0x1F300) << 3

    cls = [0] * MAX
    wid = [width(c) for c in range(MAX)]
    flg = [flags(c) for c in range(MAX)]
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
    key = [flg[c] << 28 | wid[c] << 5 | cls[c] for c in range(MAX)]
    runs = [c for c in range(0x80, MAX) if key[c] != key[c - 1]]
    if runs[:1] != [0x80]:
        runs.insert(0, 0x80)
    assert max(wid) < 4 and MAX << 7 <= 1 << 28
    table = [key[c] & 0xF000_007F | c << 7 for c in runs]
    # BLOCKS[b]: the run holding the first code point of block b (or the first run).
    blocks, i = [], 0
    for b in range(BLOCKS_END >> BLOCK_SHIFT):
        while i + 1 < len(runs) and runs[i + 1] <= b << BLOCK_SHIFT:
            i += 1
        blocks.append(i)
    assert len(runs) < 1 << 16

    print(f"// Generated by next/scripts/gen-grapheme.py from Unicode {version}; do not edit.")
    print(f"// {len(table)} runs from U+0080: `flags << 28 | start << 7 | width << 5 | class`, sorted.")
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
