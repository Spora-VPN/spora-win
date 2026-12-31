#!/usr/bin/env python3
"""Make the UI's Arabic fonts (spora-winui/ui/fonts/SporaSansArabic-*.ttf)
from IBM Plex Sans Arabic.

    tools/fonts/arabic.py <directory with IBMPlexSansArabic-*.ttf>

The letters are IBM's, unchanged. Two things in how Slint 1.15 draws text
would spoil them, and both can be made up for in the font's tables:

- Its rasterizer (fontdue 0.9) loads only the glyphs it finds through the
  character map and simple substitutions, and draws nothing for the others:
  the digits an Arabic font uses beside Arabic letters, some ligatures. Here
  every glyph gets a place in the character map, in a private-use plane.
- Its layout (parley 0.7) moves vowel marks down where the font says up, and
  up where it says down. Here the font says the opposite, so they land where
  IBM put them.

The second is wrong for any other shaper, and for a parley that has this
fixed: a test (src/i18n.rs) fails when Cargo.lock moves to another parley.
Look at Arabic marks then (جارٍ, مُرحِّل) and drop flip_marks if they are off.

The OFL asks a changed font for another name than "Plex", hence Spora Sans
Arabic. Needs fontTools; run by hand, its output is committed.
"""
import os
import sys

from fontTools.ttLib import TTFont
from fontTools.ttLib.tables import otTables
from fontTools.ttLib.tables._c_m_a_p import CmapSubtable

FAMILY = "Spora Sans Arabic"
OUT = os.path.join(os.path.dirname(__file__), "../../spora-winui/ui/fonts")


def map_every_glyph(font):
    chars = dict(font.getBestCmap())
    mapped = set(chars.values())
    for gid, name in enumerate(font.getGlyphOrder()):
        if gid and name not in mapped:
            chars[0xF0000 + gid] = name
    table = CmapSubtable.newSubtable(12)
    table.platformID, table.platEncID, table.language = 3, 10, 0
    table.format, table.reserved, table.length, table.nGroups = 12, 0, 0, 0
    table.cmap = chars
    font["cmap"].tables.append(table)


def flip_marks(font):
    seen = set()

    def walk(node):
        if id(node) in seen:
            return
        seen.add(id(node))
        if isinstance(node, list):
            for item in node:
                walk(item)
            return
        if getattr(node, "YCoordinate", None):
            node.YCoordinate = -node.YCoordinate
        if getattr(node, "YPlacement", None):
            node.YPlacement = -node.YPlacement
        if isinstance(node, otTables.BaseTable) or hasattr(node, "__dict__"):
            for value in vars(node).values():
                if isinstance(value, (list, otTables.BaseTable)):
                    walk(value)

    walk(font["GPOS"].table.LookupList)


def rename(font, weight):
    names = font["name"]
    full = f"{FAMILY} {weight}"
    for record in list(names.names):
        new = {
            1: FAMILY if weight == "Regular" else full,
            3: f"Spora; {full}",
            4: full,
            6: full.replace(" ", "") if weight == "Regular" else f"{FAMILY.replace(' ', '')}-{weight}",
            7: "",
            16: FAMILY,
        }.get(record.nameID)
        if new == "":
            names.names.remove(record)
        elif new:
            record.string = new
    names.setName(
        "Made from IBM Plex Sans Arabic by tools/fonts/arabic.py of spora-win: "
        "character map and mark positions changed, outlines unchanged.",
        10, 3, 1, 0x409,
    )


def main():
    source = sys.argv[1]
    for weight in ("Regular", "Medium", "SemiBold"):
        font = TTFont(os.path.join(source, f"IBMPlexSansArabic-{weight}.ttf"), recalcTimestamp=False)
        # Fully read, so that changed tables are written anew.
        font.ensureDecompiled()
        map_every_glyph(font)
        flip_marks(font)
        rename(font, weight)
        font.save(os.path.join(OUT, f"SporaSansArabic-{weight}.ttf"))


main()
