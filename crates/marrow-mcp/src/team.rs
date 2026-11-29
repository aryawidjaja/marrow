//! The team-brain surface: who a call reads as, `mem_share` (nominate a memory for the team; a human
//! approves with `marrow share approve`), and the owner's read audit (`mem_audit_reads`, hidden
//! from the default catalogue).

use std::cell::RefCell;
use std::path::Path;

use marrow_memdocs::Memory;
use marrow_store::{Store, Viewer};
use serde_json::{json, Value};

thread_local! {
    /// The viewer of the call running on this thread; `None` is the local store owner.
    static VIEWER: RefCell<Option<Viewer>> = const { RefCell::new(None) };
}

/// Clears the viewer even if the call panics, so a pooled server thread never serves the next
/// request as the previous caller.
struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        VIEWER.with(|v| *v.borrow_mut() = None);
    }
}

/// Run a space tool as `viewer` (the served backbone: the request's token principal; the admin
/// token is the store owner). Every retrieval lane of the call is filtered for that viewer.
pub fn call_as(root: &Path, name: &str, args: &Value, viewer: Viewer) -> Result<String, String> {
    VIEWER.with(|v| *v.borrow_mut() = Some(viewer));
    let _reset = Reset;
    crate::tools::call_in_space(root, name, args)
}

/// Point a (cached, shared) store handle at this call's viewer, attributing reads to `tool`.
pub(crate) fn apply(store: &Store, tool: &str) {
    store.set_viewer(VIEWER.with(|v| v.borrow().clone()), tool);
}

pub(crate) fn definitions() -> Vec<Value> {
    vec![
        json!({"name": "mem_share", "description": "Nominate your memory for the team; a human approves.", "inputSchema": {
            "type": "object",
            "properties": {"id": {"type": "string"}, "reason": {"type": "string"}},
            "required": ["id"]
        }}),
        json!({"name": "mem_audit_reads", "description": "Who read your memories, newest first.", "inputSchema": {
            "type": "object",
            "properties": {"limit": {"type": "integer"}}
        }}),
    ]
}

/// The team tools, or `None` when `name` is not one of them.
pub(crate) fn run(store: &Store, name: &str, args: &Value) -> Option<Result<String, String>> {
    match name {
        "mem_share" => Some(share(store, args)),
        "mem_audit_reads" => Some(audit_reads(store, args)),
        _ => None,
    }
}

/// `mem_write` with `visibility: "team"` nominates the new memory rather than publishing it: only
/// a human makes a memory team-visible.
pub(crate) fn after_write(store: &Store, id: String, args: &Value) -> Result<String, String> {
    if args.get("visibility").and_then(Value::as_str) != Some("team") {
        return Ok(id);
    }
    let by = crate::tools::author(args);
    let findings = store
        .nominate(&id, "written for the team", &by)
        .map_err(|e| e.to_string())?;
    Ok(format!("{id}\n{}", nominated(&id, &findings)))
}

fn share(store: &Store, args: &Value) -> Result<String, String> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing required argument: id")?;
    let reason = args.get("reason").and_then(Value::as_str).unwrap_or("");
    let by = crate::tools::author(args);
    let findings = store.nominate(id, reason, &by).map_err(|e| e.to_string())?;
    Ok(nominated(id, &findings))
}

fn nominated(id: &str, findings: &[marrow_store::Finding]) -> String {
    let mut out =
        format!("{id} nominated; private until its owner runs `marrow share approve {id}`\n");
    let blocking: Vec<&str> = findings
        .iter()
        .filter(|f| f.blocking)
        .map(|f| f.kind)
        .collect();
    if !blocking.is_empty() {
        out.push_str(&format!(
            "blocked: looks like it contains secrets ({}); supersede it without them\n",
            blocking.join(", ")
        ));
    }
    out
}

fn audit_reads(store: &Store, args: &Value) -> Result<String, String> {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.min(500) as usize)
        .unwrap_or(50);
    let reads = store.reads(limit).map_err(|e| e.to_string())?;
    if reads.is_empty() {
        return Ok("no one else has read your memories\n".into());
    }
    Ok(reads
        .iter()
        .map(|r| {
            format!(
                "{} {} read {} {} via {}\n",
                r.ts,
                r.viewer,
                r.memory_id,
                if r.topic.is_empty() { "-" } else { &r.topic },
                r.via
            )
        })
        .collect())
}

/// ` [unverified]` for a memory whose signature is missing or invalid, else nothing.
pub(crate) fn mark(m: &Memory) -> &'static str {
    if marrow_store::unverified(m) {
        " [unverified]"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewers_see_only_what_is_shared_and_nominations_need_a_human() {
        let dir = tempfile::tempdir().unwrap();
        Store::init(dir.path()).unwrap();
        let root = dir.path();
        let as_ =
            |who: &str, tool: &str, args: Value| call_as(root, tool, &args, Viewer::member(who));

        let out = as_(
            "alice",
            "mem_write",
            json!({"kind": "fact", "topic": "plan", "body": "QUOKKA launch is in March.", "visibility": "team"}),
        )
        .unwrap();
        let id = out.lines().next().unwrap().to_string();
        assert!(out.contains("nominated"), "{out}");

        // Private until approved: bob cannot find or read it, and the error matches a missing id.
        let search = as_("bob", "mem_search", json!({"text": "QUOKKA launch"})).unwrap();
        assert!(!search.contains(&id), "{search}");
        let read = as_("bob", "mem_read", json!({"id": id})).unwrap_err();
        assert_eq!(read, format!("no memory with id {id}"));
        assert!(as_("bob", "mem_share", json!({"id": id})).is_err());

        // A human approves (the store owner, through the CLI); bob's read is then audited for alice.
        let store = Store::open(root).unwrap();
        store.approve_share(&id, false).unwrap();
        let read = as_("bob", "mem_read", json!({"id": id})).unwrap();
        assert!(
            read.contains("QUOKKA") && !read.starts_with("unverified"),
            "{read}"
        );
        let audit = as_("alice", "mem_audit_reads", json!({})).unwrap();
        assert!(
            audit.contains("bob read") && audit.contains("via mem_read"),
            "{audit}"
        );
        let none = as_("bob", "mem_audit_reads", json!({})).unwrap();
        assert!(!none.contains(&id), "{none}");
    }

    #[test]
    fn teammates_do_not_read_private_history_or_queries() {
        let dir = tempfile::tempdir().unwrap();
        Store::init(dir.path()).unwrap();
        let root = dir.path();
        let as_ =
            |who: &str, tool: &str, args: Value| call_as(root, tool, &args, Viewer::member(who));
        as_(
            "alice",
            "mem_write",
            json!({"kind": "decision", "topic": "acquire-wombat-corp", "body": "Buy WOMBAT."}),
        )
        .unwrap();
        as_(
            "alice",
            "mem_recall",
            json!({"text": "secret takeover plans"}),
        )
        .unwrap();
        as_(
            "alice",
            "mem_claim",
            json!({"session": "s1", "intent": "refactor auth", "files": ["a.rs"]}),
        )
        .unwrap();

        for tool in ["mem_history", "mem_activity"] {
            let bob = as_("bob", tool, json!({})).unwrap();
            assert!(
                !bob.contains("wombat") && !bob.contains("WOMBAT"),
                "{tool}: {bob}"
            );
            assert!(
                !bob.contains("takeover") && !bob.contains("retrieve"),
                "{tool}: {bob}"
            );
            assert!(
                bob.contains("refactor auth"),
                "{tool} keeps coordination: {bob}"
            );
            let owner = call_as(root, tool, &json!({}), Viewer::owner("me")).unwrap();
            assert!(
                owner.contains("wombat") && owner.contains("takeover"),
                "{tool}: {owner}"
            );
        }
    }
}
