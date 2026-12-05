#!/usr/bin/env bash
# Stop and SessionEnd hook: when this session goes idle (finished a turn) or ends, release the file
# claims it auto-grabbed while editing, so other sessions aren't blocked on files it's no longer
# touching. Active work re-claims on the next edit; a claim's TTL is the backstop if a session dies.
# It also runs on the stop that follows a Stop-hook continuation: the agent may have edited in between.
# Always on, fail-open.
set -u
root="${CLAUDE_PROJECT_DIR:-.}"
marrow="$(command -v marrow || true)"
[ -z "$marrow" ] && [ -x "/opt/homebrew/bin/marrow" ] && marrow="/opt/homebrew/bin/marrow"
[ -z "$marrow" ] && [ -x "$HOME/.cargo/bin/marrow" ] && marrow="$HOME/.cargo/bin/marrow"
[ -z "$marrow" ] && [ -x "$HOME/.local/bin/marrow" ] && marrow="$HOME/.local/bin/marrow"
[ -z "$marrow" ] && [ -x "$root/target/release/marrow" ] && marrow="$root/target/release/marrow"
[ -z "$marrow" ] && exit 0
command -v jq >/dev/null 2>&1 || exit 0
[ -d "$root/.marrow" ] || exit 0

input="$(cat 2>/dev/null || true)"
session="$(printf '%s' "$input" | jq -r '.session_id // empty')"
[ -n "$session" ] || exit 0

"$marrow" --root "$root" release --session "$session" --by marrow-guard >/dev/null 2>&1 || true
exit 0
