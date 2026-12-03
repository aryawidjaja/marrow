#!/usr/bin/env python3
"""Writes assets/how-light.svg and assets/how-dark.svg, the README's one diagram.

    python3 assets/diagram.py
"""
from pathlib import Path

THEMES = {
    "light": dict(ink="#1f2328", soft="#59636e", line="#afb8c1", box="#d1d9e0", fill="#f6f8fa", red="#d6304a"),
    "dark": dict(ink="#f0f6fc", soft="#9198a1", line="#656c76", box="#3d444d", fill="#151b23", red="#e5485f"),
}
SANS = "-apple-system,BlinkMacSystemFont,'Segoe UI','Noto Sans',Helvetica,Arial,sans-serif"
MONO = "ui-monospace,SFMono-Regular,'SF Mono',Menlo,Consolas,monospace"
W, H = 880, 262

AGENTS = [("Claude Code", 8), ("Codex", 78), ("Cursor, any MCP client", 148)]   # label, top
AGENT_X, AGENT_W, AGENT_H = 30, 190, 46
MID_X, MID_W = 318, 250
MCP_Y, DAEMON_Y, MID_H = 32, 164, 62
STORE_X, STORE_Y, STORE_W, STORE_H = 668, 8, 212, 218
STORE = [("SQLite", "FTS5, vectors, access grants"), ("Ledger", "append-only, hash-chained"), ("Markdown", "one exported file per memory")]


def draw(c):
    o = []

    def box(x, y, w, h, title, sub=None, mono=False):
        o.append(f'<rect x="{x + .5}" y="{y + .5}" width="{w - 1}" height="{h - 1}" rx="8" fill="{c["fill"]}" stroke="{c["box"]}"/>')
        ty = y + h / 2 + (5 if sub is None else -3)
        family = f' font-family="{MONO}"' if mono else ""
        o.append(f'<text x="{x + 16}" y="{ty:g}" font-size="14"{family} fill="{c["ink"]}">{title}</text>')
        if sub:
            o.append(f'<text x="{x + 16}" y="{ty + 17:g}" font-size="11.5" fill="{c["soft"]}">{sub}</text>')

    def line(d, colour=None, dash=False, head=True):
        colour = colour or c["line"]
        extra = ' stroke-dasharray="4 4"' if dash else ""
        marker = f' marker-end="url(#a-{colour[1:]})"' if head else ""
        o.append(f'<path d="{d}" fill="none" stroke="{colour}" stroke-width="1.25"{extra}{marker}/>')

    mcp_mid = MCP_Y + MID_H / 2
    for label, y in AGENTS:
        box(AGENT_X, y, AGENT_W, AGENT_H, label)
        ay = y + AGENT_H / 2
        right = AGENT_X + AGENT_W
        line(f"M{right} {ay} C{right + 50} {ay} {MID_X - 60} {mcp_mid} {MID_X - 5} {mcp_mid}")

    box(MID_X, MCP_Y, MID_W, MID_H, "marrow-mcp", "MCP server: memory and messaging tools", mono=True)
    box(MID_X, DAEMON_Y, MID_W, MID_H, "marrowd", "keeps and routes messages", mono=True)
    cx = MID_X + MID_W / 2
    line(f"M{cx} {MCP_Y + MID_H} V{DAEMON_Y - 5}")
    line(f"M{MID_X + MID_W} {mcp_mid} H{STORE_X - 5}")

    # the wake path: marrowd pushes a message into an idle Claude Code or Codex session
    # (a rail up the left edge, with a branch into each of the two sessions it can reach)
    dy = DAEMON_Y + MID_H / 2
    rail = 10
    top = AGENTS[0][1] + AGENT_H / 2
    line(f"M{MID_X} {dy} H{rail + 12} Q{rail} {dy} {rail} {dy - 12} V{top + 12} Q{rail} {top} {rail + 12} {top} H{AGENT_X - 5}", c["red"], dash=True)
    second = AGENTS[1][1] + AGENT_H / 2
    line(f"M{rail} {second} H{AGENT_X - 5}", c["red"], dash=True)
    o.append(f'<text x="{AGENT_X}" y="{dy + 18}" font-size="11" fill="{c["soft"]}">wakes idle Claude Code and Codex sessions</text>')

    o.append(f'<rect x="{STORE_X + .5}" y="{STORE_Y + .5}" width="{STORE_W - 1}" height="{STORE_H - 1}" rx="8" fill="{c["fill"]}" stroke="{c["box"]}"/>')
    o.append(f'<text x="{STORE_X + 16}" y="{STORE_Y + 28}" font-size="14" fill="{c["ink"]}">Project store <tspan font-family="{MONO}" font-size="12" fill="{c["soft"]}" dx="4">.marrow/</tspan></text>')
    for i, (name, sub) in enumerate(STORE):
        y = STORE_Y + 50 + i * 56
        o.append(f'<line x1="{STORE_X + 16}" x2="{STORE_X + STORE_W - 16}" y1="{y}" y2="{y}" stroke="{c["box"]}"/>')
        o.append(f'<text x="{STORE_X + 16}" y="{y + 24}" font-size="13" fill="{c["ink"]}">{name}</text>')
        o.append(f'<text x="{STORE_X + 16}" y="{y + 41}" font-size="11.5" fill="{c["soft"]}">{sub}</text>')

    def head(colour):
        return (f'<marker id="a-{colour[1:]}" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="9" markerHeight="9" orient="auto">'
                f'<path d="M1 1L7 4L1 7" fill="none" stroke="{colour}" stroke-width="1.25"/></marker>')

    label = ("Agents call marrow-mcp over MCP. It reads and writes the project store in .marrow: SQLite, a hash-chained ledger "
             "and a markdown export. marrowd routes messages and wakes idle Claude Code and Codex sessions.")
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}" font-family="{SANS}" role="img" aria-label="{label}">\n'
            f'<defs>{head(c["line"])}{head(c["red"])}</defs>\n' + "\n".join(o) + "\n</svg>\n")


if __name__ == "__main__":
    for theme, colours in THEMES.items():
        path = Path(__file__).parent / f"how-{theme}.svg"
        path.write_text(draw(colours))
        print("wrote", path.name)
