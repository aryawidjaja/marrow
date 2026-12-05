#!/usr/bin/env bash
# UserPromptSubmit hook: messages addressed to THIS session that could not be pushed into it (each
# shown once, at most 5 lines), then a short delta of what other sessions are doing. `marrow watch
# --stdin` reads the hook payload and prints the hook JSON itself: one process, no jq. Fails open.
set -u
root="${CLAUDE_PROJECT_DIR:-.}"

marrow="$(command -v marrow || true)"
[ -z "$marrow" ] && [ -x "/opt/homebrew/bin/marrow" ] && marrow="/opt/homebrew/bin/marrow"
[ -z "$marrow" ] && [ -x "$HOME/.cargo/bin/marrow" ] && marrow="$HOME/.cargo/bin/marrow"
[ -z "$marrow" ] && [ -x "$HOME/.local/bin/marrow" ] && marrow="$HOME/.local/bin/marrow"
[ -z "$marrow" ] && [ -x "$root/target/release/marrow" ] && marrow="$root/target/release/marrow"
[ -z "$marrow" ] && exit 0

"$marrow" --root "$root" watch --stdin 2>/dev/null || true
exit 0
