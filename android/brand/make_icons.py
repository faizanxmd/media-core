#!/usr/bin/env python3
"""Draws the Android launcher icons and the TV banner from the machined Graphite disc.

Usage: make_icons.py        (needs Pillow; run from anywhere)

The disc is the one the apps draw (phone `Disc` in Theme.kt, Mac `DiscMark` in Theme.swift): a
brushed-metal ring (a sweep of greys, its brightest streak to the upper left), a dark well and a
bright hub. Writes, for both the TV app (`app`) and the phone (`phone`):

  res/drawable/ic_foreground.xml, ic_background.xml   the adaptive icon layers (vectors)
  res/mipmap-*/ic_launcher.png                         flat fallbacks, 48 dp at each density
  app res/drawable-xhdpi/banner.png                    the TV banner, disc and MEDIA CORE, 640 x 360

The macOS icon (`macos/scripts/make_icon.swift`) repeats these numbers by hand.
"""
import math
import os

from PIL import Image, ImageDraw, ImageFont

HERE = os.path.dirname(os.path.abspath(__file__))
ANDROID = os.path.dirname(HERE)
APPS = ["app", "phone"]

# The ring's sweep, clockwise from 3 o'clock after turning it by START degrees.
START = 20
SWEEP = [
    (0.0, "#2A2D33"), (0.078, "#8D929C"), (0.194, "#2B2E34"), (0.333, "#17191D"), (0.472, "#6F747E"),
    (0.556, "#CFD3DA"), (0.653, "#4A4E56"), (0.806, "#16181C"), (0.93, "#5C6069"), (1.0, "#2A2D33"),
]
WELL = 0.46          # well radius, in disc radii
HUB = 0.26           # hub radius
EDGE = 0.036         # hairline round the disc and the well, in disc radii
WELL_GRAD = ["#16181D", "#07080A"]          # centre (a little above the middle) to edge
HUB_GRAD = [(0.06, "#E8EEFF"), (0.14, "#9DB4FF"), (0.40, "#5677F5"), (0.72, "#2A3FC4"), (1.0, "#16226E")]  # blue core matching web.html
BG_TOP, BG_BOTTOM = "#1C1F27", "#0B0C0F"    # icon ground: raised graphite down to the app's background
PAPER, MUTED = "#F2F4F8", "#9BA1AE"

# Adaptive icons are 108 dp with the middle 66 dp always shown: the disc fills most of that.
VIEW, R = 108, 31


def rgb(h):
    h = h.lstrip("#")
    return tuple(int(h[i:i + 2], 16) for i in (0, 2, 4))


def lerp_stops(stops, t):
    t = min(1.0, max(0.0, t))
    for (a, ca), (b, cb) in zip(stops, stops[1:]):
        if t <= b:
            k = 0 if b == a else (t - a) / (b - a)
            ca, cb = rgb(ca), rgb(cb)
            return tuple(round(ca[i] + (cb[i] - ca[i]) * k) for i in range(3))
    return rgb(stops[-1][1])


# ---- vectors ----

def circle(cx, cy, r):
    return f"M{cx - r:g},{cy}a{r:g},{r:g} 0 1,0 {2 * r:g},0a{r:g},{r:g} 0 1,0 {-2 * r:g},0Z"


def argb(h, a=255):
    return "#%02X%s" % (a, h.lstrip("#").upper())


def foreground_xml():
    c = VIEW / 2
    well, hub, edge = R * WELL, R * HUB, round(R * EDGE, 3)
    sweep = "\n".join(f'                <item android:offset="{o:g}" android:color="{argb(col)}" />' for o, col in SWEEP)
    hub_items = "\n".join(f'                <item android:offset="{o:g}" android:color="{argb(col)}" />' for o, col in HUB_GRAD)
    return f'''<?xml version="1.0" encoding="utf-8"?>
<!-- Made by android/brand/make_icons.py: the machined Graphite disc (a metal ring, a dark well,
     a bright hub), the same one the apps draw. -->
<vector xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:aapt="http://schemas.android.com/aapt"
    android:width="108dp" android:height="108dp" android:viewportWidth="108" android:viewportHeight="108">
    <group android:rotation="{START}" android:pivotX="{c:g}" android:pivotY="{c:g}">
        <path android:pathData="{circle(c, c, R)}">
            <aapt:attr name="android:fillColor">
                <gradient android:type="sweep" android:centerX="{c:g}" android:centerY="{c:g}">
{sweep}
                </gradient>
            </aapt:attr>
        </path>
    </group>
    <path android:strokeColor="#38FFFFFF" android:strokeWidth="{edge:g}" android:pathData="{circle(c, c, R - edge / 2)}" />
    <path android:pathData="{circle(c, c, round(well, 3))}">
        <aapt:attr name="android:fillColor">
            <gradient android:type="radial" android:centerX="{c:g}" android:centerY="{round(c - well * 0.18, 3):g}"
                android:gradientRadius="{round(well, 3):g}">
                <item android:offset="0" android:color="{argb(WELL_GRAD[0])}" />
                <item android:offset="1" android:color="{argb(WELL_GRAD[1])}" />
            </gradient>
        </aapt:attr>
    </path>
    <path android:strokeColor="#3DFFFFFF" android:strokeWidth="{edge:g}" android:pathData="{circle(c, c, round(well, 3))}" />
    <path android:pathData="{circle(c, c, round(hub, 3))}">
        <aapt:attr name="android:fillColor">
            <gradient android:type="radial" android:centerX="{round(c - hub * 0.25, 3):g}"
                android:centerY="{round(c - hub * 0.25, 3):g}" android:gradientRadius="{round(hub * 1.25, 3):g}">
{hub_items}
            </gradient>
        </aapt:attr>
    </path>
</vector>
'''


def background_xml():
    return f'''<?xml version="1.0" encoding="utf-8"?>
<!-- Made by android/brand/make_icons.py: the icon's graphite ground. -->
<vector xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:aapt="http://schemas.android.com/aapt"
    android:width="108dp" android:height="108dp" android:viewportWidth="108" android:viewportHeight="108">
    <path android:pathData="M0,0h108v108h-108Z">
        <aapt:attr name="android:fillColor">
            <gradient android:type="linear" android:startX="54" android:startY="0" android:endX="54" android:endY="108">
                <item android:offset="0" android:color="{argb(BG_TOP)}" />
                <item android:offset="1" android:color="{argb(BG_BOTTOM)}" />
            </gradient>
        </aapt:attr>
    </path>
</vector>
'''


ADAPTIVE = '''<?xml version="1.0" encoding="utf-8"?>
<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@drawable/ic_background" />
    <foreground android:drawable="@drawable/ic_foreground" />
</adaptive-icon>
'''


# ---- pixels ----

def disc_image(diameter, ss=4):
    """The disc alone on transparency, `diameter` pixels wide (drawn `ss` times larger, then scaled down)."""
    n = diameter * ss
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    px = img.load()
    r = n / 2
    c = n / 2
    well, hub, edge = r * WELL, r * HUB, max(1.0, r * EDGE)
    wcx, wcy = c, c - well * 0.18
    hcx, hcy = c - hub * 0.25, c - hub * 0.25
    for y in range(n):
        dy = y + 0.5 - c
        for x in range(n):
            dx = x + 0.5 - c
            d = math.hypot(dx, dy)
            if d > r:
                continue
            if d <= hub:
                t = math.hypot(x + 0.5 - hcx, y + 0.5 - hcy) / (hub * 1.25)
                col = lerp_stops(HUB_GRAD, t)
            elif d <= well:
                t = math.hypot(x + 0.5 - wcx, y + 0.5 - wcy) / well
                col = lerp_stops([(0, WELL_GRAD[0]), (1, WELL_GRAD[1])], t)
                if d > well - edge:
                    col = mix(col, (255, 255, 255), 0.24)
            else:
                a = (math.degrees(math.atan2(dy, dx)) - START) % 360 / 360
                col = lerp_stops(SWEEP, a)
                if d > r - edge:
                    col = mix(col, (255, 255, 255), 0.22)
            px[x, y] = col + (255,)
    return img.resize((diameter, diameter), Image.LANCZOS)


def mix(a, b, k):
    return tuple(round(a[i] + (b[i] - a[i]) * k) for i in range(3))


def ground(w, h):
    top, bottom = rgb(BG_TOP), rgb(BG_BOTTOM)
    img = Image.new("RGBA", (w, h))
    d = ImageDraw.Draw(img)
    for y in range(h):
        d.line([(0, y), (w, y)], fill=mix(top, bottom, y / max(1, h - 1)) + (255,))
    return img


def legacy_icon(px):
    """A pre-adaptive launcher icon: the ground in a rounded square, the disc on it."""
    ss = 4
    n = px * ss
    tile = ground(n, n)
    mask = Image.new("L", (n, n), 0)
    inset = round(n * 0.04)
    ImageDraw.Draw(mask).rounded_rectangle([inset, inset, n - inset - 1, n - inset - 1], radius=round(n * 0.2), fill=255)
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    img.paste(tile, (0, 0), mask)
    img = img.resize((px, px), Image.LANCZOS)
    dd = round(px * 0.66)
    disc = disc_image(dd)
    img.alpha_composite(disc, ((px - dd) // 2, (px - dd) // 2))
    return img


def banner(path):
    """The TV banner: disc and MEDIA CORE (Inter, the apps' type) on the graphite ground."""
    w, h = 640, 360
    img = ground(w, h)
    font_path = os.path.join(ANDROID, "app/src/main/res/font/inter.ttf")
    if not os.path.exists(font_path):
        font_path = os.path.join(ANDROID, "phone/src/main/res/font/inter.ttf")
    size = 44
    bold = ImageFont.truetype(font_path, size)
    light = ImageFont.truetype(font_path, size)
    try:
        bold.set_variation_by_axes([32, 650])
        light.set_variation_by_axes([32, 300])
    except (OSError, ValueError):
        pass
    track = size * 0.2

    def word_width(text, font):
        return sum(font.getlength(ch) for ch in text) + track * (len(text) - 1)

    disc_d = 116
    gap_disc, gap_words = 30, size * 0.45
    total = disc_d + gap_disc + word_width("MEDIA", bold) + gap_words + word_width("CORE", light)
    x = (w - total) / 2
    img.alpha_composite(disc_image(disc_d), (round(x), (h - disc_d) // 2))
    x += disc_d + gap_disc
    d = ImageDraw.Draw(img)
    asc = bold.getbbox("M")
    baseline_y = h / 2 - (asc[3] + asc[1]) / 2
    for text, font, color in (("MEDIA", bold, PAPER), ("CORE", light, MUTED)):
        for ch in text:
            d.text((x, baseline_y), ch, font=font, fill=rgb(color))
            x += font.getlength(ch) + track
        x += gap_words - track
    img.convert("RGB").save(path, optimize=True)


DENSITIES = {"mdpi": 48, "hdpi": 72, "xhdpi": 96, "xxhdpi": 144, "xxxhdpi": 192}


def main():
    fg, bg = foreground_xml(), background_xml()
    icons = {name: legacy_icon(px) for name, px in DENSITIES.items()}
    for app in APPS:
        res = os.path.join(ANDROID, app, "src/main/res")
        os.makedirs(os.path.join(res, "drawable"), exist_ok=True)
        with open(os.path.join(res, "drawable/ic_foreground.xml"), "w") as f:
            f.write(fg)
        with open(os.path.join(res, "drawable/ic_background.xml"), "w") as f:
            f.write(bg)
        with open(os.path.join(res, "mipmap-anydpi-v26/ic_launcher.xml"), "w") as f:
            f.write(ADAPTIVE)
        for name, img in icons.items():
            d = os.path.join(res, f"mipmap-{name}")
            os.makedirs(d, exist_ok=True)
            img.save(os.path.join(d, "ic_launcher.png"), optimize=True)
    banner(os.path.join(ANDROID, "app/src/main/res/drawable-xhdpi/banner.png"))


if __name__ == "__main__":
    main()
