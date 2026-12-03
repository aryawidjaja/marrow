---
description: Turn Marrow's LLM-assisted storing on or off, or show its status
argument-hint: on | off | status
allowed-tools: Bash(marrow enrich:*)
---

Run `marrow enrich $ARGUMENTS` from the project root (with no arguments it prints the status) and
show me its output exactly as printed. Do nothing else.

Turning it on makes `marrow import` send the conversation turns it imports to the configured LLM
endpoint, so only switch it when I asked for that.
