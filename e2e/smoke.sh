#!/usr/bin/env bash
#
# End-to-end smoke test: builds the real binaries and exercises the whole product
# (CLI + MCP server) against a sample project, asserting on every step.
#
# Usage: e2e/smoke.sh
#   MARROW_SMOKE_BIN=<dir>  use already-built binaries (marrow, marrow-mcp, marrowd) from <dir>
#
# The whole run is sandboxed: HOME and every agent config dir point into a temp dir, and stub
# `claude` / `codex` CLIs sit first on PATH, so `marrow setup` exercises its registration path
# without ever being able to reach your real Claude Code or Codex configuration.

set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
marrow=""
sleepers=""
daemon_home=""
cleanup() {
  [ -n "$marrow" ] && "$marrow" daemon stop >/dev/null 2>&1
  [ -n "$sleepers" ] && kill $sleepers 2>/dev/null
  rm -rf "$work" "$daemon_home" # never $MARROW_HOME: before the sandbox is up that is the caller's
  return 0
}
trap cleanup EXIT

# --- Sandbox. Nothing below this block may see the real home. ---------------------------------
# cargo and rustup live under the real home; pin them before HOME moves.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$work/home"
export CLAUDE_CONFIG_DIR="$HOME/.claude" CODEX_HOME="$HOME/.codex"
export XDG_CONFIG_HOME="$HOME/.config" XDG_DATA_HOME="$HOME/.local/share"
export XDG_STATE_HOME="$HOME/.local/state" XDG_CACHE_HOME="$HOME/.cache"
# The messaging daemon gets a private, short home (unix socket paths are length-limited).
daemon_home="$(mktemp -d /tmp/marrow-smoke.XXXXXX)"
export MARROW_HOME="$daemon_home"
mkdir -p "$HOME" "$work/bin"
stub_log="$work/stub-calls.log"
: > "$stub_log"
for cli in claude codex; do
  printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$cli" "$stub_log" > "$work/bin/$cli"
  chmod +x "$work/bin/$cli"
done
export PATH="$work/bin:$PATH"
if [ "$(command -v claude)" != "$work/bin/claude" ] || [ "$(command -v codex)" != "$work/bin/codex" ]; then
  echo "FAIL sandbox: the stub claude/codex are not first on PATH; refusing to run" >&2
  exit 1
fi
unset CLAUDE_CODE_MESSAGING_SOCKET CLAUDE_CODE_MESSAGING_TOKEN MARROW_TOKEN MARROW_AGENT_PID

pass=0
check() { # check "<description>" "<haystack>" "<needle>"
  if printf '%s' "$2" | grep -qF -- "$3"; then
    printf '  ok   %s\n' "$1"
    pass=$((pass + 1))
  else
    printf '  FAIL %s\n    expected to find: %s\n    in: %s\n' "$1" "$3" "$2"
    exit 1
  fi
}

absent() { # absent "<description>" "<haystack>" "<needle>"
  if printf '%s' "$2" | grep -qF -- "$3"; then
    printf '  FAIL %s\n    did not expect: %s\n    in: %s\n' "$1" "$3" "$2"
    exit 1
  fi
  printf '  ok   %s\n' "$1"
  pass=$((pass + 1))
}

if [ -n "${MARROW_SMOKE_BIN:-}" ]; then
  bin="$MARROW_SMOKE_BIN"
else
  echo "==> Building release binaries"
  cargo build --release --quiet --manifest-path "$repo_root/Cargo.toml"
  bin="${CARGO_TARGET_DIR:-$repo_root/target}/release"
fi
for b in marrow marrow-mcp marrowd; do
  [ -x "$bin/$b" ] || { echo "FAIL missing binary: $bin/$b" >&2; exit 1; }
done
marrow="$bin/marrow"
marrow_mcp="$bin/marrow-mcp"

# The daemon logs wakes instead of contacting any vendor.
export MARROWD_WAKE_LOG="$MARROW_HOME/wakes.jsonl" MARROWD_BIN="$bin/marrowd"

echo "==> Creating a sample project"
proj="$work/project"
mkdir -p "$proj/src"
cat > "$proj/src/auth.rs" <<'RS'
pub fn issue_token(user: &str) -> String {
    format!("jwt:{user}")
}
RS
cat > "$proj/src/ratelimit.rs" <<'RS'
pub fn allow(requests: u32) -> bool {
    requests <= 100
}
RS

m() { "$marrow" --root "$proj" "$@"; }

echo "==> CLI: init and write memories"
check "init creates the store" "$(m init)" "Initialized"
check "add a plain decision" "$(m add --kind decision --topic storage 'Memories are stored as markdown files.')" ""
auth_id="$(m anchor --kind decision --topic auth --repo "$proj" --file src/auth.rs --symbol issue_token 'Auth issues a signed JWT string.' | tr -d '[:space:]')"
check "anchored auth decision got an id" "$auth_id" "01"
m anchor --kind fact --topic ratelimit --repo "$proj" --file src/ratelimit.rs --symbol allow 'The limiter allows up to 100 requests.' > /dev/null

echo "==> CLI: query and search"
check "query returns active decisions" "$(m query --kind decision)" "Auth issues a signed JWT"
check "full-text search finds a memory" "$(m search markdown)" "stored as markdown"
check "search miss returns nothing" "$(m search kubernetes)" "0 result(s)"
check "status counts memories" "$(m status)" "total: 3"

echo "==> CLI: validation rejects a bad write"
bad="$(m add --kind decision 'a decision with no topic' 2>&1 || true)"
check "decision without topic is rejected" "$bad" "topic"

echo "==> Staleness: the headline feature"
check "fresh anchors are not stale" "$(m list-stale --repo "$proj")" "0 stale anchor(s)"
# Change what issue_token actually does.
cat > "$proj/src/auth.rs" <<'RS'
pub fn issue_token(user: &str) -> String {
    format!("opaque:{user}:v2")
}
RS
stale="$(m list-stale --repo "$proj")"
check "changed code flags exactly one stale anchor" "$stale" "1 stale anchor(s)"
check "the stale anchor names the changed symbol" "$stale" "issue_token"
absent "the unrelated rate-limit anchor stays valid" "$stale" "allow"

echo "==> CLI: supersede keeps one active decision per topic"
new_id="$(m supersede "$auth_id" --kind decision --topic auth 'Auth now issues opaque tokens.' | tr -d '[:space:]')"
check "superseding query shows only the new decision" "$(m query --kind decision --topic auth)" "$new_id"
check "old decision is no longer active" "$(m query --kind decision --topic auth)" "1 result(s)"
check "superseded anchors stop producing stale noise" "$(m list-stale --repo "$proj")" "0 stale anchor(s)"

echo "==> CLI: doctor rebuilds the index from files"
rm -f "$proj/.marrow/.index/sqlite.db"
check "doctor reindexes every memory" "$(m doctor)" "Reindexed"
check "memories survive a reindex" "$(m status)" "total:"

echo "==> MCP server: a real stdio session"
session="$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"mem_search","arguments":{"text":"markdown"}}}' \
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"mem_list_stale","arguments":{}}}' \
  | "$marrow_mcp" --root "$proj")"
check "MCP handshake reports the protocol version" "$session" '"protocolVersion":"2025-06-18"'
check "MCP advertises the lean core catalog" "$session" '"name":"mem_bootstrap"'
check "MCP search returns the stored memory" "$session" "stored as markdown"
check "MCP also ignores superseded stale anchors" "$session" '{\"count\":0'

echo "==> Agent channel: marrowd sessions, push receipts, safe inbox, group replies"
channel_proj="$work/channel-project"
mkdir -p "$channel_proj"
"$marrow" --root "$channel_proj" init > /dev/null
channel_smoke="$(python3 - "$marrow_mcp" "$channel_proj" <<'EOF'
import json
import os
import re
import subprocess
import sys

mcp, root = sys.argv[1:]
sleepers = {n: subprocess.Popen(["sleep", "120"]) for n in ("alice", "bob", "carol")}
socks = {"alice": "/tmp/marrow-smoke-alice.sock", "bob": "/tmp/marrow-smoke-bob.sock", "carol": None}

def request(who, name, arguments, allow_error=False):
    env = dict(os.environ, MARROW_AGENT_PID=str(sleepers[who].pid))
    env.pop("CLAUDE_CODE_MESSAGING_SOCKET", None)
    if socks[who]:
        env["CLAUDE_CODE_MESSAGING_SOCKET"] = socks[who]
    wire = "\n".join([
        json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"clientInfo": {"name": "claude-code"}}}),
        json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}}),
        "",
    ])
    result = subprocess.run([mcp, "--root", root], input=wire, text=True,
                            capture_output=True, env=env, check=True)
    responses = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
    response = next(item for item in responses if item.get("id") == 2)["result"]
    if response.get("isError") and not allow_error:
        raise AssertionError(response)
    return response if allow_error else response["content"][0]["text"]

label = {}
for who in ("alice", "bob", "carol"):
    me = [l for l in request(who, "mem_who", {}).splitlines() if ", you)" in l]
    label[who] = me[0].split()[0]
assert len(set(label.values())) == 3, label
assert "next turn, you" in request("carol", "mem_who", {})

opened = request("alice", "mem_ask", {"to": [label["bob"]], "topic": "release-review", "body": "first question"})
assert f"{label['bob']} pushing" in opened, opened
room = re.search(r" in (r_\w+):", opened).group(1)
reused = request("alice", "mem_ask", {"to": [label["bob"]], "topic": "release-review", "body": "second question"})
assert f" in {room}:" in reused, reused

peek_one = request("bob", "mem_inbox", {})
assert peek_one == request("bob", "mem_inbox", {}), "peeking must not consume"
assert peek_one.startswith("2 unread"), peek_one
assert "acked through" in request("bob", "mem_inbox", {"ack": True})
assert request("bob", "mem_inbox", {}).startswith("no unread")

joined = request("carol", "mem_ask", {"room": room, "body": "joining the review"})
assert f"{label['alice']} pushing" in joined and f"{label['bob']} pushing" in joined, joined
reply = request("bob", "mem_reply", {"room": room, "body": "reply to the whole room"})
assert f"{label['carol']} recorded (no push path)" in reply, reply
ack = request("alice", "mem_reply", {"room": room, "body": "thanks!"})
assert "pushing" not in ack and "acknowledgement" in ack, ack

history = request("carol", "mem_inbox", {"room": room})
bodies = [l[2:] for l in history.splitlines() if l.startswith("> ")]
assert bodies == ["first question", "second question", "joining the review",
                  "reply to the whole room", "thanks!"], bodies

missing = request("alice", "mem_reply", {"room": "r_DOESNOTEXIST", "body": "must not disappear"}, allow_error=True)
assert missing["isError"] is True
for s in sleepers.values():
    s.kill()
print("sessions + push receipts + safe peek/ack + group replies + ack loop + history + rejection all passed")
EOF
)"
check "channel behavior survives real isolated MCP sessions" "$channel_smoke" "all passed"
check "the daemon pushed wakes (wake log, no vendor contacted)" "$(cat "$MARROWD_WAKE_LOG")" "first question"

echo "==> Messaging CLI: register, send, deliver, inbox, and an ack ping-pong that ends"
msg_proj="$work/msg-project"
mkdir -p "$msg_proj"
g() { "$marrow" --root "$msg_proj" "$@"; }
g init > /dev/null
sleep 300 & pid_a=$!
sleep 300 & pid_b=$!
sleepers="$pid_a $pid_b"
sock_a="/tmp/marrow-smoke-cli-a.sock" # never connected: the wake log stands in for the vendor
# Session A has a native wake path (a Claude Code messaging socket); B is hook-only.
reg_a="$(MARROW_AGENT_PID=$pid_a CLAUDE_CODE_MESSAGING_SOCKET=$sock_a g session register --external-id smoke-a)"
reg_b="$(MARROW_AGENT_PID=$pid_b g session register --external-id smoke-b)"
label_a="${reg_a%% *}"
label_b="${reg_b%% *}"
check "session A registered" "$reg_a" " s_"
check "session B registered" "$reg_b" " s_"
check "the daemon is up on the sandbox home" "$(g daemon status)" "running"
who="$(g who)"
check "who lists session A" "$who" "$label_a"
check "who lists session B" "$who" "$label_b"

wakes() { [ -f "$MARROWD_WAKE_LOG" ] && grep -c "$1" "$MARROWD_WAKE_LOG" || true; }
wait_wake() { # the wake pool is asynchronous: poll up to ~5 s
  for _ in $(seq 1 50); do
    [ "$(wakes "$1")" -ge 1 ] && return 0
    sleep 0.1
  done
  return 1
}
sent="$(g send --to all --topic smoke-cli 'Which of you owns the parser?')"
check "send pushes to the session with a wake path" "$sent" "$label_a pushing"
check "send records for the hook-only session" "$sent" "$label_b recorded"
room="$(printf '%s' "$sent" | sed -n 's/.* in \(r_[A-Za-z0-9_]*\):.*/\1/p')"
check "send reports the room" "$room" "r_"
wait_wake "owns the parser" || true
check "session A was woken exactly once" "[$(wakes 'owns the parser')]" "[1]"
check "room history holds the message" "$(g inbox --room "$room")" "owns the parser"
absent "a CLI with no terminal does not speak as the human" "$(g inbox --room "$room")" "human:"
check "the hook-only session gets it at its next turn" \
  "$(MARROW_AGENT_PID=$pid_b g watch --session smoke-b)" "owns the parser"

# The two agents now trade closing pleasantries. Every one is stored; none may wake anyone, or
# they would keep each other awake forever.
reply() { # reply <agent pid> <socket or ""> <body>
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"claude-code"}}}' \
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"mem_reply\",\"arguments\":{\"room\":\"$room\",\"body\":\"$3\"}}}" \
    | MARROW_AGENT_PID="$1" CLAUDE_CODE_MESSAGING_SOCKET="$2" "$marrow_mcp" --root "$msg_proj"
}
before="$(wc -l < "$MARROWD_WAKE_LOG" | tr -d ' ')"
check "an ack is stored, not pushed" "$(reply "$pid_b" "" 'done, thanks!')" "acknowledgement"
absent "the answering ack is not pushed either" "$(reply "$pid_a" "$sock_a" 'ok, sounds good')" "pushing"
absent "nor the next one" "$(reply "$pid_b" "" 'great, all set')" "pushing"
sleep 0.5
check "the ack ping-pong woke nobody" "[$(wc -l < "$MARROWD_WAKE_LOG" | tr -d ' ')]" "[$before]"
check "all three acks are in the room" "$(g inbox --room "$room")" "great, all set"
# The guard is not simply muting the room: a real question still wakes.
check "a real question still pushes" \
  "$(reply "$pid_b" "" 'Which branch should the fix go to?')" "$label_a pushing"
wait_wake "Which branch" || true
check "and it reaches the wake path" "[$(wakes 'Which branch')]" "[1]"
kill $sleepers 2>/dev/null || true
sleepers=""
check "the daemon stops on request" "$(g daemon stop)" "marrowd stopped"
check "and stays down until needed" "$(g daemon status)" "not running"

echo "==> Audit ledger: tamper-evident history"
m log --kind observe "noticed the auth change in review" > /dev/null
check "history records writes and observations" "$(m history)" "observe"
check "audit chain verifies clean" "$(m audit)" "audit ok"
# Tamper with a recorded summary on disk; the hash chain must catch it.
log_file="$proj/.marrow/episodic/log.jsonl"
sed -i.bak 's/noticed/forged/' "$log_file" 2>/dev/null || sed -i 's/noticed/forged/' "$log_file"
tampered_audit="$("$marrow" --root "$proj" audit 2>&1 || true)"
check "tampering breaks the audit chain" "$tampered_audit" "broken"

echo "==> Consolidation: detect and distill"
proj2="$work/project2"
mkdir -p "$proj2"
n() { "$marrow" --root "$proj2" "$@"; }
n init > /dev/null
n add --kind fact --topic a "the cache is invalidated on write" > /dev/null
n add --kind fact --topic b "the cache is invalidated on write" > /dev/null
check "consolidation detects the duplicate" "$(n consolidate --repo "$proj2")" "related memories: 1"
check "applying consolidation merges it" "$(n consolidate --repo "$proj2" --apply)" "1 merged"
check "no duplicates remain after merge" "$(n consolidate --repo "$proj2")" "related memories: 0"

echo "==> Coordination plane: one brain, many hands"
proj3="$work/project3"
mkdir -p "$proj3"
c() { "$marrow" --root "$proj3" "$@"; }
c init > /dev/null
claim_id="$(c claim "refactor auth" --session a --file src/auth.rs --project demo | tr -d '[:space:]')"
check "a claim is registered" "$(c claims)" "refactor auth"
check "a second agent sees the overlapping claim" "$(c claims --file src/auth.rs --project demo)" "1 active claim(s)"
check "a non-overlapping scope is free" "$(c claims --file src/billing.rs --project demo)" "0 active claim(s)"
c progress "wrote token issuer" --session a --file src/auth.rs > /dev/null
check "progress shows in the activity stream" "$(c activity)" "wrote token issuer"
c release "$claim_id" > /dev/null
check "released claims are no longer active" "$(c claims)" "0 active claim(s)"
# Releasing by session frees everything that session holds (auto-release on idle).
c claim "edit one" --session sx --file src/one.rs --project demo > /dev/null
c claim "edit two" --session sx --file src/two.rs --project demo > /dev/null
check "release --session frees all its claims" "$(c release --session sx)" "released 2 claim(s)"
check "no claims linger after session release" "$(c claims)" "0 active claim(s)"
check "bootstrap warm-starts a session" "$(c bootstrap 'work on auth' --project demo)" "goal: work on auth"
coord_session="$(printf '%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"mem_claim","arguments":{"session":"x","intent":"db work","files":["src/db.rs"],"project":"demo"}}}' \
  | "$marrow_mcp" --root "$proj3")"
check "MCP exposes the coordination tools" "$coord_session" '"id"'

echo "==> Hook scripts: claim, renew, release"
if command -v jq >/dev/null 2>&1; then
  # The plugin's copies, with this build first on PATH so no installed marrow is picked up.
  hook() { PATH="$bin:$PATH" CLAUDE_PROJECT_DIR="$proj3" "$repo_root/plugins/marrow/hooks/marrow-$1.sh"; }
  edit="{\"session_id\":\"hk\",\"tool_input\":{\"file_path\":\"$proj3/src/hooked.rs\"}}"
  printf '%s' "$edit" | hook guard
  check "the guard claims the repo-relative path" "$(c claims)" "[autoclaim] src/hooked.rs"
  printf '%s' "$edit" | hook progress
  check "an edit renews the claim the guard made" "$(c activity)" "renew: [autoclaim] src/hooked.rs"
  # A stop inside the continuation the distill hook caused may follow new edits.
  printf '{"session_id":"hk","stop_hook_active":true}' | hook release
  absent "a stop during the distill continuation still releases" "$(c claims)" "[autoclaim]"
  printf '%s' "$edit" | hook guard
  printf '{"session_id":"hk","hook_event_name":"SessionEnd","reason":"other"}' | hook release
  absent "ending the session releases its claims" "$(c claims)" "[autoclaim]"
fi

echo "==> Hive-mind: cross-session awareness (watch)"
proj_w="$work/projectw"
mkdir -p "$proj_w"
w() { "$marrow" --root "$proj_w" "$@"; }
w init > /dev/null
w claim "refactor auth" --session other --file src/auth.rs --project demo > /dev/null
w progress "edited the parser" --session other --file src/parser.rs > /dev/null
watch1="$(w watch --session me)"
check "watch surfaces another session's claim" "$watch1" "refactor auth"
check "watch surfaces another session's edit" "$watch1" "edited the parser"
check "watch notes active foreign claims" "$(w watch --session me)" "other session(s) hold active claims"

echo "==> Onboarding: seed an existing repo + capture prompt"
proj4="$work/project4"
mkdir -p "$proj4/docs"
echo "# Read me" > "$proj4/README.md"
echo "architecture notes" > "$proj4/docs/architecture.md"
o() { "$marrow" --root "$proj4" "$@"; }
o init > /dev/null
ingest_out="$(o ingest)"
check "ingest lists the existing README" "$ingest_out" "README.md"
check "ingest lists docs/ markdown" "$ingest_out" "docs/architecture.md"
check "ingest tells the agent to distill via mem_write" "$ingest_out" "mem_write"
check "empty-brain bootstrap nudges ingest" "$(o bootstrap 'resume' --project demo)" "marrow ingest"
onboard_session="$(printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"prompts/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"mem_ingest","arguments":{}}}' \
  | "$marrow_mcp" --root "$proj4")"
check "MCP advertises the save prompt" "$onboard_session" '"save"'
check "MCP mem_ingest returns the docs" "$onboard_session" "README.md"

echo "==> Setup: scaffolds hooks, slash command, guidance"
proj5="$work/project5"
mkdir -p "$proj5/.claude"
# Pre-existing settings.json with the user's own config — setup must MERGE, not clobber.
printf '{"model":"opus"}' > "$proj5/.claude/settings.json"
setup_out="$("$marrow" --root "$proj5" setup 2>&1 || true)"
check "setup reports the slash command" "$setup_out" "marrow-save.md"
check "setup wrote the /marrow-save command" "$(cat "$proj5/.claude/commands/marrow-save.md")" "mem_write"
check "setup installs the auto-distill hook" "$(ls "$proj5/.claude/hooks/")" "marrow-distill.sh"
check "setup installs the claim-release hook" "$(ls "$proj5/.claude/hooks/")" "marrow-release.sh"
check "settings wires the Stop hook" "$(cat "$proj5/.claude/settings.json")" "marrow-distill.sh"
check "setup stamps the version" "$(cat "$proj5/.claude/.marrow-version")" "."
# The drift nudge reads the stamp beside the running hook, not a project stamp left by unused hooks.
glob="$work/global/.claude"
mkdir -p "$glob/hooks" && cp "$proj5/.claude/hooks/marrow-bootstrap.sh" "$glob/hooks/"
cp "$proj5/.claude/.marrow-version" "$glob/.marrow-version"
cp "$proj5/.claude/.marrow-version" "$work/stamp.keep" && echo 0.0.1 > "$proj5/.claude/.marrow-version"
absent "global hook ignores a stale project stamp" "$(PATH="$bin:$PATH" CLAUDE_PROJECT_DIR="$proj5" "$glob/hooks/marrow-bootstrap.sh" </dev/null 2>&1)" "wired on"
check "project hook nudges on its own stale stamp" "$(CLAUDE_PROJECT_DIR="$proj5" "$proj5/.claude/hooks/marrow-bootstrap.sh" </dev/null 2>&1)" "wired on v0.0.1"
mv "$work/stamp.keep" "$proj5/.claude/.marrow-version"
check "guidance block tells the agent to recall + save" "$(cat "$proj5/CLAUDE.md")" "Save as you go"
merged="$(cat "$proj5/.claude/settings.json")"
check "setup merged hooks into existing settings.json" "$merged" "marrow-bootstrap.sh"
check "setup preserved the user's existing settings" "$merged" '"model"'
# Registration went to the stub CLI, with this build's server, and nowhere else.
check "setup registered the MCP server through the claude CLI" "$(cat "$stub_log")" "claude mcp add marrow -s user -- $marrow_mcp --root ."
check "setup wired the Codex MCP server" "$(cat "$proj5/.codex/config.toml")" "[mcp_servers.marrow]"
check "setup wired the Codex hooks" "$(cat "$proj5/.codex/hooks.json")" "session register --vendor codex --stdin"
check "setup wired the Codex mid-turn hook" "$(cat "$proj5/.codex/hooks.json")" "watch --event post-tool --vendor codex --stdin"
check "setup wired the Codex turn-end hook" "$(cat "$proj5/.codex/hooks.json")" "watch --event stop --vendor codex --stdin"
check "setup tells Codex users about its hooks" "$setup_out" "/hooks"
absent "setup no longer claims Codex has no hooks" "$setup_out" "Codex has no hooks"
unsetup_out="$("$marrow" --root "$proj5" uninstall 2>&1 || true)"
check "uninstall removes the Codex hooks" "$unsetup_out" "codex hooks -> removed"
check "uninstall removes the Claude hooks" "[$(ls "$proj5/.claude/hooks" 2>/dev/null)]" "[]"
check "uninstall keeps the user's own settings" "$(cat "$proj5/.claude/settings.json")" '"model"'
check "nothing was written to the sandbox's user-level agent config" "[$(ls -A "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" 2>/dev/null)]" "[]"

echo "==> Setup scopes: a project install and a global one side by side"
s5() { "$marrow" --root "$proj5" "$@" > /dev/null 2>&1 || true; }
s5 setup
check "project setup wires this project's Codex hooks" "$(cat "$proj5/.codex/hooks.json")" "--vendor codex --stdin"
s5 setup --global
check "global setup wires the user-level Codex hooks" "$(cat "$CODEX_HOME/hooks.json")" "--vendor codex --stdin"
absent "global setup takes this project's Codex hooks out" "$(cat "$proj5/.codex/hooks.json" 2>/dev/null)" "--vendor codex --stdin"
s5 uninstall --global
absent "global uninstall clears the user-level AGENTS.md" "$(cat "$CODEX_HOME/AGENTS.md" 2>/dev/null)" "marrow:begin"
check "global uninstall leaves the project's AGENTS.md alone" "$(cat "$proj5/AGENTS.md")" "marrow:begin"
s5 setup --global
: > "$stub_log"
s5 uninstall
check "project uninstall drops its own MCP registration" "$(cat "$stub_log")" "claude mcp remove marrow -s project"
absent "project uninstall keeps the global MCP server" "$(cat "$stub_log")" "claude mcp remove marrow -s user"
s5 uninstall --global
# Home is a project root too: setup run from there must keep the global hooks it finds or installs.
(cd "$HOME" && "$marrow" setup --global > /dev/null 2>&1 || true)
check "global setup run from home keeps the Codex hooks" "$(cat "$CODEX_HOME/hooks.json" 2>/dev/null)" "--vendor codex --stdin"
check "global setup run from home keeps the Claude hooks" "$(cat "$CLAUDE_CONFIG_DIR/settings.json" 2>/dev/null)" "marrow-bootstrap.sh"
(cd "$HOME" && "$marrow" setup > /dev/null 2>&1 || true)
check "project setup run from home keeps the global hooks" "$(cat "$CLAUDE_CONFIG_DIR/settings.json" 2>/dev/null)" "$CLAUDE_CONFIG_DIR/hooks/marrow-bootstrap.sh"
absent "project setup run from home does not repeat the global Codex guide" "$(cat "$HOME/AGENTS.md" 2>/dev/null)" "marrow:begin"
(cd "$HOME" && "$marrow" uninstall --global > /dev/null 2>&1 || true)
# A first setup in home, before ~/.claude exists, reached by a path spelled through a symlink.
rm -rf "$CLAUDE_CONFIG_DIR"
(cd "$HOME" && "$marrow" setup > /dev/null 2>&1 || true)
check "a first setup in home writes absolute hook paths" "$(cat "$CLAUDE_CONFIG_DIR/settings.json" 2>/dev/null)" "$CLAUDE_CONFIG_DIR/hooks/marrow-bootstrap.sh"
(cd "$HOME" && "$marrow" uninstall > /dev/null 2>&1 || true)
# The plugin enabled in one project only does not cover the others: global hooks still go in.
printf '{"enabledPlugins":{"marrow@marrow":true}}' > "$proj5/.claude/settings.json"
twice="$("$marrow" --root "$proj5" setup --global 2>&1 || true)"
check "global setup from a plugin project still wires the user-level hooks" "$(cat "$CLAUDE_CONFIG_DIR/settings.json" 2>/dev/null)" "marrow-bootstrap.sh"
check "global setup from a plugin project says that project may load Marrow twice" "$twice" "may load twice"
# Nor does it stand in for the user-scope MCP server the other projects use.
: > "$stub_log"
plugin_setup="$("$marrow" --root "$proj5" setup 2>&1 || true)"
absent "project setup with a project-only plugin keeps the user-scope MCP server" "$(cat "$stub_log")" "claude mcp remove marrow -s user"
check "project setup with a project-only plugin drops this project's own registration" "$(cat "$stub_log")" "claude mcp remove marrow -s project"
check "project setup with a project-only plugin warns of a double load" "$plugin_setup" "load twice"
s5 uninstall
s5 uninstall --global
rm -f "$proj5/.claude/settings.json"
# Global files setup cannot merge into: the project's hooks are then the only ones, so they stay.
s5 setup
mkdir -p "$CODEX_HOME" "$CLAUDE_CONFIG_DIR"
printf '[1]' > "$CODEX_HOME/hooks.json"
printf 'not json' > "$CLAUDE_CONFIG_DIR/settings.json"
s5 setup --global
check "a skipped global Codex install keeps the project's hooks" "$(cat "$proj5/.codex/hooks.json" 2>/dev/null)" "--vendor codex --stdin"
check "a skipped global Claude install keeps the project's hooks" "$(cat "$proj5/.claude/settings.json" 2>/dev/null)" "marrow-bootstrap.sh"
rm -f "$CODEX_HOME/hooks.json" "$CLAUDE_CONFIG_DIR/settings.json"
s5 uninstall --global
s5 uninstall

echo "==> Bare invocation: getting-started banner"
check "marrow with no args points to setup" "$("$marrow")" "marrow setup"

echo "==> Auto-consolidation: threshold-driven cleanup"
proj6="$work/project6"
mkdir -p "$proj6"
a() { "$marrow" --root "$proj6" "$@"; }
a init > /dev/null
check "below threshold, --if-due is a no-op" "$(a consolidate --if-due)" "not due"
for i in $(seq 1 20); do a add --kind fact --topic "t$i" "memory body number $i" > /dev/null; done
check "past threshold, bootstrap nudges consolidation" "$(a bootstrap 'resume' --project demo)" "maintenance:"
check "past threshold, --if-due applies" "$(a consolidate --if-due)" "applied:"
check "after a pass, --if-due is a no-op again" "$(a consolidate --if-due)" "not due"

echo "==> Dashboard: no JS handler references a missing element"
# A dangling getElementById() throws and takes the whole handler down with it. Catch it statically.
dangling="$(python3 - "$repo_root/crates/marrow-web/assets/dashboard.html" <<'EOF'
import re, sys
s = open(sys.argv[1], encoding="utf-8").read()
ids  = set(re.findall(r'id="([\w-]+)"', s))
used = set(re.findall(r'getElementById\("([\w-]+)"\)', s))
print(",".join(sorted(used - ids)))
EOF
)"
check "every getElementById target exists in the markup" "[$dangling]" "[]"

echo "==> Guidance only tells agents about tools they can actually see"
# The guidance we inject and publish must never name a tool that isn't advertised over MCP: the agent
# would be told to call something absent from its tool list.
phantom="$(python3 - "$repo_root" <<'EOF'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
tools = (root / "crates/marrow-mcp/src/tools.rs").read_text(encoding="utf-8")
grab = lambda name: re.search(rf"const {name}: &\[&str\] = &\[(.*?)\];", tools, re.S).group(1)
advertised = set(re.findall(r'"(mem_[a-z_]+)"', grab("CORE_TOOLS") + grab("HUB_TOOLS")))
named = set()
for f in ("llms.txt", "README.md", "integrations/README.md", "crates/marrow-cli/src/setup.rs"):
    named |= set(re.findall(r"mem_[a-z_]+", (root / f).read_text(encoding="utf-8")))
print(",".join(sorted(named - advertised)))
EOF
)"
check "no guidance names an unadvertised tool" "[$phantom]" "[]"

echo "==> Recall reaches memories that match none of the query's words"
far="$(a add --kind fact --topic key-rotation 'Signing keys rotate every 90 days.' | tr -d '[:space:]')"
near="$(a add --kind fact --topic webhook-signing "Webhooks are signed. See [[$far]]." | tr -d '[:space:]')"
a add --kind fact --topic session-tokens "Sessions use JWT. See [[$near]]." > /dev/null
check "the chain of links was actually built" "$far" "01"
# "JWT" appears only in the session note. key-rotation is two links away and shares no word with the
# query, so it can only come back if activation genuinely spread along the chain. Assert on the topic,
# never the id: the linking memory quotes the id verbatim in its own body, so an id would match the
# snippet of the memory that merely points AT it and the check would pass without spreading at all.
connected="$(a recall 'JWT' --connect 8)"
check "the directly linked memory surfaces" "$connected" "webhook-signing"
check "a memory two links away still surfaces" "$connected" "key-rotation"

echo "==> Handover brief and departure policy"
brief="$(a handover --to ed25519:successor)"
check "the handover brief has its sections" "$brief" "## Who knows what"
absent "the brief for someone else holds no private memory" "$brief" "Signing keys rotate"
check "the departure policy is readable by anyone" "$(a policy show)" 'private_memories = "stay-private"'
check "a departure is a dry run by default" "$(a departure ed25519:leaver)" "dry run"

printf '\nAll %d checks passed.\n' "$pass"
