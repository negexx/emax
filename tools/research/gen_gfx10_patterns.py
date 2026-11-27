#!/usr/bin/env python3
"""Generate crates/emax-formats/src/texture/patterns.rs from AMD addrlib's GFX10 swizzle header.

Usage:
    python tools/research/gen_gfx10_patterns.py <header-path> > crates/emax-formats/src/texture/patterns.rs

The header is pinned to Mesa tag mesa-25.2.0 and is never committed. Download it to
target/research/ from:

    https://gitlab.freedesktop.org/mesa/mesa/-/raw/mesa-25.2.0/src/amd/addrlib/src/gfx10/gfx10SwizzlePattern.h

The X0/Y0/Z0 symbol definitions live in src/amd/addrlib/src/core/addrlib.h at the same tag.
The script looks for addrlib.h next to the header and downloads it from the same tag when it
is missing. Both files are checked against a pinned SHA-256 before anything is parsed.

This is a research script. Nothing here runs at game time.
"""

import hashlib
import os
import re
import sys
import urllib.request

MESA_TAG = "mesa-25.2.0"
MESA_RAW_URL = (
    "https://gitlab.freedesktop.org/mesa/mesa/-/raw/"
    + MESA_TAG
    + "/src/amd/addrlib/src/{path}"
)

PATTERN_REL_PATH = "src/amd/addrlib/src/gfx10/gfx10SwizzlePattern.h"
PATTERN_SHA256 = "5029e548dd641742d4ef8fe6485f4433f9e3e44342c547daacb9e902c8aaebc3"

# X/Y/Z symbols are defined in addrlib.h, not in gfx10SwizzlePattern.h.
SYMBOL_REL_PATH = "src/amd/addrlib/src/core/addrlib.h"
SYMBOL_SHA256 = "3860117f9e60f1a39dbcd43118121fdc8b6300e02482c7061ecfbd5f46a5df3b"

# Block log2 of each swizzle mode: 256 B = 8, 4 KiB = 12, 64 KiB = 16.
MODE_BLOCK_LOG2 = {
    1: 8,
    2: 8,
    5: 12,
    6: 12,
    21: 12,
    22: 12,
    9: 16,
    10: 16,
    17: 16,
    18: 16,
    24: 16,
    25: 16,
    26: 16,
    27: 16,
}

# (PATINFO table suffix, emax mode number, thick). The 3D Z_X and R_X modes use the 2D rows.
TABLES = (
    ("256_S", 1, False),
    ("256_D", 2, False),
    ("4K_S", 5, False),
    ("4K_D", 6, False),
    ("4K_S_X", 21, False),
    ("4K_D_X", 22, False),
    ("64K_S", 9, False),
    ("64K_D", 10, False),
    ("64K_S_T", 17, False),
    ("64K_D_T", 18, False),
    ("64K_S_X", 25, False),
    ("64K_D_X", 26, False),
    ("64K_Z_X_1xaa", 24, False),
    ("64K_R_X_1xaa", 27, False),
    ("4K_S3", 5, True),
    ("4K_S3_X", 21, True),
    ("64K_S3", 9, True),
    ("64K_S3_X", 25, True),
    ("64K_S3_T", 17, True),
    ("64K_D3_X", 26, True),
)

NIBBLE_RE = re.compile(r"const\s+UINT_64\s+(GFX10_SW_PATTERN_NIBBLE\w+)\s*\[\]\s*\[\s*\d+\s*\]\s*=\s*\{(.*?)\};", re.S)
NIBBLE_ROW_RE = re.compile(r"\{([^{}]*)\}")
PATINFO_RE = re.compile(r"const\s+ADDR_SW_PATINFO\s+(GFX10_SW_[A-Za-z0-9_]+_PATINFO)\s*\[\]\s*=\s*\{(.*?)\};", re.S)
PATINFO_ROW_RE = re.compile(r"\{\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,?\s*\}\s*,?\s*//\s*(.+)")
COMMENT_RE = re.compile(r"(\d+)(?:-(\d+))?\s+pipes\s+\((\d+)(?:-(\d+))?\s+PKRs?\)\s+(\d+)\s+bpe\s+@")
SYMBOL_RE = re.compile(r"const\s+UINT_64\s+([XYZ])(\d+)\s*=\s*InitBit\(\s*(\d+)\s*,\s*(\d+)\s*\)\s*;")

MIT_NOTICE = """\
/*
 ************************************************************************************************************************
 *
 *  Copyright (C) 2007-2024 Advanced Micro Devices, Inc. All rights reserved.
 *  SPDX-License-Identifier: MIT
 *
 ***********************************************************************************************************************/"""


def fail(message):
    print("gen_gfx10_patterns: " + message, file=sys.stderr)
    sys.exit(1)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def read_checked(path, expected, what):
    try:
        with open(path, "rb") as handle:
            data = handle.read()
    except OSError as error:
        fail("cannot read %s %s: %s" % (what, path, error))
    digest = sha256(data)
    if digest != expected:
        fail(
            "%s %s has SHA-256 %s, expected %s; refusing to generate from it"
            % (what, path, digest, expected)
        )
    return data


def download_symbol_header(destination):
    # freedesktop.org answers the default Python user agent with an anti-bot challenge.
    url = MESA_RAW_URL.format(path=SYMBOL_REL_PATH.removeprefix("src/amd/addrlib/src/"))
    request = urllib.request.Request(url, headers={"User-Agent": "curl/8.9.1"})
    print("gen_gfx10_patterns: downloading %s" % url, file=sys.stderr)
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            data = response.read()
    except OSError as error:
        fail(
            "cannot download %s (%s); download it to %s and rerun"
            % (url, error, destination)
        )
    try:
        with open(destination, "wb") as handle:
            handle.write(data)
    except OSError as error:
        fail("cannot write %s: %s" % (destination, error))
    return data


def parse_nibbles(text):
    nibbles = {}
    for match in NIBBLE_RE.finditer(text):
        rows = []
        for row in NIBBLE_ROW_RE.finditer(match.group(2)):
            tokens = [token.strip() for token in row.group(1).split(",")]
            rows.append([token for token in tokens if token])
        nibbles[match.group(1)] = rows
    for name in (
        "GFX10_SW_PATTERN_NIBBLE01",
        "GFX10_SW_PATTERN_NIBBLE2",
        "GFX10_SW_PATTERN_NIBBLE3",
        "GFX10_SW_PATTERN_NIBBLE4",
    ):
        if name not in nibbles:
            fail("header has no %s array" % name)
    widths = {
        "GFX10_SW_PATTERN_NIBBLE01": 8,
        "GFX10_SW_PATTERN_NIBBLE2": 4,
        "GFX10_SW_PATTERN_NIBBLE3": 4,
        "GFX10_SW_PATTERN_NIBBLE4": 4,
    }
    for name, width in widths.items():
        for index, row in enumerate(nibbles[name]):
            if len(row) != width:
                fail("%s row %d has %d entries, expected %d" % (name, index, len(row), width))
    return nibbles


def parse_symbols(search_text, what):
    symbols = {}
    for match in SYMBOL_RE.finditer(search_text):
        prefix, bit, lane, index = match.group(1), int(match.group(2)), int(match.group(3)), int(match.group(4))
        expected_lane = "XYZ".index(prefix)
        if lane != expected_lane:
            fail("%s%d uses InitBit lane %d, expected %d" % (prefix, bit, lane, expected_lane))
        if bit != index:
            fail("%s%d uses InitBit index %d, expected %d" % (prefix, bit, index, bit))
        mask = 1 << ((lane << 4) + index)
        previous = symbols.get(prefix + str(bit))
        if previous is not None and previous != mask:
            fail("conflicting definition of %s%d in %s" % (prefix, bit, what))
        symbols[prefix + str(bit)] = mask
    return symbols


def parse_patinfo(text):
    tables = {}
    for match in PATINFO_RE.finditer(text):
        rows = []
        for row in PATINFO_ROW_RE.finditer(match.group(2)):
            entry = tuple(int(row.group(index)) for index in range(1, 6))
            rows.append((entry, row.group(6).strip()))
        tables[match.group(1)] = rows
    return tables


def expand_token(token, symbols):
    mask = 0
    for part in token.split("^"):
        part = part.strip()
        if part == "0":
            continue
        if part not in symbols:
            fail("unknown swizzle symbol %r (S coordinates are not supported)" % part)
        mask |= symbols[part]
    return mask


def collect_rows(text, nibbles, symbols):
    tables = parse_patinfo(text)
    rows = {}
    configs = set()
    for suffix, mode, thick in TABLES:
        name = "GFX10_SW_%s_RBPLUS_PATINFO" % suffix
        if name not in tables:
            fail("header has no %s table" % name)
        block_log2 = MODE_BLOCK_LOG2[mode]
        size_prefix = suffix.split("_", 1)[0]
        prefix_log2 = {"256": 8, "4K": 12, "64K": 16}[size_prefix]
        if prefix_log2 != block_log2:
            fail("%s is a %d-byte table but mode %d is %d bytes" % (name, 1 << prefix_log2, mode, 1 << block_log2))
        for entry, comment in tables[name]:
            max_item_count, nibble01_idx, nibble2_idx, nibble3_idx, nibble4_idx = entry
            if not 1 <= max_item_count <= 4:
                fail("%s row %r has maxItemCount %d" % (name, comment, max_item_count))
            match = COMMENT_RE.match(comment)
            if not match:
                fail("cannot parse %s row comment %r" % (name, comment))
            pipes_low = int(match.group(1))
            pipes_high = int(match.group(2)) if match.group(2) else pipes_low
            packers_low = int(match.group(3))
            packers_high = int(match.group(4)) if match.group(4) else packers_low
            bpe = int(match.group(5))
            if bpe not in (1, 2, 4, 8, 16):
                fail("%s row %r has unsupported bpe %d" % (name, comment, bpe))
            if pipes_low & (pipes_low - 1) or pipes_high & (pipes_high - 1):
                fail("%s row %r has a non-power-of-two pipe count" % (name, comment))
            if packers_low & (packers_low - 1) or packers_high & (packers_high - 1):
                fail("%s row %r has a non-power-of-two packer count" % (name, comment))
            if pipes_high != pipes_low and pipes_high != pipes_low * 2:
                fail("%s row %r has an unsupported pipe range" % (name, comment))
            nibble_tokens = (
                nibbles["GFX10_SW_PATTERN_NIBBLE01"][nibble01_idx]
                + nibbles["GFX10_SW_PATTERN_NIBBLE2"][nibble2_idx]
                + nibbles["GFX10_SW_PATTERN_NIBBLE3"][nibble3_idx]
                + nibbles["GFX10_SW_PATTERN_NIBBLE4"][nibble4_idx]
            )
            full = [expand_token(token, symbols) for token in nibble_tokens]
            pattern = tuple(full[:block_log2])
            element_log2 = bpe.bit_length() - 1
            pipes = (pipes_low, pipes_high) if pipes_high != pipes_low else (pipes_low,)
            for pipe in pipes:
                for packer in range(packers_low, packers_high + 1):
                    pairs_log2 = (pipe.bit_length() - 1, packer.bit_length() - 1)
                    key = (mode, thick, element_log2, pairs_log2[0], pairs_log2[1])
                    previous = rows.get(key)
                    if previous is not None and previous != pattern:
                        fail("%s and another row disagree for %r" % (name, key))
                    rows[key] = pattern
                    configs.add(pairs_log2)
    return rows, sorted(configs)


def check_rows(rows, configs):
    expected_keys = len(TABLES) * 5 * len(configs)
    if len(rows) != expected_keys:
        fail("generated %d rows, expected %d" % (len(rows), expected_keys))
    if (5, 3) not in configs or (3, 2) not in configs:
        fail("configs %r lack the console pipe configurations" % (configs,))

    for key, pattern in rows.items():
        _, _, element_log2, _, _ = key
        for bit in range(element_log2):
            if pattern[bit] != 0:
                fail("address bit %d depends on coordinates for %r" % (bit, key))

    non_xor = (
        (1, False),
        (2, False),
        (5, False),
        (6, False),
        (9, False),
        (10, False),
        (5, True),
        (9, True),
    )
    for mode, thick in non_xor:
        for element_log2 in range(5):
            base = rows[(mode, thick, element_log2, 0, 0)]
            for pipes_log2, packers_log2 in configs:
                if rows[(mode, thick, element_log2, pipes_log2, packers_log2)] != base:
                    fail("non-XOR mode %d (thick %r) varies with the pipe config" % (mode, thick))

    # VIctory's hand pattern for SW_64KB_S with 4-byte elements: "----x0x1y0y1y2x2".
    victory = rows[(9, False, 2, 0, 0)]
    victory_expected = [1 << 0, 1 << 1, 1 << 16, 1 << 17, 1 << 18, 1 << 2]
    if list(victory[2:8]) != victory_expected:
        fail("SW_64KB_S 4-byte pattern %r does not match VIctory's hand pattern" % (victory,))
    return rows


def emit(symbol_sha256, rows, configs):
    unique = {}
    for key in sorted(rows):
        pattern = rows[key]
        if pattern not in unique:
            unique[pattern] = len(unique)
    patterns = list(unique)

    starts = {}
    bits = []
    for index, pattern in enumerate(patterns):
        starts[pattern] = len(bits)
        bits.extend(pattern)

    lines = []
    lines.append(MIT_NOTICE)
    lines.append("")
    lines.append("// Generated by tools/research/gen_gfx10_patterns.py.")
    lines.append(
        "// Source: Mesa tag %s, %s, SHA-256 %s."
        % (MESA_TAG, PATTERN_REL_PATH, PATTERN_SHA256)
    )
    lines.append(
        "// X/Y/Z symbols: Mesa tag %s, %s, SHA-256 %s."
        % (MESA_TAG, SYMBOL_REL_PATH, symbol_sha256)
    )
    lines.append("// The addrlib headers are not committed to this repository.")
    lines.append("// @generated — do not edit")
    lines.append("")
    lines.append('//! The GFX10 swizzle-pattern bit masks, generated from AMD addrlib.')
    lines.append("")
    lines.append("/// The table key of one swizzle-pattern row.")
    lines.append("#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]")
    lines.append("pub(crate) struct PatternKey {")
    lines.append("    /// The hardware swizzle-mode number.")
    lines.append("    pub mode: u32,")
    lines.append("    /// Whether the row is the thick (3D) variant of the mode.")
    lines.append("    pub thick: bool,")
    lines.append("    /// The base-2 logarithm of the element size in bytes.")
    lines.append("    pub element_log2: u8,")
    lines.append("    /// The base-2 logarithm of the pipe count.")
    lines.append("    pub pipes_log2: u8,")
    lines.append("    /// The base-2 logarithm of the packer count.")
    lines.append("    pub packers_log2: u8,")
    lines.append("}")
    lines.append("")
    lines.append("/// Every (pipes_log2, packers_log2) pair the header has a row for.")
    lines.append("pub(crate) const CONFIGS: &[(u8, u8)] = &[")
    for pipes_log2, packers_log2 in configs:
        lines.append("    (%d, %d)," % (pipes_log2, packers_log2))
    lines.append("];")
    lines.append("")
    lines.append("struct Row {")
    lines.append("    key: PatternKey,")
    lines.append("    start: usize,")
    lines.append("    len: usize,")
    lines.append("}")
    lines.append("")
    lines.append("/// The generated pattern for `key`, sorted for binary search.")
    lines.append("pub(crate) fn pattern(key: PatternKey) -> Option<&'static [u64]> {")
    lines.append("    let index = ROWS.binary_search_by(|row| row.key.cmp(&key)).ok()?;")
    lines.append("    // `binary_search` returned `index`, so it is below `ROWS.len()`.")
    lines.append("    let row = ROWS.get(index)?;")
    lines.append("    PATTERN_BITS.get(row.start..row.start.checked_add(row.len)?)")
    lines.append("}")
    lines.append("")
    lines.append("const fn key(")
    lines.append("    mode: u32,")
    lines.append("    thick: bool,")
    lines.append("    element_log2: u8,")
    lines.append("    pipes_log2: u8,")
    lines.append("    packers_log2: u8,")
    lines.append(") -> PatternKey {")
    lines.append("    PatternKey {")
    lines.append("        mode,")
    lines.append("        thick,")
    lines.append("        element_log2,")
    lines.append("        pipes_log2,")
    lines.append("        packers_log2,")
    lines.append("    }")
    lines.append("}")
    lines.append("")
    lines.append("#[rustfmt::skip]")
    lines.append("static ROWS: &[Row] = &[")
    for row_key in sorted(rows):
        pattern = rows[row_key]
        mode, thick, element_log2, pipes_log2, packers_log2 = row_key
        lines.append(
            "    Row { key: key(%d, %s, %d, %d, %d), start: %d, len: %d },"
            % (
                mode,
                "true" if thick else "false",
                element_log2,
                pipes_log2,
                packers_log2,
                starts[pattern],
                len(pattern),
            )
        )
    lines.append("];")
    lines.append("")
    lines.append("/// Every distinct pattern, concatenated; `Row::start` and `Row::len` index it.")
    lines.append("#[rustfmt::skip]")
    lines.append("static PATTERN_BITS: &[u64] = &[")
    for index in range(0, len(bits), 8):
        chunk = bits[index : index + 8]
        lines.append("    " + " ".join("0x%x," % value for value in chunk))
    lines.append("];")
    return "\n".join(lines)


def main():
    if len(sys.argv) != 2:
        fail("usage: gen_gfx10_patterns.py <header-path>")

    header_path = sys.argv[1]
    if not os.path.isfile(header_path):
        fail("no header at %s" % header_path)
    header_data = read_checked(header_path, PATTERN_SHA256, "swizzle-pattern header")
    text = header_data.decode("utf-8")

    symbols = parse_symbols(text, header_path)
    if not symbols:
        symbol_path = os.path.join(os.path.dirname(header_path), "addrlib.h")
        if os.path.isfile(symbol_path):
            symbol_data = read_checked(symbol_path, SYMBOL_SHA256, "symbol header")
        else:
            symbol_data = download_symbol_header(symbol_path)
            symbol_digest = sha256(symbol_data)
            if symbol_digest != SYMBOL_SHA256:
                fail(
                    "symbol header has SHA-256 %s, expected %s; refusing to generate from it"
                    % (symbol_digest, SYMBOL_SHA256)
                )
        symbols = parse_symbols(symbol_data.decode("utf-8"), symbol_path)
        if not symbols:
            fail("no X/Y/Z symbol definitions in %s" % symbol_path)
    else:
        symbol_path = header_path
        symbol_data = header_data

    nibbles = parse_nibbles(text)
    rows, configs = collect_rows(text, nibbles, symbols)
    check_rows(rows, configs)
    # Write UTF-8 regardless of the console code page; the generated header holds an em dash.
    sys.stdout.buffer.write((emit(sha256(symbol_data), rows, configs) + "\n").encode("utf-8"))


if __name__ == "__main__":
    main()
