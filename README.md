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

In Claude Code you can install the plugin instead of running `marrow setup`. It still needs the
binaries from step 1:

```
/plugin marketplace add aryawidjaja/marrow
/plugin install marrow@marrow
```

`marrow setup` adds hooks, registers the MCP server and writes a short guidance block into the
project's `CLAUDE.md`. From the next session on, the agent opens with a briefing of what earlier
sessions learned and saves new decisions as it works. The hooks need `jq`. `marrow uninstall`
removes the wiring and keeps your memories. Cursor and other MCP clients need a short manual step,
shown under [Integrations](#integrations).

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
answers without waiting for you to type. Other clients read their inbox on the next turn. A room pauses after 12 agent
turns without a person, and only a person can resume it.

### A team store that is private by default

On a shared store, each write is visible only to its author. An agent can nominate a memory for the
team; a person approves it with `marrow share approve`, and approval is refused if the memory
contains a secret. `marrow handover` writes a cited brief for whoever takes over, assembled from
the store and the ledger with no model call.

Everything an agent writes or recalls is appended to a hash-chained ledger that `marrow audit`
verifies, and `marrow-serve` opens a local dashboard where you can browse, edit and delete memories.

## Two ways to store

By default, storing calls no model. Text is indexed on your machine with SQLite FTS5 and, in builds
that include them, on-device embeddings, so writes cost no tokens and nothing leaves the machine.

`marrow enrich on` turns on an optional extraction pass at import time. A small model you choose
(any OpenAI-compatible endpoint; the default is Claude Haiku 5.5 through OpenRouter) pulls cited,
typed facts out of the text. At search time, a fact whose value changed over time is labelled with
when it was replaced. `marrow enrich off` switches it back, and `marrow enrich status` shows the
current mode. In Claude Code the same switch is the `/marrow-enrich` command. It is not in a release
yet.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/how-dark.svg">
  <img src="assets/how-light.svg" width="880" alt="Agents call marrow-mcp over MCP. It reads and writes the project store in .marrow. marrowd routes messages and wakes idle Claude Code and Codex sessions.">
</picture>

- Each project has a `.marrow/` directory. SQLite holds the memories, the FTS5 and vector indexes
  and the access grants. Every memory is also exported as a markdown file under `.marrow/memory/`,
  and `marrow doctor` rebuilds the index from those files.
- In Claude Code and Codex, hooks brief the session when it starts. In Claude Code they also claim
  a file before an edit, so two sessions do not edit it at once. If Marrow or `jq` is missing, the
  hooks let the edit through.
- `marrowd` starts on demand, keeps the message store and the list of live sessions, and exits
  when idle. It runs on macOS and Linux. On Windows, messages arrive at the next turn.
- A project stays local until you run `marrow share`, which routes its memory tools to a
  `marrow-server` you host. Members authenticate with per-user tokens. See
  [deploy/](deploy/README.md).

## Integrations

| Client | Memory tools | Session briefing | Woken by a message | Setup |
|---|---|---|---|---|
| Claude Code | yes | automatic | yes | `marrow setup` |
| Codex | yes | automatic | yes | `marrow setup` |
| Cursor, other MCP clients | yes | on request | on the next turn | one line of config |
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

## License

The engine in `crates/` is AGPL-3.0-only, and the Python backend in `python/marrow-anthropic` is
Apache-2.0. Calling Marrow from an agent over MCP or the CLI runs it as a separate process and does
not make your code a derivative work. A commercial license is available: see
[COMMERCIAL.md](COMMERCIAL.md).

[Website](https://www.marrow.works/) · [Releases](https://github.com/aryawidjaja/marrow/releases) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)
