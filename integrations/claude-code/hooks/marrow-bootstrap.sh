#!/usr/bin/env bash
# SessionStart hook: warm-start the session with a Marrow briefing (active claims + relevant
# memories) so it doesn't cold-start or re-scan. Fails open — never blocks the session.
set -u
root="${CLAUDE_PROJECT_DIR:-.}"

# Locate the marrow binary. Hooks run in a non-login shell that may NOT have ~/.cargo/bin on
# PATH, so check the usual install locations explicitly.
marrow="$(command -v marrow || true)"
[ -z "$marrow" ] && [ -x "/opt/homebrew/bin/marrow" ] && marrow="/opt/homebrew/bin/marrow"
[ -z "$marrow" ] && [ -x "$HOME/.cargo/bin/marrow" ] && marrow="$HOME/.cargo/bin/marrow"
[ -z "$marrow" ] && [ -x "$HOME/.local/bin/marrow" ] && marrow="$HOME/.local/bin/marrow"
[ -z "$marrow" ] && [ -x "$root/target/release/marrow" ] && marrow="$root/target/release/marrow"
[ -z "$marrow" ] && exit 0

# Register this session with marrowd so other agents (any vendor) can message and wake it. In the
# background: the daemon may need a moment to start and the briefing must not wait for it.
input="$(cat 2>/dev/null || true)"
printf '%s' "$input" | "$marrow" --root "$root" session register --vendor claude-code --stdin >/dev/null 2>&1 &

[ -d "$root/.marrow" ] || exit 0

# Consolidation merges memories, so it stays something the user asks for. The briefing points it out
# when duplicates have piled up; nothing here rewrites the brain behind their back.

brief="$("$marrow" --root "$root" bootstrap "resume work on this project" --by claude-code 2>/dev/null)" || exit 0
[ -n "$brief" ] || exit 0

# Drift nudge: if the binary was upgraded since setup last ran, tell the agent to finish the update.
# The stamp beside this script belongs to the setup that is running; a project's own stamp can be left
# over from hooks that are no longer registered. The plugin has none, so it falls back to the global one.
ver="$("$marrow" --version 2>/dev/null | awk '{print $NF}')"
stamp="$(cat "$(dirname "$0")/../.marrow-version" 2>/dev/null || cat "$HOME/.claude/.marrow-version" 2>/dev/null || true)"
if [ -n "$ver" ] && [ -n "$stamp" ] && [ "$ver" != "$stamp" ]; then
  brief="$brief

[marrow] binary is v$ver but this project was wired on v$stamp — run \`marrow setup --global\` (or \`marrow setup\` in a project wired on its own) and restart to refresh hooks + MCP."
fi

if command -v jq >/dev/null 2>&1; then
  jq -n --arg c "$brief" \
    '{hookSpecificOutput:{hookEventName:"SessionStart",additionalContext:("Marrow shared-brain briefing:\n"+$c)}}'
else
  printf 'Marrow shared-brain briefing:\n%s\n' "$brief"
fi
exit 0
