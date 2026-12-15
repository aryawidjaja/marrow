//! Codex hooks (`<codex dir>/hooks.json`): SessionStart registers the session with marrowd so other
//! agents can wake it through the Codex app-server (its `session_id` is the thread id), and the
//! rest deliver messages that could not be pushed: UserPromptSubmit when the user types,
//! PostToolUse between tool calls mid-turn, and Stop at the end of a turn, as the next prompt.
//! Stop also holds the turn open while the agent waits for an answer and nothing can push into it
//! (the VS Code extension runs a private app-server with no control socket). Each calls the
//! `marrow` binary directly: one process per hook, no shell script, no jq.

use std::io::Write;
use std::path::Path;

use serde_json::{json, Value};

/// Marks a hook command as ours, so re-running setup replaces it instead of piling up.
const MARKER: &str = "--vendor codex --stdin";

fn command(bin_dir: &str, sub: &str) -> String {
    let bin = if bin_dir.is_empty() {
        "marrow".to_string()
    } else {
        Path::new(bin_dir)
            .join(format!("marrow{}", std::env::consts::EXE_SUFFIX))
            .to_string_lossy()
            .into_owned()
    };
    format!("\"{bin}\" {sub} {MARKER}")
}

fn is_ours(group: &Value) -> bool {
    group["hooks"].as_array().is_some_and(|hs| {
        hs.iter()
            .any(|h| h["command"].as_str().is_some_and(|c| c.contains(MARKER)))
    })
}

/// Merge Marrow's groups into an existing hooks.json text (other hooks kept). `None` if it is not
/// a JSON object.
fn merge(existing: &str, bin_dir: &str) -> Option<String> {
    let mut root: Value = if existing.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(existing).ok()?
    };
    let hooks = root
        .as_object_mut()?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    // Stop's timeout outlasts `watch --event stop`'s default 540 s wait, so Codex never kills it.
    for (event, sub, timeout) in [
        ("SessionStart", "session register", 5),
        ("UserPromptSubmit", "watch", 5),
        ("PostToolUse", "watch --event post-tool", 5),
        ("Stop", "watch --event stop", 600),
    ] {
        let groups = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()?;
        groups.retain(|g| !is_ours(g));
        groups.push(
            json!({"hooks": [{"type": "command", "command": command(bin_dir, sub), "timeout": timeout}]}),
        );
    }
    serde_json::to_string_pretty(&root).ok()
}

/// Install (or refresh) the Codex hooks in `codex_dir/hooks.json`. False when the file could not
/// be merged into, so Marrow's hooks are not in it.
pub fn install(
    codex_dir: &Path,
    bin_dir: &str,
    label: &str,
    out: &mut impl Write,
) -> Result<bool, String> {
    // Codex runs user and project hooks together: install at one level only, so a session is
    // never registered (or its mail injected) twice.
    let user = std::env::var_os("CODEX_HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| std::path::PathBuf::from(h).join(".codex"))
        });
    if let Some(user) = user.filter(|u| !crate::setup::same_dir(u, codex_dir)) {
        let global = std::fs::read_to_string(user.join("hooks.json")).unwrap_or_default();
        if global.contains(MARKER) {
            writeln!(out, "  codex hooks -> provided by your global setup").ok();
            return Ok(true);
        }
    }
    let path = codex_dir.join("hooks.json");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let Some(merged) = merge(&existing, bin_dir) else {
        writeln!(
            out,
            "  codex hooks -> {label}/hooks.json is not a JSON object; skipped"
        )
        .ok();
        return Ok(false);
    };
    std::fs::create_dir_all(codex_dir).map_err(|e| e.to_string())?;
    let tmp = codex_dir.join("hooks.json.marrow-tmp");
    std::fs::write(&tmp, merged + "\n").map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    writeln!(
        out,
        "  codex hooks -> {label}/hooks.json (session register + message delivery while working and at turn end; approve them once with /hooks in Codex)"
    )
    .ok();
    Ok(true)
}

/// Take Marrow's groups out of a hooks.json text, dropping events left empty. `None` when there
/// is nothing of ours in it (or it is not ours to parse).
fn strip(existing: &str) -> Option<String> {
    if !existing.contains(MARKER) {
        return None;
    }
    let mut root: Value = serde_json::from_str(existing).ok()?;
    let hooks = root.get_mut("hooks")?.as_object_mut()?;
    for groups in hooks.values_mut().filter_map(Value::as_array_mut) {
        groups.retain(|g| !is_ours(g));
    }
    hooks.retain(|_, g| !g.as_array().is_some_and(|a| a.is_empty()));
    if hooks.is_empty() {
        root.as_object_mut()?.remove("hooks");
    }
    serde_json::to_string_pretty(&root).ok()
}

/// Remove Marrow's hooks from `codex_dir/hooks.json` (the file too, if nothing else is in it).
/// True when something was removed.
pub fn uninstall(codex_dir: &Path) -> Result<bool, String> {
    let path = codex_dir.join("hooks.json");
    let Some(stripped) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|existing| strip(&existing))
    else {
        return Ok(false);
    };
    if stripped.trim() == "{}" {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    } else {
        let tmp = codex_dir.join("hooks.json.marrow-tmp");
        std::fs::write(&tmp, stripped + "\n").map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_strips_only_marrows_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        assert!(!uninstall(dir.path()).unwrap(), "nothing installed");

        // Ours alone: the file goes with them.
        std::fs::write(&path, merge("", "/opt/bin").unwrap()).unwrap();
        assert!(uninstall(dir.path()).unwrap());
        assert!(!path.exists());

        // Next to the user's own hooks and settings: only ours go.
        let theirs = r#"{"model":"x","hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}],
            "SessionStart":[{"hooks":[{"type":"command","command":"other"}]}]}}"#;
        std::fs::write(&path, merge(theirs, "").unwrap()).unwrap();
        assert!(uninstall(dir.path()).unwrap());
        let left: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let before: Value = serde_json::from_str(theirs).unwrap();
        assert_eq!(left, before);
        assert!(!uninstall(dir.path()).unwrap(), "idempotent");
    }

    #[test]
    fn merge_keeps_other_hooks_and_is_idempotent() {
        let existing = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}],
            "SessionStart":[{"hooks":[{"type":"command","command":"other"}]}]}}"#;
        let once = merge(existing, "/opt/bin").unwrap();
        let twice = merge(&once, "/opt/bin").unwrap();
        assert_eq!(once, twice);
        let v: Value = serde_json::from_str(&twice).unwrap();
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        let cmd = v["hooks"]["SessionStart"][1]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        // Built the same way as the product (Windows joins with `\` and adds `.exe`).
        let bin = Path::new("/opt/bin").join(format!("marrow{}", std::env::consts::EXE_SUFFIX));
        assert!(
            cmd.contains(&*bin.to_string_lossy())
                && cmd.ends_with("session register --vendor codex --stdin")
        );
        assert!(merge("[1]", "").is_none());
        let fresh: Value = serde_json::from_str(&merge("", "").unwrap()).unwrap();
        for (event, sub) in [
            ("UserPromptSubmit", "watch --vendor"),
            ("PostToolUse", "watch --event post-tool --vendor"),
            ("Stop", "watch --event stop --vendor"),
        ] {
            let h = &fresh["hooks"][event][0]["hooks"][0];
            assert!(h["command"].as_str().unwrap().contains(sub), "{event}");
        }
        assert_eq!(fresh["hooks"]["Stop"][0]["hooks"][0]["timeout"], 600);
    }
}
