# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
"""Write backend/src/unicode_tables.rs from this Python's own unicodedata, so the backend checks preset and game names
exactly as DeckyEQ 1.x did (str.isspace, str.casefold, unicodedata.category). Run with the Python the 1.x releases
ran on (3.14, Unicode 16.0): python3.14 scripts/unicode_tables.py"""
import sys
import unicodedata
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "backend" / "src" / "unicode_tables.rs"
CHARS = [c for c in range(0x110000) if not 0xD800 <= c <= 0xDFFF]


def ranges(test):
    found, start, last = [], None, None
    for c in CHARS:
        if test(chr(c)):
            if start is None or c != last + 1:
                if start is not None:
                    found.append((start, last))
                start = c
            last = c
    if start is not None:
        found.append((start, last))
    return found


def table(name, doc, items):
    body = "".join(f"    (0x{a:X}, 0x{b:X}),\n" for a, b in items)
    return f"/// {doc}\n#[rustfmt::skip]\npub const {name}: &[(u32, u32)] = &[\n{body}];\n\n"


def rust_str(text):
    return '"' + "".join(f"\\u{{{ord(c):x}}}" for c in text) + '"'


def main():
    category = unicodedata.category
    out = [f"// Written by scripts/unicode_tables.py from Python {sys.version.split()[0]}'s unicodedata "
           f"(Unicode {unicodedata.unidata_version}). Do not edit.\n\n"]
    out.append(table("DISGUISING", "Categories Cc, Cf, Co, Cn, Zl and Zp (model.disguising).",
                     ranges(lambda c: category(c) in ("Cc", "Cf", "Co", "Cn", "Zl", "Zp"))))
    out.append(table("CONTROL_FORMAT", "Categories Cc and Cf.", ranges(lambda c: category(c) in ("Cc", "Cf"))))
    out.append(table("BLANK_MARKS", "Categories Zs, Mn and Me.", ranges(lambda c: category(c) in ("Zs", "Mn", "Me"))))
    out.append(table("SPACE", "str.isspace().", ranges(str.isspace)))
    folds = [(c, chr(c).casefold()) for c in CHARS if chr(c).casefold() != chr(c)]
    body = "".join(f"    (0x{c:X}, {rust_str(f)}),\n" for c, f in folds)
    out.append(f"/// str.casefold() of every character it changes.\n#[rustfmt::skip]\n"
               f"pub const CASEFOLD: &[(u32, &str)] = &[\n{body}];\n")
    OUT.write_text("".join(out), encoding="utf-8", newline="\n")
    print(f"{OUT}: {len(folds)} case folds")


if __name__ == "__main__":
    main()
