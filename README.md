<p align="center">
  <a href="https://www.marrow.works/"><img src="assets/header.svg" width="100%" alt="Marrow. One hive, every agent."></a>
</p>

<h1 align="center">Marrow</h1>

<p align="center">
  <b>One memory for every coding agent you run.</b><br>
  A local, open-source store that Claude Code, Codex, Cursor and any MCP client read and write,
  so what one session learns is there for the next one, in any tool, for you or a teammate.
</p>

<p align="center">
  Near-frontier memory accuracy. Zero external memory API fees. Entirely on your machine.<br>
  <sub>89.5% on <a href="#benchmark">BEAM-100K</a> fully local with the semantic build, 90.6% with optional
  extraction. Free and open source; no account, no telemetry.</sub>
</p>

<p align="center">
  <a href="https://github.com/aryawidjaja/marrow/releases/latest"><img src="https://img.shields.io/github/v/release/aryawidjaja/marrow?label=release&color=d6304a" alt="Latest release"></a>
  <a href="https://github.com/aryawidjaja/marrow/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/aryawidjaja/marrow/ci.yml?branch=main&label=ci" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-555" alt="License: AGPL-3.0"></a>
  <a href="https://modelcontextprotocol.io"><img src="https://img.shields.io/badge/MCP-server-555" alt="MCP server"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-555" alt="Platforms: macOS, Linux, Windows">
</p>

## Quickstart

```sh
# 1. Install the binaries (macOS, Linux x86_64). Windows: irm https://marrow.works/install.ps1 | iex
curl -fsSL https://marrow.works/install.sh | sh

# 2. Wire it into a project. This sets up Claude Code, and Codex if it is installed.
cd your-project
marrow setup

# 3. Restart your agent, work as usual, then see what it kept.
marrow status
```

In Claude Code you can install the plugin instead of running `marrow setup`. It brings the hooks
and the `mem_*` tools, and it still needs the binaries from step 1 on your `PATH`:

```
/plugin marketplace add aryawidjaja/marrow
/plugin install marrow@marrow
```

`marrow setup` adds hooks, registers the MCP server and writes a short guidance block into the
project's `CLAUDE.md`. From the next session on, the agent opens with a briefing of what earlier
sessions learned and saves new decisions as it works. The hooks need `jq`. `marrow uninstall`
removes the wiring and keeps your memories. Cursor and other MCP clients need a short manual step,
shown under [Integrations](#integrations).

The script installs the keyword-search build on macOS and Linux. The benchmark numbers come from the
semantic build, which adds on-device embeddings: `brew install aryawidjaja/marrow/marrow-semantic` on
macOS or Linux, or any Windows install. The embedding model (about 480 MB) downloads once, on first
use. `marrow status` shows which build you are running.

## What it does

### Recall instead of a growing prompt

Each memory is a fact or a decision, filed under an area of the project. A recall returns the best
matches and the memories linked to them, capped by default at 8 hits, 3 linked memories and 1,200
tokens, so it stays bounded however large the store gets. Search is keyword (BM25), combined with
on-device embeddings in builds that include them.

### Memory that notices when code changes

A memory can be anchored to a function or type in Rust, TypeScript, JavaScript, Python or Go. Marrow
fingerprints the symbol and marks the memory stale when its logic changes. Reformatting, comments
and moving the symbol to another file do not trigger it. Stale memories are listed in the session
briefing and by `marrow list-stale`.

### Agents that can reach each other

Sessions open rooms, ask questions and hand work over with the `mem_ask` and `mem_reply` tools. A local
daemon, `marrowd`, delivers each message and wakes an idle Claude Code or Codex session, so it
answers without waiting for you to type. Other clients (opencode, Cursor) see messages when they call `mem_inbox`. Agents can work through a
long task together for as long as it takes: there is no turn limit, and every message is kept. Reading
a long room back stays short (the newest messages in full, older ones one line each, any of them
opened in full on request). Courtesy replies ("ok", "thanks") and repeats never wake anyone.

### A team store that is private by default

On a shared store, each write is visible only to its author. An agent can nominate a memory for the
team; a person approves it with `marrow share approve`, and approval is refused if the memory
contains a secret. `marrow handover` writes a cited brief for whoever takes over, assembled from
the store and the ledger with no model call.

Everything an agent writes or recalls is appended to a hash-chained ledger that `marrow audit`
verifies, and `marrow-serve` opens a local dashboard where you can browse, edit and delete memories.

## Two ways to store

By default, storing calls no LLM. Text is indexed on your machine with SQLite FTS5 and, in builds
that include them, on-device embeddings, so writes cost no tokens and nothing leaves the machine.
The semantic build downloads its embedding model once, on first use. Marrow sends no telemetry;
[Privacy and data](https://www.marrow.works/docs/privacy) lists every network path.

`marrow enrich on` turns on an optional extraction pass at import time. A small model you choose
(any OpenAI-compatible endpoint; the default is Claude Haiku 5.5 through OpenRouter) pulls cited,
typed facts out of the text. At search time, a fact whose value changed over time is labelled with
when it was replaced. `marrow enrich off` switches it back, and `marrow enrich status` shows the
current mode. In Claude Code the same switch is the `/marrow-enrich` command. [Benchmark](#benchmark)
shows what each mode scores.

## Benchmark

<!-- bench:begin (generated by bench/beam/charts.py from bench/beam/results.json) -->
[BEAM-100K](https://arxiv.org/abs/2510.27246) asks questions about long chat histories that span many sessions, so it measures how much a model can answer from what a memory system retrieves.

We ran past.dev's [open harness](https://github.com/pastdotdev/benchmarks) unchanged, with gpt-5.6-luna as both the answer model and the judge. For past.dev we re-judged the answers it committed to that repository with the same judge.

Marrow with extraction on scored 90.6% against past.dev's 91.4%, 0.8 points behind (95% CI −1.6 to 0.0). With extraction off, the default, which makes no LLM calls to store, it scored 89.5%, 1.9 points behind (95% CI −3.0 to −0.7).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/bench-beam-dark.svg">
  <img src="assets/bench-beam-light.svg" width="880" alt="Horizontal bar chart of BEAM-100K accuracy, highest first: past.dev (as published) 92.1% (self-reported); past.dev (re-judged) 91.4%; Marrow, extraction on 90.6%; Marrow, extraction off 89.5%; Mastra Observational Memory 83.3% (self-reported); Exabase M-1 76.9% (self-reported); Hindsight 73.4% (self-reported); Honcho 63.0% (self-reported); BEAM paper, best baseline 35.8% (self-reported). Reference line: no memory, 51.1%.">
</picture>

<sub>Figure 1. Solid bars are the systems we ran on one harness. Hatched bars are each system's own published number, with different models and judges. The dashed line is the same prompt with nothing retrieved.</sub>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/bench-beam-categories-dark.svg">
  <img src="assets/bench-beam-categories-light.svg" width="880" alt="Grouped bar chart of the memory-bound BEAM categories. Information extraction: past.dev 94.4%, Marrow extraction on 87.3%, Marrow extraction off 87.2%; Knowledge update: past.dev 89.4%, Marrow extraction on 90.0%, Marrow extraction off 81.9%; Contradiction resolution: past.dev 74.7%, Marrow extraction on 74.7%, Marrow extraction off 71.6%; Multi-session reasoning: past.dev 67.9%, Marrow extraction on 67.7%, Marrow extraction off 70.5%; Summarization: past.dev 99.4%, Marrow extraction on 99.2%, Marrow extraction off 99.0%; Memory-bound mean: past.dev 85.1%, Marrow extraction on 83.8%, Marrow extraction off 82.0%.">
</picture>

<sub>Figure 2. The categories that need retrieval, and their mean, which is the memory-bound score (note 3).</sub>

<sub>(1) Marrow's settings were chosen by looking at results on these same 400 questions: conversations 1-5 for tuning, and all 20 while diagnosing losses. Read Marrow's numbers as best case on this split. (2) Each system was run once. Re-judging identical answers moves a 100-question score by about one point. (3) The harness's answer prompt includes hints from the gold annotations, so six categories score near 100% with no memory at all. Memory-bound is the mean of the five categories that need retrieval. (4) The no-memory row covers 160 of the 400 questions. (5) Both Marrow rows used the semantic build, which adds on-device embeddings. The Linux install script and the plain Homebrew formula search by keyword only and were not measured. Protocol: 20 conversations, 400 questions in 10 categories. Answerer and judge: openai/gpt-5.6-luna. Evidence budget 8,000 tokens, at most 100 results, recall as of each question's time. One run per system. Paired comparisons use a conversation-clustered bootstrap with 10,000 resamples.</sub>

Reproduce the runs: [bench/beam/README.md](bench/beam/README.md)

<details>
<summary>Every number as a table</summary>

Measured on one harness (2026-12-03):

| System | Accuracy | Memory-bound | Stores with | Runs | Notes |
|---|--:|--:|---|---|---|
| past.dev | 91.4 | 85.1 | LLM extraction at ingest | Hosted | Its committed answers, re-judged with the same judge as every other row. Published as 92.1% on 29 Sep 2026. |
| Marrow, extraction on | 90.6 | 83.8 | Claude Haiku 5.5 extraction, about $0.05 per conversation | Your machine | Same engine plus an opt-in extraction pass that stores typed, cited facts. |
| Marrow, extraction off | 89.5 | 82.0 | No LLM calls, on-device embeddings (0 tokens) | Your machine | SQLite full-text search plus on-device embeddings. |
| No memory (n=160) | 51.1 | 6.8 | None | n/a | The same answer prompt with nothing retrieved. Measured on 160 of the 400 questions (conversations 1-8). |

Paired difference from past.dev, conversation-clustered bootstrap:

| System | Difference, points | 95% CI |
|---|--:|--:|
| Marrow, extraction on | −0.8 | −1.6 to 0.0 |
| Marrow, extraction off | −1.9 | −3.0 to −0.7 |

By category (memory-bound categories marked *):

| Category | past.dev | Marrow, extraction on | Marrow, extraction off | No memory |
|---|--:|--:|--:|--:|
| Information extraction * | 94.4 | 87.3 | 87.2 | 0.0 |
| Knowledge update * | 89.4 | 90.0 | 81.9 | 0.0 |
| Contradiction resolution * | 74.7 | 74.7 | 71.6 | 1.6 |
| Multi-session reasoning * | 67.9 | 67.7 | 70.5 | 6.2 |
| Summarization * | 99.4 | 99.2 | 99.0 | 26.3 |
| Temporal reasoning | 95.6 | 96.9 | 94.4 | 98.4 |
| Abstention | 97.5 | 97.5 | 92.5 | 100.0 |
| Event ordering | 100.0 | 99.8 | 100.0 | 100.0 |
| Instruction following | 96.3 | 93.8 | 98.8 | 78.1 |
| Preference following | 98.8 | 99.4 | 99.4 | 100.0 |

Self-reported. Each vendor's own published BEAM-100K number, with its own answer model, judge and prompts. Not run on the harness above, so not directly comparable to the measured rows.

| System | Accuracy | Setup | Source |
|---|--:|---|---|
| past.dev (as published) | 92.1 | answerer and judge gpt-5.6-luna, same harness | [github.com](https://github.com/pastdotdev/benchmarks) |
| Mastra Observational Memory | 83.3 | answerer Claude Opus 5.5, judge Gemini 3 Flash | [mastra.ai](https://mastra.ai/research/observational-memory-beam) |
| Exabase M-1 | 76.9 | answerer Gemini 3 Flash | [webull.com](https://www.webull.com/news/15304952493908992) |
| Hindsight | 73.4 | answerer not stated | [hindsight.ai](https://hindsight.ai/oss/blog/2026/04/02/beam-sota) |
| Honcho | 63.0 | answerer Claude Haiku 4.5 agent | [espirai-blog.pages.dev](https://espirai-blog.pages.dev/research/Benchmarking-Honcho) |
| BEAM paper, best baseline (LIGHT, Llama-4-Maverick) | 35.8 | the paper's own harness and prompts | [arxiv.org](https://arxiv.org/abs/2510.27246) |

</details>
<!-- bench:end -->

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/how-dark.svg">
  <img src="assets/how-light.svg" width="880" alt="Agents call marrow-mcp over MCP. It reads and writes the project store in .marrow. marrowd routes messages and wakes idle Claude Code and Codex sessions.">
</picture>

- Each project has a `.marrow/` directory. SQLite holds the memories, the FTS5 and vector indexes
  and the access grants. Every memory is also exported as a markdown file under `.marrow/memory/`,
  and `marrow doctor` rebuilds the index from those files.
- In Claude Code, hooks brief the session when it starts and claim a file before an edit, so two
  sessions do not edit it at once. If Marrow or `jq` is missing, the hooks let the edit through. In
  Codex, hooks register the session and deliver messages when you type, between tool calls and at
  the end of a turn. Where Codex has no app-server socket to wake it (the VS Code extension), the
  end-of-turn hook keeps the turn open for up to nine minutes while Codex waits for an answer to
  its own question. Its `AGENTS.md` block tells it to call `mem_bootstrap` for the briefing.
- `marrowd` starts on demand, keeps the message store and the list of live sessions, and exits
  when idle. It runs on macOS and Linux. On Windows, messages arrive at the next turn.
- A project stays local until you run `marrow share`, which routes its memory tools to a
  `marrow-server` you host. Members authenticate with per-user tokens. See
  [deploy/](deploy/README.md).

## Integrations

| Client | Memory tools | Session briefing | Woken by a message | Setup |
|---|---|---|---|---|
| Claude Code | yes | automatic | yes | `marrow setup` |
| Codex | yes | on request | yes | `marrow setup` |
| opencode, Cursor, other MCP clients | yes | on request | no; they read `mem_inbox` | one line of config |
| Claude Desktop | yes | no | no | [`.mcpb` bundle](https://github.com/aryawidjaja/marrow/releases/latest) |

`marrow setup` wires Codex when it finds Codex installed. For Cursor or any other MCP client, add
the server yourself, for example in `.cursor/mcp.json`, and tell the agent in its rules file to call
`mem_bootstrap` when a session starts:

```json
{ "mcpServers": { "marrow": { "command": "marrow-mcp", "args": ["--root", "."] } } }
```

<details>
<summary>Other ways to install, and semantic search</summary>

```sh
brew install aryawidjaja/marrow/marrow             # macOS, Linux
brew install aryawidjaja/marrow/marrow-semantic    # the same, with on-device embeddings
scoop install https://github.com/aryawidjaja/marrow/releases/latest/download/marrow.json
cargo install --git https://github.com/aryawidjaja/marrow marrow-cli marrow-mcp marrow-daemon marrow-web marrow-server
```

Prebuilt binaries cover macOS (Apple silicon and Intel), Linux x86_64 and Windows x86_64. The
Windows build and the `marrow-semantic` formula include on-device embeddings
(`multilingual-e5-small`, downloaded on first use). The macOS and Linux binaries from `install.sh`
and the plain `marrow` formula search by keyword only. `marrow status` shows which mode you are in,
and `marrow embed fastembed` or `marrow embed none` switches it.

On Windows the hooks are shell scripts, so they need Git for Windows and `jq`.

</details>

<details>
<summary>Commands you may want to run yourself</summary>

```sh
marrow add --kind decision --topic jwt-expiry --area auth "We use 15-minute JWTs."
marrow recall "token expiry"           # matches, plus the memories linked to them
marrow list-stale --repo .             # memories whose anchored code has changed
marrow hub register --name api         # let other projects on this machine recall from this one
marrow hub recall "rate limiting"      # search every registered project
marrow who                             # live agent sessions
marrow send --to all "Freeze main until the release is cut."
marrow share queue                     # memories agents have nominated for the team
marrow handover --to alice             # a cited brief of what alice is allowed to see
marrow audit                           # verify the ledger's hash chain
```

`marrow --help` lists the rest.

</details>

## Support Marrow

Marrow is free and stays free. If it saves you time, you can
[sponsor it on GitHub](https://github.com/sponsors/aryawidjaja). Sponsorship pays for fixes, new
agent integrations and honest benchmarks.

## License

The engine in `crates/` is AGPL-3.0-only, and the Python backend in `python/marrow-anthropic` is
Apache-2.0. Calling Marrow from an agent over MCP or the CLI runs it as a separate process and does
not make your code a derivative work. A commercial license is available: see
[COMMERCIAL.md](COMMERCIAL.md).

[Website](https://www.marrow.works/) · [Releases](https://github.com/aryawidjaja/marrow/releases) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)
