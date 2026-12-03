#!/usr/bin/env python3
"""Writes assets/header.svg: the animated halftone band at the top of the README.

A port of the canvas band on marrow.works. Rings of recall leave the mark and
swell the dots they pass. Dots at the same distance from the centre always look
the same, so each distance bin is one path with one CSS animation: about ninety
animated elements instead of fifteen hundred.

    python3 assets/header.py

Needs only the standard library. The mark is assets/brand/mark-white.png,
embedded so the file works as a plain <img>.
"""
import base64
import math
from pathlib import Path

HERE = Path(__file__).parent

W, H = 1000, 320
LABEL = "ONE HIVE · EVERY AGENT"
PITCH = 15          # lattice pitch
RINGS = 4           # rings in flight at once
WIDTH = 50          # ring thickness
SPEED = 0.09        # ring cycles per second
BIN = 6             # distance bin, px
STOPS = 14          # keyframes per loop
STILL = 0.42        # the frame shown under prefers-reduced-motion
CORNER = 14         # corner radius of the band
MARK = 60           # logo size
CRIMSON = (214, 48, 74)
EMBER = (255, 150, 166)

CX, CY = W / 2, H / 2
DISC = min(H * 0.86, W * 0.3)        # the resting disc around the mark
HOLE = 118                                 # calm pocket for the mark and its label
PERIOD = 1 / (SPEED * RINGS)         # four equal rings, so the loop is a quarter cycle


def in_band(x, y):
    """False in the four rounded-off corners."""
    dx = CORNER - min(x, W - x)
    dy = CORNER - min(y, H - y)
    return dx <= 0 or dy <= 0 or math.hypot(dx, dy) <= CORNER


def lattice():
    cols, rows = W // PITCH + 2, H // PITCH + 2
    off_x = (W - (cols - 1) * PITCH) / 2
    off_y = (H - (rows - 1) * PITCH) / 2
    for r in range(rows):
        for c in range(cols):
            # odd rows shift half a pitch: a hex lattice reads rounder
            x = off_x + c * PITCH + (PITCH / 2 if r % 2 else 0)
            y = off_y + r * PITCH
            if 0 <= x <= W and 0 <= y <= H and in_band(x, y):
                yield x, y


DOTS = list(lattice())
REACH = max(math.hypot(x - CX, y - CY) for x, y in DOTS)
SPAN = REACH + WIDTH * 1.6


def fronts(cycle):
    return [((cycle + i / RINGS) % 1) * SPAN for i in range(RINGS)]


def level(d, cycle):
    """Brightness 0..1 of a dot at distance d."""
    hole = min(1, max(0, d / HOLE - 0.86) / 0.42)
    base = max(0, 1 - (d / DISC) ** 1.7) * hole
    wave = max(math.exp(-(((d - f) / WIDTH) ** 2)) for f in fronts(cycle))
    wave *= 1 - 0.5 * (d / REACH)   # rings fade as they travel
    return min(1, base * 0.5 + wave * hole)


def look(v):
    """(stroke, stroke-width, stroke-opacity) for brightness v."""
    if v < 0.02:
        return "#d6304a", 1, 0
    mix = v * v
    rgb = [round(a + (b - a) * mix) for a, b in zip(CRIMSON, EMBER)]
    return "#%02x%02x%02x" % tuple(rgb), round(2 * (0.5 + v * 3.1), 2), round(0.1 + v * 0.85, 3)


def num(x):
    return f"{x:.1f}".rstrip("0").rstrip(".")


def build():
    bins = {}
    for x, y in DOTS:
        bins.setdefault(round(math.hypot(x - CX, y - CY) / BIN), []).append((x, y))

    css, paths = [], []
    for k in sorted(bins):
        d = k * BIN
        frames = [look(level(d, i / STOPS / RINGS)) for i in range(STOPS + 1)]
        if all(f[2] == 0 for f in frames):
            continue   # inside the pocket: never lit
        css.append(
            f"@keyframes k{k}{{"
            + "".join(
                f"{round(100 * i / STOPS, 2)}%{{stroke:{c};stroke-width:{w};stroke-opacity:{o}}}"
                for i, (c, w, o) in enumerate(frames)
            )
            + f"}}.k{k}{{animation:k{k} {PERIOD:.3f}s linear infinite}}"
        )
        c, w, o = look(level(d, STILL))
        dd = "".join(f"M{num(x)} {num(y)}h.01" for x, y in bins[k])
        paths.append(f'<path class="k{k}" stroke="{c}" stroke-width="{w}" stroke-opacity="{o}" d="{dd}"/>')

    # the core under the mark flares as each ring departs
    core = []
    for i in range(STOPS + 1):
        dep = max(math.exp(-((f / (WIDTH * 1.4)) ** 2)) for f in fronts(i / STOPS / RINGS))
        pct = round(100 * i / STOPS, 2)
        core.append((pct, round((74 + dep * 34) / 108, 3), round(dep, 3)))
    css.append("@keyframes core{" + "".join(f"{p}%{{transform:scale({s})}}" for p, s, _ in core) + "}")
    css.append("@keyframes flare{" + "".join(f"{p}%{{opacity:{o}}}" for p, _, o in core) + "}")
    css.append(f".core{{animation:core {PERIOD:.3f}s linear infinite}}")
    css.append(f".flare{{animation:flare {PERIOD:.3f}s linear infinite}}")
    css.append("@media (prefers-reduced-motion:reduce){*{animation:none!important}}")

    mark = base64.b64encode((HERE / "brand" / "mark-white.png").read_bytes()).decode()
    crimson = "rgb(%d,%d,%d)" % CRIMSON
    ember = "rgb(%d,%d,%d)" % EMBER
    top = CY - (MARK + 16 + 12) / 2   # mark, gap, label, centred as one block

    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" role="img" aria-label="Marrow. One hive, every agent.">
<defs>
<radialGradient id="mid" cx="{CX}" cy="{CY}" r="1" gradientUnits="userSpaceOnUse" gradientTransform="translate({CX} {CY}) scale({W * 0.46} {H * 0.86}) translate({-CX} {-CY})"><stop offset="0" stop-color="#150f0e"/><stop offset=".56" stop-color="#090707"/><stop offset="1" stop-color="#050404"/></radialGradient>
<radialGradient id="left" cx="0" cy="0" r="1" gradientUnits="userSpaceOnUse" gradientTransform="translate(0 {CY}) scale({W * 0.58} {H * 1.26})"><stop offset="0" stop-color="{crimson}" stop-opacity=".44"/><stop offset=".66" stop-color="{crimson}" stop-opacity="0"/></radialGradient>
<radialGradient id="right" cx="0" cy="0" r="1" gradientUnits="userSpaceOnUse" gradientTransform="translate({W} {CY}) scale({W * 0.58} {H * 1.26})"><stop offset="0" stop-color="rgb(178,30,54)" stop-opacity=".4"/><stop offset=".66" stop-color="rgb(178,30,54)" stop-opacity="0"/></radialGradient>
<radialGradient id="pocket" cx="0" cy="0" r="1" gradientUnits="userSpaceOnUse" gradientTransform="translate({CX} {CY}) scale({W * 0.2} {H * 0.42})"><stop offset=".26" stop-color="rgb(6,4,4)" stop-opacity=".92"/><stop offset=".8" stop-color="rgb(6,4,4)" stop-opacity="0"/></radialGradient>
<radialGradient id="glow"><stop offset="0" stop-color="{ember}" stop-opacity=".15"/><stop offset=".55" stop-color="{crimson}" stop-opacity=".09"/><stop offset="1" stop-color="{crimson}" stop-opacity="0"/></radialGradient>
<radialGradient id="hot"><stop offset="0" stop-color="{ember}" stop-opacity=".26"/><stop offset=".55" stop-color="{ember}" stop-opacity="0"/></radialGradient>
<filter id="halo" x="-60%" y="-60%" width="220%" height="220%"><feDropShadow dx="0" dy="0" stdDeviation="11" flood-color="{crimson}" flood-opacity=".55"/></filter>
</defs>
<style>{"".join(css)}</style>
<rect width="{W}" height="{H}" rx="{CORNER}" fill="#050404"/>
<rect width="{W}" height="{H}" rx="{CORNER}" fill="url(#mid)"/>
<rect width="{W}" height="{H}" rx="{CORNER}" fill="url(#right)"/>
<rect width="{W}" height="{H}" rx="{CORNER}" fill="url(#left)"/>
<g fill="none" stroke-linecap="round">
{chr(10).join(paths)}
</g>
<g transform="translate({CX} {CY})"><g class="core" transform="scale(.69)"><circle r="108" fill="url(#glow)"/><circle class="flare" r="108" fill="url(#hot)" opacity="0"/></g></g>
<rect width="{W}" height="{H}" rx="{CORNER}" fill="url(#pocket)"/>
<image x="{CX - MARK / 2}" y="{num(top)}" width="{MARK}" height="{MARK}" filter="url(#halo)" href="data:image/png;base64,{mark}"/>
<text x="{CX}" y="{num(top + MARK + 16 + 10)}" text-anchor="middle" fill="#fff" fill-opacity=".88" font-family="ui-monospace,SFMono-Regular,Menlo,Consolas,monospace" font-size="11" font-weight="600" letter-spacing="1.98">{LABEL}</text>
</svg>
"""


if __name__ == "__main__":
    out = HERE / "header.svg"
    out.write_text(build())
    print(f"{out.name}: {len(DOTS)} dots, {out.stat().st_size / 1024:.0f} KB, loop {PERIOD:.2f}s")
