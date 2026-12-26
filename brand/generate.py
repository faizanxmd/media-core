#!/usr/bin/env python3
"""Render the checked-in Afterglow assets. Run from anywhere with CairoSVG and Pillow."""
import argparse
from io import BytesIO
import json
from pathlib import Path
import re
from textwrap import indent
from xml.etree import ElementTree

import cairosvg
from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
ANDROID = ROOT / "apps/android"
RES = ANDROID / "common/src/main/res"
MAC = ROOT / "apps/mac"
PALETTE = json.loads((HERE / "palette.json").read_text())
MARK = (HERE / "horizon.svg").read_text()
DOCK = (HERE / "dock.svg.in").read_text()
STUDIO = (HERE / "studio.svg.in").read_text()


def colours(p):
    return [*p["sky"], *p["water"], *p["halo"], p["sun"], p["reflection"],
            p["film"], p["glint"], *p["shadows"]]


def artwork(p):
    # Only replace the reflection. Shared alloy, vignette and lettering stay fixed.
    source = colours(PALETTE["Mulberry"])
    if len(set(source)) != len(source) or any("#" + colour not in MARK for colour in source):
        raise ValueError("Each Mulberry stop must have a unique colour present in horizon.svg")
    table = dict(zip(source, colours(p), strict=True))
    mark = re.sub(r"#([0-9a-f]{6})", lambda m: "#" + table.get(m[1], m[1]), MARK)
    inside = mark.split(">", 1)[1].rsplit("</svg>", 1)[0].strip("\n")
    assert STUDIO.count("<!-- Horizon -->") == 1
    word = STUDIO.replace("      <!-- Horizon -->", indent(inside, "    "))
    for svg in (mark, word):
        ElementTree.fromstring(svg)
    return mark, word


def raster(svg, width):
    png = cairosvg.svg2png(bytestring=svg.encode(), output_width=width * 2)
    with Image.open(BytesIO(png)) as image:
        return image.resize((width, round(image.height / 2)), Image.Resampling.LANCZOS)


def centred(image, size, radius=None):
    layer = Image.new("RGBA", (size, size))
    if radius is not None:
        ImageDraw.Draw(layer).rounded_rectangle((0, 0, size - 1, size - 1), radius, "#181820")
    layer.alpha_composite(image, ((size - image.width) // 2, (size - image.height) // 2))
    return layer


def quality_badges(write):
    # Only the resolution badges use the 34 × 20 stroke grid.
    for badge in ("sd", "hd", "fhd", "qhd", "4k", "8k"):
        svg = HERE / "icons/contour/quality" / f"{badge}.svg"
        root = ElementTree.parse(svg).getroot()
        assert root.get("viewBox") == "0 0 34 20"
        xml = ['<vector xmlns:android="http://schemas.android.com/apk/res/android"',
               '    android:width="34dp" android:height="20dp" android:viewportWidth="34" android:viewportHeight="20">']
        for path in root.findall(".//{*}path"):
            x, y = path.get("transform", "translate(0 0)")[10:-1].split()
            width = path.get("stroke-width", root.find("{*}g").get("stroke-width"))
            xml.extend([
                f'    <group android:translateX="{x}" android:translateY="{y}">',
                f'        <path android:strokeColor="#FFFFFF" android:strokeWidth="{width}"',
                '            android:strokeLineCap="round" android:strokeLineJoin="round"',
                f'            android:pathData="{path.get("d")}"/>',
                '    </group>',
            ])
        xml.append('</vector>')
        write(ANDROID / "phone/src/main/res/drawable" / f"quality_{svg.stem}.xml", ("\n".join(xml) + "\n").encode())


def generate(write):
    quality_badges(write)
    for scene in sorted((ROOT / "brand/profiles").glob("*.svg")):
        write(ANDROID / "phone/src/main/res/drawable-nodpi" / f"profile_{scene.stem}.webp", raster(scene.read_text(), 384))
    for name, palette in PALETTE.items():
        key = name.lower().replace(" ", "_")
        mark, word = artwork(palette)
        # The moving film is drawn separately during launch. Keep the glass and
        # the reflection at full resolution through the push into the Studio O.
        lens, holes = re.subn(r' *<rect [^>]*width="11.4"[^>]*/>', '', mark)
        assert holes == 10
        for prefix, image in (("horizon", raster(mark, 256)), ("studio", raster(word, 1497)),
                              ("lens", raster(lens, 840))):
            write(RES / "drawable-nodpi" / f"{prefix}_{key}.webp", image)
            if prefix != "lens":  # the Mac app has no opening animation
                write(MAC / "Sources/MediaCore/Brand" / f"{prefix}_{key}.png", image)

        inside = mark.split(">", 1)[1].rsplit("</svg>", 1)[0]
        dock = raster(DOCK.replace("<!-- Horizon -->", inside), 1024)
        write(MAC / "Sources/MediaCore/Brand" / f"dock_{key}.png", dock)
        suffix = "" if name == "Mulberry" else "_" + key
        # 62 dp inside Android's 66 dp safe zone on a 108 dp canvas.
        write(RES / "drawable-xxxhdpi" / f"ic_foreground{suffix}.png", centred(raster(mark, 248), 432))
        adaptive = f"""<?xml version="1.0" encoding="utf-8"?>
<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@drawable/ic_background" />
    <foreground android:drawable="@drawable/ic_foreground{suffix}" />
</adaptive-icon>
"""
        write(RES / "mipmap-anydpi-v26" / f"ic_launcher{suffix}.xml", adaptive.encode())
        banner = Image.new("RGB", (640, 360), "#15151c")
        logo = raster(word, 508)
        banner.paste(logo, (66, (360 - logo.height) // 2), logo)
        write(ANDROID / "tv/src/main/res/drawable-xhdpi" / f"banner{suffix}.png", banner)
        if name == "Mulberry":
            write(MAC / "Resources/AppIcon.png", dock)
            write(HERE / "studio.svg", word.encode())
            # Keep the wordmark legible on documentation hosts with any page colour.
            panel = word.replace('viewBox="0 0 998 118"', 'viewBox="-66 -52 1130 222"')
            panel = panel.replace('>', '>\n  <rect x="-66" y="-52" width="1130" height="222" fill="#15151c"/>', 1)
            write(HERE / "studio-panel.svg", panel.encode())

    mark, _ = artwork(PALETTE["Mulberry"])
    tile = centred(raster(mark, 864), 1024, 220)
    for density, size in zip(("mdpi", "hdpi", "xhdpi", "xxhdpi", "xxxhdpi"), (48, 72, 96, 144, 192)):
        write(RES / f"mipmap-{density}/ic_launcher.png", tile.resize((size, size), Image.Resampling.LANCZOS))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="compare with committed outputs")
    args = parser.parse_args()

    def output(path, content):
        if args.check:
            if isinstance(content, bytes):
                same = path.read_bytes() == content
            else:
                with Image.open(path) as old:
                    same = old.size == content.size and old.tobytes() == content.tobytes()
            if not same:
                raise SystemExit(f"Stale asset: {path.relative_to(ROOT)}")
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(content, bytes):
                path.write_bytes(content)
            elif path.suffix == ".webp":  # the same pixels in two thirds of the bytes
                content.save(path, lossless=True, quality=100, method=6, exact=True)
            else:
                content.save(path, optimize=True)

    generate(output)
