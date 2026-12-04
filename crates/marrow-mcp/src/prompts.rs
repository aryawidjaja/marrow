//! MCP prompt templates. Clients surface these as reusable commands (Claude Code shows them as
//! `/mcp__marrow__<name>`), so a user can trigger them without typing the instruction by hand.

use serde_json::{json, Value};

const SAVE: &str =
    "Review our conversation so far and save what's worth remembering to the Marrow \
shared brain, so the next session inherits it. For each durable decision, fact, or gotcha: call \
mem_recall first and skip anything already stored, then save it with mem_write (kind `decision` or \
`fact`, a short topic). Distill — capture the conclusion and the why, not the transcript. When \
done, briefly list what you saved.";

/// The prompt catalog advertised via `prompts/list`.
pub fn definitions() -> Value {
    json!([
        {
            "name": "save",
            "description": "Save this session's durable decisions and facts to the Marrow shared brain.",
            "arguments": []
        },
        {
            "name": "enrich",
            "description": "Turn Marrow's LLM-assisted storing on or off, or show its status.",
            "arguments": [
                {"name": "mode", "description": "on, off or status (default status)", "required": false}
            ]
        }
    ])
}

/// The full prompt for `prompts/get`, or `None` if the name is unknown.
pub fn get(name: &str, args: Option<&Value>) -> Option<Value> {
    match name {
        "enrich" => {
            // Only the three known words reach the command line the agent is asked to run.
            let mode = args
                .and_then(|a| a.get("mode"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|m| ["on", "off"].contains(m))
                .unwrap_or("status");
            let text = format!(
                "Run `marrow enrich {mode}` in the project root with your shell tool and show me \
its output exactly as printed. Do nothing else. (The switch lives in the CLI on purpose: turning it \
on makes `marrow import` send conversation turns to an LLM endpoint, so it is the user's call.)"
            );
            Some(json!({
                "description": "Turn Marrow's LLM-assisted storing on or off, or show its status.",
                "messages": [
                    {"role": "user", "content": {"type": "text", "text": text}}
                ]
            }))
        }
        "save" => Some(json!({
            "description": "Save this session's durable decisions and facts to the Marrow shared brain.",
            "messages": [
                {"role": "user", "content": {"type": "text", "text": SAVE}}
            ]
        })),
        _ => None,
    }
}
