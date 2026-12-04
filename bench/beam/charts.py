#!/usr/bin/env python3
"""Renders the README's BEAM figures and benchmark text from results.json.

    python3 bench/beam/charts.py

Writes assets/bench-beam-{light,dark}.svg (figure 1, every system ranked) and
assets/bench-beam-categories-{light,dark}.svg (figure 2, memory-bound categories),
then rewrites the block between the bench:begin and bench:end markers in
README.md. Every number comes from results.json; to publish new results, edit
that file and run this again. Standard library only.

Figure 1 draws `measured` rows as solid bars (Marrow crimson, others grey) and
`self_reported` rows as hatched, outlined bars marked "self-reported". The
no-memory row is a reference line, not a ranked bar.
"""
import json
import re
from html import escape
from pathlib import Path

HERE = Path(__file__).parent
ROOT = HERE.parent.parent
DATA = json.loads((HERE / "results.json").read_text())

# own2 is figure 2's second Marrow mode; checked with the dataviz palette validator
# (grey is a deliberate neutral, so it fails the chroma floor by design).
THEMES = {
    "light": dict(ink="#1f2328", soft="#59636e", rule="#d1d9e0", other="#8b949e", own="#d6304a", own2="#8a1c2e"),
    "dark": dict(ink="#f0f6fc", soft="#9198a1", rule="#3d444d", other="#8b949e", own="#e5485f", own2="#f29aa7"),
}
SANS = "-apple-system,BlinkMacSystemFont,'Segoe UI','Noto Sans',Helvetica,Arial,sans-serif"
MONO = "ui-monospace,SFMono-Regular,'SF Mono',Menlo,Consolas,monospace"
W = 880

MEASURED = [r for r in DATA["measured"] if not r.get("reference")]
NO_MEMORY = next(r for r in DATA["measured"] if r.get("reference"))
SELF = DATA["self_reported"]["rows"]
CATS = DATA["categories"]
JUDGE = re.search(r"Answerer and judge: (?:\w+/)?(\S+?)\.(?:\s|$)", DATA["protocol"]).group(1)


def pct(score):
    return f"{score * 100:.1f}"


def points(x):
    """A difference in percentage points with a real minus sign, never -0.0."""
    s = f"{x * 100:.1f}"
    return "0.0" if s in ("0.0", "-0.0") else s.replace("-", "−")


def own(name):
    return name.startswith("Marrow")


def short(name):
    return name.replace("Marrow, ", "Marrow ").replace(" mode", "")


def measured_sub(r):
    """The small line under a measured row: how it stores."""
    if not own(r["system"]):
        return "measured here, its answers re-judged"
    tokens = re.search(r"\((\d+) tokens\)", r["storing"])
    if tokens:
        return f"{tokens.group(1)} model tokens to store"
    cost = re.search(r"\$[\d.]+", r["storing"]).group(0)
    model = r["storing"].split(" extraction")[0].strip()
    return f"~{cost}/conversation with {model}"


def figure1_rows():
    rows = [dict(name=r["system"] + (" (re-judged)" if not own(r["system"]) else ""), score=r["score"],
                 sub=measured_sub(r), kind="own" if own(r["system"]) else "other") for r in MEASURED]
    for r in SELF:
        name, _, paren = r["system"].partition(" (")
        if len(r["system"]) <= 32:  # short enough to keep whole, e.g. "past.dev (as published)"
            name, paren = r["system"], ""
        sub = "self-reported" + (f" · {paren.rstrip(')')}" if paren else "")
        rows.append(dict(name=name, score=r["score"], sub=sub, kind="self"))
    return sorted(rows, key=lambda r: -r["score"])


def bar(x0, top, width, height, r=4):
    """A bar anchored square at the baseline, rounded at the data end."""
    x1, bot = x0 + width, top + height
    r = min(r, width, height / 2)
    return (f"M{x0:g} {top:g}H{x1 - r:.1f}A{r} {r} 0 0 1 {x1:.1f} {top + r:g}"
            f"V{bot - r:g}A{r} {r} 0 0 1 {x1 - r:.1f} {bot:g}H{x0:g}Z")


def svg(theme, height, label, body):
    c = THEMES[theme]
    hatch = (f'<pattern id="sr-{theme}" width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(45)">'
             f'<rect width="5" height="5" fill="{c["other"]}" fill-opacity=".12"/>'
             f'<rect width="1.6" height="5" fill="{c["other"]}" fill-opacity=".75"/></pattern>')
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {height}" width="{W}" height="{height}" '
            f'font-family="{SANS}" role="img" aria-label="{escape(label)}">\n'
            f"<title>{escape(label)}</title>\n<defs>{hatch}</defs>\n" + "\n".join(body) + "\n</svg>\n")


def axis(c, x0, x1, y_top, y_bot, ticks=(0, 25, 50, 75, 100)):
    out = [f'<line x1="{x0}" x2="{x0}" y1="{y_top}" y2="{y_bot}" stroke="{c["soft"]}"/>']
    for t in ticks:
        x = x0 + (x1 - x0) * t / 100
        out.append(f'<line x1="{x:g}" x2="{x:g}" y1="{y_bot}" y2="{y_bot + 4}" stroke="{c["soft"]}"/>')
        out.append(f'<text x="{x:g}" y="{y_bot + 17}" font-family="{MONO}" font-size="11" fill="{c["soft"]}" text-anchor="middle">{t}</text>')
    return out


def figure1(theme):
    c = THEMES[theme]
    X0, X1, ROW, BAR = 300, 790, 40, 14
    rows = figure1_rows()
    body = [
        f'<text x="0" y="18" font-size="14" font-weight="600" fill="{c["ink"]}">{escape(DATA["benchmark"])} accuracy'
        f'<tspan font-weight="400" fill="{c["soft"]}" dx="8">share of questions answered correctly, %</tspan></text>',
    ]
    top = 56
    ref_x = X0 + (X1 - X0) * NO_MEMORY["score"]
    body.append(f'<text x="{ref_x:.1f}" y="{top - 8}" font-size="11" fill="{c["soft"]}" text-anchor="middle">'
                f'no memory, {pct(NO_MEMORY["score"])}%</text>')
    for i, r in enumerate(rows):
        mid = top + ROW * i + ROW / 2
        width = (X1 - X0) * r["score"]
        if r["kind"] == "self":
            look = f'fill="url(#sr-{theme})" stroke="{c["other"]}" stroke-width="1"'
            ink = c["soft"]
        else:
            look = f'fill="{c["own"] if r["kind"] == "own" else c["other"]}"'
            ink = c["ink"]
        weight = ' font-weight="600"' if r["kind"] == "own" else ""
        body += [
            f'<g><title>{escape(r["name"])}: {pct(r["score"])}% ({escape(r["sub"])})</title>',
            f'<text x="0" y="{mid - 2:g}" font-size="14"{weight} fill="{c["ink"]}">{escape(r["name"])}</text>',
            f'<text x="0" y="{mid + 13:g}" font-size="11.5" fill="{c["soft"]}">{escape(r["sub"])}</text>',
            f'<path d="{bar(X0, mid - BAR / 2, width, BAR)}" {look}/>',
            f'<text x="{X0 + width + 8:.1f}" y="{mid + 4.5:g}" font-family="{MONO}" font-size="13"{weight} fill="{ink}">{pct(r["score"])}</text>',
            "</g>",
        ]
    bot = top + ROW * len(rows)
    body.append(f'<line x1="{ref_x:.1f}" x2="{ref_x:.1f}" y1="{top - 4}" y2="{bot}" stroke="{c["soft"]}" stroke-dasharray="3 3"/>')
    body += axis(c, X0, X1, top, bot)

    y = bot + 44
    n, ref_n = DATA["n"], NO_MEMORY.get("n", DATA["n"])
    legend = [
        (f'<rect x="0" y="{{y}}" width="9" height="11" fill="{c["own"]}"/><rect x="11" y="{{y}}" width="9" height="11" fill="{c["other"]}"/>',
         f"Measured on one harness, {n} questions, same answer model and judge ({JUDGE})."),
        (f'<rect x="0.5" y="{{y}}" width="19" height="11" fill="url(#sr-{theme})" stroke="{c["other"]}"/>',
         "Self-reported by each system's authors, with their own models and judges. Not directly comparable."),
        (f'<line x1="10" x2="10" y1="{{y}}" y2="{{y11}}" stroke="{c["soft"]}" stroke-dasharray="3 3"/>',
         f"No memory: the same answer prompt with nothing retrieved ({ref_n} of {n} questions)."),
    ]
    for mark, words in legend:
        body.append(mark.format(y=y - 10, y11=y + 1))
        body.append(f'<text x="28" y="{y}" font-size="11.5" fill="{c["soft"]}">{escape(words)}</text>')
        y += 19
    return svg(theme, y - 6, figure1_alt(), body)


def figure1_alt():
    parts = [f"{r['name']} {pct(r['score'])}%" + (" (self-reported)" if r["kind"] == "self" else "") for r in figure1_rows()]
    return (f"Horizontal bar chart of {DATA['benchmark']} accuracy, highest first: " + "; ".join(parts)
            + f". Reference line: no memory, {pct(NO_MEMORY['score'])}%.")


def nice(cat):
    return cat.replace("multi_session", "multi-session").replace("_", " ").capitalize()


def figure2_groups():
    order = [k for k in CATS["_order"] if k in CATS["memory_bound"]]
    groups = [(nice(k), [CATS[r["system"]][k] for r in MEASURED]) for k in order]
    groups.append(("Memory-bound mean", [r["memory_bound"] for r in MEASURED]))
    return groups


def figure2(theme):
    c = THEMES[theme]
    X0, X1, BAR, GAP, PAD = 230, 790, 9, 4, 16
    colours = [c["own2"] if "no-LLM" in r["system"] else c["own"] if own(r["system"]) else c["other"] for r in MEASURED]
    names = [short(r["system"]) for r in MEASURED]
    body = [
        f'<text x="0" y="18" font-size="14" font-weight="600" fill="{c["ink"]}">Memory-bound categories'
        f'<tspan font-weight="400" fill="{c["soft"]}" dx="8">accuracy, %, systems measured on one harness</tspan></text>',
    ]
    x = 0
    for colour, name in zip(colours, names):
        body.append(f'<rect x="{x}" y="32" width="11" height="11" rx="2" fill="{colour}"/>')
        body.append(f'<text x="{x + 17}" y="42" font-size="12" fill="{c["ink"]}">{escape(name)}</text>')
        x += 17 + int(len(name) * 7.2) + 24
    top = y = 60
    group_h = len(MEASURED) * BAR + (len(MEASURED) - 1) * GAP
    groups = figure2_groups()
    for gi, (label, scores) in enumerate(groups):
        if gi == len(groups) - 1:
            body.append(f'<line x1="0" x2="{W}" y1="{y + 2}" y2="{y + 2}" stroke="{c["rule"]}"/>')
            y += 8
        y += PAD / 2
        weight = ' font-weight="600"' if gi == len(groups) - 1 else ""
        body.append(f'<text x="0" y="{y + group_h / 2 + 5:g}" font-size="13"{weight} fill="{c["ink"]}">{escape(label)}</text>')
        for name, colour, s in zip(names, colours, scores):
            width = (X1 - X0) * s
            body.append(f'<g><title>{escape(label)}, {escape(name)}: {pct(s)}%</title>'
                        f'<path d="{bar(X0, y, width, BAR, 3)}" fill="{colour}"/>'
                        f'<text x="{X0 + width + 6:.1f}" y="{y + 8:g}" font-family="{MONO}" font-size="10.5" fill="{c["ink"]}">{pct(s)}</text></g>')
            y += BAR + GAP
        y += PAD / 2 - GAP
    body += axis(c, X0, X1, top, y + 4)
    return svg(theme, y + 28, figure2_alt(), body)


def figure2_alt():
    names = [short(r["system"]) for r in MEASURED]
    parts = [f"{label}: " + ", ".join(f"{n} {pct(s)}%" for n, s in zip(names, scores)) for label, scores in figure2_groups()]
    return "Grouped bar chart of the memory-bound BEAM categories. " + "; ".join(parts) + "."


def readme_block():
    by = {r["system"]: r for r in MEASURED}
    past, cheap, nollm = by["past.dev"], by["Marrow, cheap-LLM mode"], by["Marrow, no-LLM mode"]
    vs = {p["b"]: p for p in DATA["paired"]}

    def behind(r):
        p = vs[r["system"]]
        return f"{points(abs(p['delta']))} points behind (95% CI {points(p['ci95'][0])} to {points(p['ci95'][1])})"

    picture = lambda stem, alt: [
        "<picture>",
        f'  <source media="(prefers-color-scheme: dark)" srcset="assets/{stem}-dark.svg">',
        f'  <img src="assets/{stem}-light.svg" width="880" alt="{escape(alt)}">',
        "</picture>",
    ]
    configs = "\n\n".join(
        f"# {short(r['system'])}\n" + "\n".join(s.strip() for s in r["config"].split(";"))
        for r in sorted(MEASURED, key=lambda r: "cheap" in r["system"]) if r.get("config")
    )
    out = [
        f"[{DATA['benchmark']}]({DATA['benchmark_url']}) asks questions about long chat histories that span many sessions,"
        " so it measures how much a model can answer from what a memory system retrieves.",
        "",
        f"We ran past.dev's [open harness]({DATA['harness_url']}) unchanged, with {JUDGE} as both the answer model and the"
        " judge. For past.dev we re-judged the answers it committed to that repository with the same judge.",
        "",
        f"Marrow in cheap-LLM mode scored {pct(cheap['score'])}% against past.dev's {pct(past['score'])}%, {behind(cheap)}."
        f" Marrow in no-LLM mode, which makes no model calls to store, scored {pct(nollm['score'])}%, {behind(nollm)}.",
        "",
        *picture("bench-beam", figure1_alt()),
        "",
        "<sub>Figure 1. Solid bars are the systems we ran on one harness. Hatched bars are each system's own published number, with"
        " different models and judges. The dashed line is the same prompt with nothing retrieved.</sub>",
        "",
        *picture("bench-beam-categories", figure2_alt()),
        "",
        "<sub>Figure 2. The categories that need retrieval, and their mean, which is the memory-bound score"
        " (note 3).</sub>",
        "",
        "<sub>" + " ".join(f"({i}) {escape(d, quote=False)}" for i, d in enumerate(DATA["disclosures"], 1))
        + f" Protocol: {escape(DATA['protocol'], quote=False)}</sub>",
        "",
        "To reproduce, run the harness with these Marrow settings. The cheap-LLM mode (`--enrich-all`) and"
        " `--whole-turn-tokens` are on the `feat/marrow-v2` branch and not in a release yet.",
        "",
        "```sh",
        configs,
        "```",
        "",
        "<details>",
        "<summary>Every number as a table</summary>",
        "",
        f"Measured on one harness ({DATA['run_date']}):",
        "",
        "| System | Accuracy | Memory-bound | Stores with | Runs | Notes |",
        "|---|--:|--:|---|---|---|",
    ]
    for r in DATA["measured"]:
        n = f" (n={r['n']})" if r.get("n") and r["n"] != DATA["n"] else ""
        out.append(f"| {r['system']}{n} | {pct(r['score'])} | {pct(r['memory_bound'])} | {r['storing']} | {r['runs']} | {r['note']} |")
    out += ["", "Paired difference from past.dev, conversation-clustered bootstrap:", "",
            "| System | Difference, points | 95% CI |", "|---|--:|--:|"]
    for p in DATA["paired"]:
        out.append(f"| {p['b']} | {points(p['delta'])} | {points(p['ci95'][0])} to {points(p['ci95'][1])} |")
    systems = [r["system"] for r in DATA["measured"]]
    out += ["", "By category (memory-bound categories marked *):", "",
            "| Category | " + " | ".join(systems) + " |", "|---|" + "--:|" * len(systems)]
    for k in CATS["_order"]:
        mark = " *" if k in CATS["memory_bound"] else ""
        out.append(f"| {nice(k)}{mark} | " + " | ".join(pct(CATS[s][k]) for s in systems) + " |")
    out += ["", f"Self-reported. {escape(DATA['self_reported']['_caveat'], quote=False)}", "",
            "| System | Accuracy | Setup | Source |", "|---|--:|---|---|"]
    for r in sorted(SELF, key=lambda r: -r["score"]):
        host = re.sub(r"^https?://(www\.)?([^/]+).*", r"\2", r["source"])
        out.append(f"| {r['system']} | {pct(r['score'])} | {r['setup']} | [{host}]({r['source']}) |")
    out += ["", "</details>"]
    return "\n".join(out)


BEGIN = "<!-- bench:begin (generated by bench/beam/charts.py from bench/beam/results.json) -->"
END = "<!-- bench:end -->"


def check():
    """Fails loudly if an edit breaks the honesty rules of figure 1."""
    svg1 = figure1("light")
    rows = figure1_rows()
    assert sum(r["kind"] == "self" for r in rows) == len(SELF)
    assert svg1.count(">self-reported") == len(SELF), "every self-reported row says so"
    assert NO_MEMORY["system"] not in [r["name"] for r in rows], "no memory is a reference line, not a bar"
    assert len({r["name"] for r in rows}) == len(rows), "row labels must be unambiguous"


def main():
    for theme in THEMES:
        for stem, draw in (("bench-beam", figure1), ("bench-beam-categories", figure2)):
            path = ROOT / "assets" / f"{stem}-{theme}.svg"
            path.write_text(draw(theme))
            print(f"wrote {path.relative_to(ROOT)}")

    readme = ROOT / "README.md"
    text = readme.read_text()
    if BEGIN in text and END in text:
        before, rest = text.split(BEGIN, 1)
        after = rest.split(END, 1)[1]
        readme.write_text(f"{before}{BEGIN}\n{readme_block()}\n{END}{after}")
        print("updated README.md")
    else:
        print("README.md has no bench:begin / bench:end markers; left untouched")


if __name__ == "__main__":
    check()
    main()
