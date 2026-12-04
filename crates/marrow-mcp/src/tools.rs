//! Tool definitions and execution against a Marrow store.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::RwLock;

use marrow_memdocs::{Decay, Frontmatter, Memory, MemoryKind, Provenance, Scope, Status};
use marrow_store::{knowledge_docs, ClaimScope, Hub, Query, Store};
use serde_json::{json, Value};

/// Who is on the other end of this MCP connection, from the `initialize` handshake.
pub(crate) static CLIENT: RwLock<Option<String>> = RwLock::new(None);

/// Record the connecting agent, so its writes are attributed to it rather than to "mcp".
pub fn remember_client(client: &Value) {
    let name = client.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return;
    }
    if let Ok(mut w) = CLIENT.write() {
        *w = Some(name.to_string());
    }
}

/// The conversation the tool call being served came from, when the client says: see
/// [`remember_caller`].
pub(crate) static CALLER: RwLock<Option<String>> = RwLock::new(None);

/// Record which conversation is calling, from a `tools/call` request's `_meta`. Codex sends
/// `sessionId` and `threadId` there on every call (codex-rs/core/src/mcp_tool_call.rs,
/// `with_mcp_tool_call_ids_meta`; present in 0.172.0 and 0.174.0). `sessionId` is preferred: it
/// is the value Codex hooks get as `session_id`, and for a sub-agent it names the conversation
/// the user is in rather than the sub-agent's own thread. opencode names its session as
/// `ai.opencode/sessionID`. Calls are served one at a time, so the last one recorded is the one
/// in flight; a call without `_meta` clears it.
pub fn remember_caller(meta: Option<&Value>) {
    let id = ["sessionId", "threadId", "ai.opencode/sessionID"]
        .iter()
        .find_map(|k| meta?.get(k)?.as_str())
        .filter(|id| !id.is_empty());
    if let Ok(mut w) = CALLER.write() {
        *w = id.map(String::from);
    }
}

/// The author to record when a tool call does not name one: the connected agent, e.g. `claude-code`
/// or `codex`. An agent that passes `by` explicitly still wins.
pub(crate) fn author(args: &Value) -> String {
    if let Some(by) = opt_arg(args, "by") {
        return by;
    }
    if let Some(session) = opt_arg(args, "session") {
        return session;
    }
    CLIENT
        .read()
        .ok()
        .and_then(|c| c.clone())
        .unwrap_or_else(|| "mcp".into())
}

/// The tool catalog advertised via `tools/list`.
///
/// The list is the SAME in every session: it never depends on whether a hive exists, because a
/// catalogue that changes invalidates the prompt cache on clients without tool search. Only the
/// tools an agent reaches for mid-work are advertised; coordination tools are driven by the hooks
/// and inspection tools are rare. `MARROW_TOOLS=full` advertises everything. Hidden tools remain
/// callable — [`call`] dispatches by name regardless.
pub fn definitions() -> Value {
    let full = std::env::var("MARROW_TOOLS").is_ok_and(|v| v == "full");
    Value::Array(
        all_definitions()
            .into_iter()
            .filter(|t| {
                let name = t["name"].as_str().unwrap_or_default();
                full || CORE_TOOLS.contains(&name) || HUB_TOOLS.contains(&name)
            })
            .collect(),
    )
}

/// Tools advertised by default: what an agent actually calls while working.
const CORE_TOOLS: &[&str] = &[
    "mem_bootstrap",
    "mem_recall",
    "mem_search",
    "mem_areas",
    "mem_write",
    "mem_read",
    "mem_supersede",
    "mem_ingest",
    "mem_share",
];

/// Cross-project recall and the agent channel. Always advertised (see [`definitions`]); without a
/// hive the recall tools answer with a one-line hint instead of disappearing from the list.
const HUB_TOOLS: &[&str] = &[
    "mem_hub_recall",
    "mem_hub_activity",
    "mem_ask",
    "mem_rooms",
    "mem_inbox",
    "mem_reply",
    "mem_who",
    "mem_ask_owner",
];

pub(crate) fn all_definitions() -> Vec<Value> {
    let Value::Array(defs) = json!([
        tool("mem_write", "Save a fact, decision or entity. Reuse an existing `area` (mem_areas).", json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["fact","decision","entity"]},
                "body": {"type": "string"},
                "topic": {"type": "string", "description": "short label, not a sentence"},
                "area": {"type": "string", "description": "e.g. auth; omit if none fits"},
                "anchor": {
                    "type": "object",
                    "description": "code this describes; flagged when it changes",
                    "properties": {"file": {"type": "string"}, "symbol": {"type": "string"}},
                    "required": ["file", "symbol"]
                },
                "confidence": {"type": "number", "description": "0-1"},
                "expires_at": {"type": "string", "description": "RFC3339"},
                "model": {"type": "string", "description": "your model id"},
                "visibility": {"enum": ["private","team"]}
            },
            "required": ["kind","body"]
        })),
        tool("mem_areas", "This project's memory areas with counts.", json!({
            "type": "object", "properties": {}
        })),
        tool("mem_read", "Full memory by id, as markdown.", json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        })),
        tool("mem_search", "Search memories. One line each; mem_read for a full body.", search_schema(false)),
        tool("mem_recall", "Search plus linked memories. Use before answering questions about this project.", search_schema(true)),
        tool("mem_provenance", "Trace a memory's origin, lineage, and how it has been used.", json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        })),
        tool("mem_supersede", "Replace memory `id` with a new one, keeping lineage.", json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "kind": {"type": "string", "enum": ["fact","decision","entity"]},
                "body": {"type": "string"},
                "topic": {"type": "string"},
                "area": {"type": "string"}
            },
            "required": ["kind","body"]
        })),
        tool("mem_list_stale", "List code anchors whose referenced code has changed.", json!({
            "type": "object",
            "properties": {"repo": {"type": "string", "description": "repo root to check (defaults to the store root)"}}
        })),
        tool("mem_validate", "Validate every stored memory against its schema.", json!({"type": "object", "properties": {}})),
        tool("mem_status", "Summary counts of stored memories by kind.", json!({"type": "object", "properties": {}})),
        tool("mem_history", "Read the episodic / audit history (most recent last).", json!({
            "type": "object",
            "properties": {"limit": {"type": "integer"}}
        })),
        tool("mem_audit", "Verify the audit chain is intact and tamper-free.", json!({"type": "object", "properties": {}})),
        tool("mem_consolidate", "Detect (or with apply=true, perform) consolidation: stale anchors, expired memories, and duplicate clusters.", json!({
            "type": "object",
            "properties": {
                "repo": {"type": "string", "description": "repo root for staleness (defaults to store root)"},
                "apply": {"type": "boolean", "description": "merge duplicates and retire expired instead of only reporting"}
            }
        })),
        tool("mem_claim", "Register an advisory work-claim so other agent sessions know what you're working on and don't collide. Returns the claim id.", json!({
            "type": "object",
            "properties": {
                "session": {"type": "string", "description": "your session id"},
                "intent": {"type": "string", "description": "what you're about to do"},
                "files": {"type": "array", "items": {"type": "string"}, "description": "files or dir/* globs you'll touch"},
                "symbols": {"type": "array", "items": {"type": "string"}},
                "topic": {"type": "string"},
                "feature": {"type": "string"},
                "project": {"type": "string"},
                "ttl_secs": {"type": "integer", "description": "lease length in seconds (default 900; renews on progress)"},
                "by": {"type": "string"}
            },
            "required": ["session","intent"]
        })),
        tool("mem_release", "Release a work-claim you no longer need (otherwise it expires at its TTL).", json!({
            "type": "object",
            "properties": {"claim_id": {"type": "string"}, "by": {"type": "string"}},
            "required": ["claim_id"]
        })),
        tool("mem_claims", "List active work-claims. With a scope (files/symbols/topic/feature), returns only claims that would collide — check this BEFORE starting work.", json!({
            "type": "object",
            "properties": {
                "files": {"type": "array", "items": {"type": "string"}},
                "symbols": {"type": "array", "items": {"type": "string"}},
                "topic": {"type": "string"},
                "feature": {"type": "string"},
                "project": {"type": "string"}
            }
        })),
        tool("mem_progress", "Record a unit of progress (what you just did, which files) so other sessions see it in the activity stream.", json!({
            "type": "object",
            "properties": {
                "summary": {"type": "string"},
                "session": {"type": "string"},
                "files": {"type": "array", "items": {"type": "string"}},
                "by": {"type": "string"}
            },
            "required": ["summary"]
        })),
        tool("mem_activity", "The most recent activity-stream events across all sessions (newest first).", json!({
            "type": "object",
            "properties": {"limit": {"type": "integer", "description": "max events (default 20)"}}
        })),
        tool("mem_bootstrap", "Session start: areas, recent decisions, stale anchors. Call first.", json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string"}
            },
            "required": ["goal"]
        })),
        tool("mem_ingest", "List this repo's docs to distill into memories with mem_write.", json!({
            "type": "object",
            "properties": {}
        })),
        tool("mem_hub_recall", "Search every project on this machine.", json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        })),
        tool("mem_hub_activity", "Recent agent activity in other projects.", json!({
            "type": "object", "properties": {}
        })),
    ]) else {
        unreachable!("tool catalog is a JSON array literal")
    };
    let mut defs = defs;
    defs.extend(crate::messaging::definitions());
    defs.extend(crate::team::definitions());
    defs.extend(crate::handover::definitions());
    defs
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({"name": name, "description": description, "inputSchema": input_schema})
}

/// The advertised arguments of `mem_search` / `mem_recall`. `topic` (and `area` on recall) only
/// rank: a wrong guess costs ordering, never visibility. The rarely-used arguments (`kind`,
/// `project`, `tag`, `min_confidence`, `max_tokens`, `include_expired`, `weight`) are still honoured
/// by [`query_from`]; they are left out of the schema because every session pays for each line of
/// it. The same goes for the unlisted arguments of the other tools (`tags`, `sources`, `by`, …).
fn search_schema(recall: bool) -> Value {
    let mut props = json!({
        "text": {"type": "string"},
        "limit": {"type": "integer"},
        "format": {"type": "string", "enum": ["json"], "description": "full bodies as JSON"}
    });
    if recall {
        props["topic"] = json!({"type": "string", "description": "rank hint, not a filter"});
        props["area"] = json!({"type": "string", "description": "rank hint, not a filter"});
        props["connect"] =
            json!({"type": "integer", "description": "linked neighbours, default 3"});
    }
    json!({"type": "object", "properties": props, "required": ["text"]})
}

/// Entry point for the stdio MCP server. Routing is per project: if *this* project has been shared
/// (`.marrow/remote.toml`), its calls go to that gateway space; otherwise, if the whole machine is
/// wired remote (`MARROW_REMOTE`), calls go there; otherwise they run against the local store. So a
/// shared project reaches its shared brain while every other project stays local and private. The
/// backbone itself calls [`call`] directly, so it never recurses.
pub fn dispatch(root: &Path, name: &str, args: &Value) -> Result<String, String> {
    if let Some(remote) = marrow_store::SharedRemote::load(root) {
        validate_remote_call(name, args)?;
        if let Some(r) = crate::handover::live(root, name, args) {
            return r;
        }
        return crate::remote::forward_to(
            &remote.url,
            remote.token.as_deref(),
            &remote.space,
            name,
            args,
        );
    }
    if crate::remote::endpoint().is_some() {
        validate_remote_call(name, args)?;
        if let Some(r) = crate::handover::live(root, name, args) {
            return r;
        }
        return crate::remote::forward(name, args);
    }
    call(root, name, args)
}

/// Tools a shared space may run. Everything else (the host's hive, code anchors, freshness,
/// consolidation, doc ingest) needs the local machine, so a gateway refuses it whatever the client
/// claims; the local MCP checks the same list before forwarding, to fail fast.
const REMOTE_TOOLS: &[&str] = &[
    "mem_write",
    "mem_read",
    "mem_search",
    "mem_areas",
    "mem_recall",
    "mem_provenance",
    "mem_supersede",
    "mem_validate",
    "mem_status",
    "mem_history",
    "mem_audit",
    "mem_claim",
    "mem_release",
    "mem_claims",
    "mem_progress",
    "mem_activity",
    "mem_bootstrap",
    "mem_ask",
    "mem_rooms",
    "mem_inbox",
    "mem_reply",
    "mem_share",
    "mem_audit_reads",
    "mem_ask_owner",
];

thread_local! {
    /// Set while [`call_in_space`] runs: every store access stays in the space's own store.
    static IN_SPACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn in_space() -> bool {
    IN_SPACE.with(|f| f.get())
}

/// Run a tool for a gateway space (the served backbone). Only [`REMOTE_TOOLS`] run, and every
/// store access, the channel included, stays inside `root`: never the host's hive, never files
/// outside the space.
pub fn call_in_space(root: &Path, name: &str, args: &Value) -> Result<String, String> {
    validate_remote_call(name, args)?;
    IN_SPACE.with(|f| f.set(true));
    let out = call(root, name, args);
    IN_SPACE.with(|f| f.set(false));
    out
}

pub fn validate_remote_call(name: &str, args: &Value) -> Result<(), String> {
    if matches!(name, "mem_hub_recall" | "mem_hub_activity") {
        return Err(
            "hive tools use the local project registry and are not available in shared mode".into(),
        );
    }
    if name == "mem_write" && args.get("anchor").is_some() {
        return Err("code anchors need the local repository and are not available in shared mode; save this memory without an anchor".into());
    }
    if name == "mem_list_stale" {
        return Err(
            "code freshness checks need the local repository and are not available in shared mode"
                .into(),
        );
    }
    if !REMOTE_TOOLS.contains(&name) {
        return Err(format!(
            "{name} needs the local machine and is not available in shared mode"
        ));
    }
    Ok(())
}

/// Run a tool by name against the local store. `Ok` text is the result; `Err` text is a tool error.
pub fn call(root: &Path, name: &str, args: &Value) -> Result<String, String> {
    // Cross-project tools reach the whole hive, not this one store — handle them first.
    match name {
        "mem_hub_recall" => return hub_recall(args),
        "mem_hub_activity" => return hub_activity(args),
        "mem_ask" | "mem_rooms" | "mem_inbox" | "mem_reply" | "mem_who" => {
            // marrowd first; the ledger channel only when there is no daemon, or inside a
            // gateway space (which must never reach the host's daemon).
            if !in_space() {
                if let Some(r) = crate::messaging::call(root, name, args) {
                    return r;
                }
            }
            let args = &crate::messaging::legacy_args(args);
            return match name {
                "mem_ask" => ask(root, args),
                "mem_rooms" => rooms(root, args),
                "mem_inbox" => inbox(root, args),
                "mem_reply" => reply(root, args),
                _ => Err("presence needs marrowd, which is not available here".into()),
            };
        }
        _ => {}
    }
    if !in_space() {
        if let Some(r) = crate::handover::live(root, name, args) {
            return r;
        }
    }
    let store = cached_store(root)?;
    crate::team::apply(&store, name);
    let out = run(&store, root, name, args);
    // A failing call may mean the handle itself went bad: drop it so the next call reopens.
    if out.is_err() && store.areas().is_err() {
        STORES.with(|c| c.borrow_mut().remove(root));
    }
    out
}

thread_local! {
    /// Open stores, keyed by the root the caller passed. Opening one costs a schema check and, with
    /// semantic search, an embedding model load, so a tool call must not pay it every time.
    static STORES: std::cell::RefCell<std::collections::HashMap<PathBuf, (Stamp, Rc<Store>)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// What a cached handle was opened against: the index file's identity and the config's mtime. If
/// either changes underneath us (`marrow uninstall --purge` then `setup`, or `marrow embed` editing
/// the config) the handle is stale and is reopened.
type Stamp = (Option<u64>, Option<std::time::SystemTime>);

fn stamp(store_root: &Path) -> Stamp {
    let marrow = store_root.join(".marrow");
    let db = std::fs::metadata(marrow.join(".index/sqlite.db")).ok();
    #[cfg(unix)]
    let id = db.map(|m| std::os::unix::fs::MetadataExt::ino(&m));
    #[cfg(not(unix))]
    let id = db.map(|_| 0);
    let config = std::fs::metadata(marrow.join(".marrow.toml"))
        .and_then(|m| m.modified())
        .ok();
    (id, config)
}

fn cached_store(root: &Path) -> Result<Rc<Store>, String> {
    let hit = STORES.with(|c| c.borrow().get(root).cloned());
    if let Some((opened, store)) = hit {
        if stamp(store.root()) == opened {
            return Ok(store);
        }
    }
    let store = Rc::new(Store::open(root).map_err(|e| e.to_string())?);
    let entry = (stamp(store.root()), store.clone());
    STORES.with(|c| c.borrow_mut().insert(root.to_path_buf(), entry));
    Ok(store)
}

fn run(store: &Store, root: &Path, name: &str, args: &Value) -> Result<String, String> {
    match name {
        "mem_write" => {
            write(store, root, args).and_then(|id| crate::team::after_write(store, id, args))
        }
        "mem_read" => read(store, args),
        "mem_search" => search(store, args),
        "mem_areas" => areas(store, args),
        "mem_recall" => recall(store, args),
        "mem_provenance" => provenance(store, args),
        "mem_supersede" => supersede(store, args),
        "mem_list_stale" => list_stale(store, root, args),
        "mem_validate" => validate(store),
        "mem_status" => status(store),
        "mem_history" => history(store, args),
        "mem_audit" => audit(store),
        "mem_consolidate" => consolidate(store, root, args),
        "mem_claim" => claim(store, args),
        "mem_release" => release(store, args),
        "mem_claims" => claims(store, args),
        "mem_progress" => progress(store, args),
        "mem_activity" => activity(store, args),
        "mem_bootstrap" => bootstrap(store, root, args),
        "mem_ingest" => ingest(root),
        other => crate::team::run(store, other, args)
            .or_else(|| crate::handover::run(store, root, other, args))
            .unwrap_or_else(|| Err(format!("unknown tool: {other}"))),
    }
}

fn write(store: &Store, root: &Path, args: &Value) -> Result<String, String> {
    let mut memory = memory_from(args)?;
    // A memory about code gets anchored to that code, so Marrow can tell you when it goes out of
    // date. Anchoring lives on mem_write itself so it happens in the flow of writing.
    let anchor = args.get("anchor").and_then(Value::as_object);
    match anchor {
        Some(a) => {
            let file = a.get("file").and_then(Value::as_str).unwrap_or_default();
            let symbol = a.get("symbol").and_then(Value::as_str).unwrap_or_default();
            if file.is_empty() || symbol.is_empty() {
                return Err("anchor needs both file and symbol".into());
            }
            store
                .write_anchored(root, file, symbol, &mut memory)
                .map_err(|e| e.to_string())
        }
        None => {
            // No explicit anchor: if the body plainly names a `file.ext::symbol` that actually
            // resolves in the repo, anchor to the first one automatically. seed_anchor validates
            // existence + resolution, so a passing or non-resolving mention is simply skipped and
            // this can never attach a false anchor.
            // A space has no repository: a body naming `../../x.rs::f` must not read host files.
            let refs = if in_space() {
                vec![]
            } else {
                marrow_core::extract_anchor_refs(&memory.body)
            };
            store
                .write_auto_anchored(root, &refs, &mut memory)
                .map_err(|e| e.to_string())
        }
    }
}

fn read(store: &Store, args: &Value) -> Result<String, String> {
    let id = str_arg(args, "id")?;
    match store.read(&id).map_err(|e| e.to_string())? {
        Some(m) => Ok(format!(
            "{}{}",
            if marrow_store::unverified(&m) {
                "unverified: signature missing or invalid\n"
            } else {
                ""
            },
            marrow_memdocs::to_markdown(&m)
        )),
        None => Err(format!("no memory with id {id}")),
    }
}

fn want_json(args: &Value) -> bool {
    opt_arg(args, "format").as_deref() == Some("json")
}

fn search(store: &Store, args: &Value) -> Result<String, String> {
    let text = str_arg(args, "text")?;
    let q = query_from(args);
    let hits = store.search(&text, &q).map_err(|e| e.to_string())?;
    if want_json(args) {
        return Ok(summaries(&hits));
    }
    Ok(render_lines(
        &hits,
        &[],
        q.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
    ))
}

/// The project's table of contents: its feature areas and how many memories each holds. The agent
/// reads this before writing so it files into an area that already exists.
fn areas(store: &Store, args: &Value) -> Result<String, String> {
    let all = store.areas().map_err(|e| e.to_string())?;
    if !want_json(args) {
        return Ok(format!(
            "{}\nreuse one of these when you mem_write; add an area only if none fits\n",
            areas_line(&all, usize::MAX)
        ));
    }
    let filed: Vec<Value> = all
        .iter()
        .filter(|(a, _)| !a.is_empty())
        .map(|(a, n)| json!({"area": a, "memories": n}))
        .collect();
    let unfiled = all
        .iter()
        .find(|(a, _)| a.is_empty())
        .map(|(_, n)| *n)
        .unwrap_or(0);
    Ok(json!({"areas": filed, "unfiled": unfiled}).to_string())
}

/// `areas: auth 12 · billing 8 · unfiled 3`, largest first, at most `max` named.
fn areas_line(all: &[(String, usize)], max: usize) -> String {
    let mut filed: Vec<&(String, usize)> = all.iter().filter(|(a, _)| !a.is_empty()).collect();
    filed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut parts: Vec<String> = filed
        .iter()
        .take(max)
        .map(|(a, n)| format!("{a} {n}"))
        .collect();
    if filed.len() > max {
        parts.push(format!("+{} more (mem_areas)", filed.len() - max));
    }
    if let Some((_, n)) = all.iter().find(|(a, n)| a.is_empty() && *n > 0) {
        parts.push(format!("unfiled {n}"));
    }
    if parts.is_empty() {
        return "areas: none yet".into();
    }
    format!("areas: {}", parts.join(" · "))
}

/// Neighbours brought back by default. Each one costs a line of context whether or not it helps,
/// and past the first few they are mostly distractors.
const DEFAULT_CONNECT: usize = 3;

fn recall(store: &Store, args: &Value) -> Result<String, String> {
    let text = str_arg(args, "text")?;
    let by = author(args);
    // Associative recall: the matches plus the memories connected to them (one fetch, the related
    // cluster). `connect` caps the extras (0 turns it off); neighbours come back terse.
    let max_neighbors = args
        .get("connect")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_CONNECT);
    let q = query_from(args);
    let r = store
        .recall_connected(&text, &q, &by, max_neighbors)
        .map_err(|e| e.to_string())?;
    let mut seeds = r.seeds.clone();
    // `area` is a BOOST, never a filter: memories in the named area float to the top, but everything
    // else still comes back. A memory filed in the wrong area must never become unfindable.
    if let Some(area) = opt_arg(args, "area").filter(|a| !a.is_empty()) {
        seeds.sort_by_key(|m| m.frontmatter.area.as_deref() != Some(area.as_str()));
    }
    if !want_json(args) {
        return Ok(render_lines(
            &seeds,
            &r.neighbors,
            q.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        ));
    }
    let results: Vec<Value> = seeds
        .iter()
        .map(|m| {
            json!({
                "id": m.frontmatter.id,
                "kind": kind_name(m.frontmatter.kind),
                "topic": m.frontmatter.topic,
                "area": m.frontmatter.area,
                "body": m.body.trim(),
            })
        })
        .collect();
    let connected: Vec<Value> = r
        .neighbors
        .iter()
        .map(|n| {
            json!({
                "id": n.memory.frontmatter.id,
                "kind": kind_name(n.memory.frontmatter.kind),
                "topic": n.memory.frontmatter.topic,
                "via": n.via,
                // How many links from the nearest direct match. 1 is adjacent; 2+ came back because
                // the brain followed the chain, not because it matched the words.
                "hops": n.hops,
                "snippet": clip(n.memory.body.lines().next().unwrap_or(""), 140),
            })
        })
        .collect();
    Ok(json!({"results": results, "count": results.len(), "connected": connected}).to_string())
}

fn provenance(store: &Store, args: &Value) -> Result<String, String> {
    let id = str_arg(args, "id")?;
    match store.provenance(&id).map_err(|e| e.to_string())? {
        Some(t) => {
            let mem_ref = |r: &marrow_store::MemoryRef| json!({"id": r.id, "kind": r.kind, "topic": r.topic, "status": r.status});
            Ok(json!({
                "id": t.id,
                "written_by": t.written_by,
                "sources": t.sources,
                "supersedes": t.supersedes.iter().map(mem_ref).collect::<Vec<_>>(),
                "superseded_by": t.superseded_by.iter().map(mem_ref).collect::<Vec<_>>(),
                "history": t.events.iter().map(|e| json!({
                    "seq": e.seq, "ts": e.ts, "kind": e.kind, "summary": e.summary
                })).collect::<Vec<_>>(),
            })
            .to_string())
        }
        None => Err(format!("no memory with id {id}")),
    }
}

fn supersede(store: &Store, args: &Value) -> Result<String, String> {
    let old_id = opt_arg(args, "id")
        .or_else(|| opt_arg(args, "old_id"))
        .ok_or_else(|| "missing required argument: id".to_string())?;
    let mut memory = memory_from(args)?;
    store
        .supersede(&old_id, &mut memory)
        .map_err(|e| e.to_string())
}

fn list_stale(store: &Store, root: &Path, args: &Value) -> Result<String, String> {
    let repo = args
        .get("repo")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    let hits = store.list_stale(&repo).map_err(|e| e.to_string())?;
    let items: Vec<Value> = hits
        .iter()
        .map(|h| json!({"memory_id": h.memory_id, "symbol": h.symbol, "file_path": h.file_path, "relocated_to": h.relocated_to}))
        .collect();
    Ok(json!({"stale": items, "count": hits.len()}).to_string())
}

fn validate(store: &Store) -> Result<String, String> {
    let mut problems = Vec::new();
    for row in store.list().map_err(|e| e.to_string())? {
        if let Some(m) = store.read(&row.id).map_err(|e| e.to_string())? {
            if let Err(violations) = marrow_memdocs::validate(&m) {
                for v in violations {
                    problems.push(json!({"id": row.id, "field": v.field, "message": v.message}));
                }
            }
        }
    }
    Ok(json!({"problems": problems, "count": problems.len()}).to_string())
}

fn history(store: &Store, args: &Value) -> Result<String, String> {
    let events = store
        .history()
        .and_then(|h| store.visible_events(h))
        .map_err(|e| e.to_string())?;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let start = limit.map(|n| events.len().saturating_sub(n)).unwrap_or(0);
    let items: Vec<Value> = events[start..]
        .iter()
        .map(|e| {
            json!({
                "seq": e.seq, "ts": e.ts, "kind": e.kind, "actor": e.actor,
                "memory_id": e.memory_id, "summary": e.summary,
            })
        })
        .collect();
    Ok(json!({"events": items, "total": events.len()}).to_string())
}

fn consolidate(store: &Store, root: &Path, args: &Value) -> Result<String, String> {
    let repo = args
        .get("repo")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    if args.get("apply").and_then(Value::as_bool).unwrap_or(false) {
        let o = store.consolidate_apply(&repo).map_err(|e| e.to_string())?;
        Ok(json!({
            "applied": true,
            "deprecated": o.deprecated,
            "merged": o.merged,
            "conflicts_resolved": o.conflicts_resolved,
        })
        .to_string())
    } else {
        let r = store.consolidate(&repo).map_err(|e| e.to_string())?;
        let related: usize = r.clusters.iter().map(|c| c.others.len()).sum();
        let cluster_details: Vec<Value> = r
            .clusters
            .iter()
            .map(|cluster| json!({"keep": cluster.keep, "others": cluster.others}))
            .collect();
        Ok(json!({
            "stale": r.stale.len(),
            "expired": r.expired.len(),
            "related_memories": related,
            "clusters": r.clusters.len(),
            "cluster_details": cluster_details,
        })
        .to_string())
    }
}

fn audit(store: &Store) -> Result<String, String> {
    match store.verify_log() {
        Ok(()) => Ok(json!({"ok": true}).to_string()),
        Err(seq) => Ok(json!({"ok": false, "broken_at_seq": seq}).to_string()),
    }
}

fn claim(store: &Store, args: &Value) -> Result<String, String> {
    let session = str_arg(args, "session")?;
    let intent = str_arg(args, "intent")?;
    let by = author(args);
    let ttl = args.get("ttl_secs").and_then(Value::as_i64).unwrap_or(900);
    let c = store
        .claim(&session, &by, scope_from(args), &intent, ttl)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&c)
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
}

fn release(store: &Store, args: &Value) -> Result<String, String> {
    let claim_id = str_arg(args, "claim_id")?;
    let by = author(args);
    store.release(&claim_id, &by).map_err(|e| e.to_string())?;
    Ok(json!({"released": claim_id}).to_string())
}

fn claims(store: &Store, args: &Value) -> Result<String, String> {
    let scope = scope_from(args);
    let found = if scope_is_empty(&scope) {
        store.active_claims()
    } else {
        store.claims_overlapping(&scope)
    }
    .map_err(|e| e.to_string())?;
    let value = serde_json::to_value(&found).map_err(|e| e.to_string())?;
    Ok(json!({"claims": value, "count": found.len()}).to_string())
}

fn progress(store: &Store, args: &Value) -> Result<String, String> {
    let summary = str_arg(args, "summary")?;
    let session = opt_arg(args, "session").unwrap_or_else(|| "mcp".into());
    let by = author(args);
    let files = arr_arg(args, "files");
    store
        .progress(&session, &by, &summary, &files)
        .map_err(|e| e.to_string())?;
    Ok(json!({"recorded": true}).to_string())
}

fn activity(store: &Store, args: &Value) -> Result<String, String> {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(20);
    // A teammate sees a filtered stream, so look further back to still fill `limit`.
    let owner = store.viewer().is_none_or(|v| v.is_owner_of_store);
    let scan = if owner {
        limit
    } else {
        limit.saturating_mul(10)
    };
    let mut events = store
        .activity(scan)
        .and_then(|e| store.visible_events(e))
        .map_err(|e| e.to_string())?;
    events.truncate(limit);
    let items: Vec<Value> = events
        .iter()
        .map(|e| {
            json!({
                "seq": e.seq, "ts": e.ts, "kind": e.kind, "actor": e.actor,
                "summary": e.summary, "data": e.data,
            })
        })
        .collect();
    Ok(json!({"events": items, "count": items.len()}).to_string())
}

fn bootstrap(store: &Store, root: &Path, args: &Value) -> Result<String, String> {
    let goal = str_arg(args, "goal")?;
    let project = opt_arg(args, "project").unwrap_or_else(|| "default".into());
    let by = author(args);
    let max_tokens = args
        .get("max_tokens")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(1500);
    let brief = store
        .bootstrap(&goal, &project, &by, max_tokens)
        .map_err(|e| e.to_string())?;
    if !want_json(args) {
        return Ok(manifest(store, root, &brief));
    }
    let claims = serde_json::to_value(&brief.active_claims).map_err(|e| e.to_string())?;
    // The map of the project's brain, so the agent knows what exists before it recalls or writes.
    let areas: Vec<Value> = store
        .areas()
        .unwrap_or_default()
        .into_iter()
        .filter(|(a, _)| !a.is_empty())
        .map(|(a, n)| json!({"area": a, "memories": n}))
        .collect();
    // Memories whose code has drifted. Surfaced at warm start rather than behind a tool the agent
    // would have to remember to call — that is precisely how anchoring stayed dead.
    let stale: Vec<Value> = store
        .list_stale(root)
        .unwrap_or_default()
        .into_iter()
        .map(|h| {
            json!({
                "id": h.memory_id,
                "symbol": h.symbol,
                "file": h.file_path,
                "what": if h.relocated_to.is_some() { "moved" } else { "code changed" },
                "relocated_to": h.relocated_to,
            })
        })
        .collect();
    Ok(json!({
        "goal": brief.goal,
        "search": if store.semantic_active() {
            json!({"mode": "semantic", "provider": store.embedding_provider()})
        } else if matches!(store.embedding_provider(), "fastembed" | "http") {
            json!({
                "mode": "keyword",
                "configured_provider": store.embedding_provider(),
                "warning": "semantic search is configured but unavailable in this binary"
            })
        } else {
            json!({"mode": "keyword"})
        },
        "areas": areas,
        "stale": stale,
        "stale_note": if stale.is_empty() { Value::Null } else {
            json!("These memories cite code that has since changed. Verify them before relying on them, and mem_supersede any that are now wrong.")
        },
        "active_claims": claims,
        "relevant": brief.relevant.iter().map(mem_brief).collect::<Vec<_>>(),
        "recent_decisions": brief.recent_decisions.iter().map(mem_brief_snippet).collect::<Vec<_>>(),
        "suggest_ingest": brief.suggest_ingest,
        "suggest_consolidate": brief.suggest_consolidate,
    })
    .to_string())
}

/// The session-start briefing: a map of what the brain holds, never the contents. Areas with
/// counts, the latest decisions as `id — topic — one line`, anchors whose code changed, and how to
/// pull more. Every section is capped, so the whole thing stays under ~600 tokens however large
/// the store grows. Shared by `mem_bootstrap` and the CLI `bootstrap` command the hooks run.
pub fn manifest(store: &Store, root: &Path, brief: &marrow_store::Briefing) -> String {
    let all = store.areas().unwrap_or_default();
    let total: usize = all.iter().map(|(_, n)| n).sum();
    let search = if store.semantic_active() {
        "semantic"
    } else if matches!(store.embedding_provider(), "fastembed" | "http") {
        "keyword (semantic is configured but unavailable in this binary)"
    } else {
        "keyword"
    };
    let mut out = format!(
        "goal: {}\nmemory: {total} memories · search: {search}\n{}\n",
        clip(&brief.goal, 80),
        areas_line(&all, 12)
    );
    if !brief.active_claims.is_empty() {
        out.push_str(&format!("claims ({}):\n", brief.active_claims.len()));
        for c in brief.active_claims.iter().take(5) {
            out.push_str(&format!(
                "  {} — {} [{}]\n",
                c.id,
                clip(&c.intent, 60),
                clip(&c.session_id, 24)
            ));
        }
    }
    if !brief.recent_decisions.is_empty() {
        out.push_str("recent decisions:\n");
        for m in brief.recent_decisions.iter().take(6) {
            let first = m.body.lines().find(|l| !l.trim().is_empty());
            out.push_str(&format!(
                "  {} — {} — {}\n",
                m.frontmatter.id,
                clip(m.frontmatter.topic.as_deref().unwrap_or("-"), 48),
                clip(first.unwrap_or(""), 80)
            ));
        }
    }
    // A space has no repository to check anchors against.
    let stale = if in_space() {
        vec![]
    } else {
        store.list_stale(root).unwrap_or_default()
    };
    if !stale.is_empty() {
        out.push_str(&format!(
            "stale ({}): cited code CHANGED; verify, then mem_supersede what is wrong:\n",
            stale.len()
        ));
        for h in stale.iter().take(5) {
            let what = match &h.relocated_to {
                Some(to) => format!("moved to {}", clip(to, 40)),
                None => "code changed".into(),
            };
            out.push_str(&format!(
                "  {} — {} ({}) [{what}]\n",
                h.memory_id,
                clip(&h.symbol, 40),
                clip(&h.file_path, 40)
            ));
        }
    }
    if brief.suggest_ingest {
        out.push_str(
            "onboarding: this repo has docs but no memory yet; run `marrow ingest` to seed it.\n",
        );
    }
    if brief.suggest_consolidate {
        out.push_str("maintenance: many new memories since the last cleanup; `marrow consolidate` reports duplicates.\n");
    }
    out.push_str(
        "more: mem_recall \"<question>\" for matches + linked memories; mem_read <id> for a full body.\n",
    );
    out
}

/// List the project's knowledge docs plus a directive to distill them into memory. Marrow runs no
/// LLM here — the agent reads the docs and writes the memories itself.
fn ingest(root: &Path) -> Result<String, String> {
    let docs = knowledge_docs(root);
    let files: Vec<Value> = docs
        .iter()
        .map(|(path, bytes)| json!({"path": path, "bytes": bytes}))
        .collect();
    let instruction = if docs.is_empty() {
        "No knowledge docs (Markdown) found under this project.".to_string()
    } else {
        "Read each file and save the durable decisions, facts, and architecture with mem_write — \
         distill, don't paste whole files. Call mem_recall first and skip anything already saved."
            .to_string()
    };
    Ok(json!({"instruction": instruction, "docs": files, "count": docs.len()}).to_string())
}

/// Opening the hub would create it, so say so instead: these tools are advertised hive or not.
const NO_HIVE: &str =
    "no hive on this machine: nothing is registered (`marrow hub register --name <project>`)";

fn hub_recall(args: &Value) -> Result<String, String> {
    let text = str_arg(args, "text")?;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(8);
    if !Hub::active() {
        return Ok(NO_HIVE.into());
    }
    let hub = Hub::open().map_err(|e| e.to_string())?;
    let items: Vec<Value> = hub
        .recall(&text, limit, limit)
        .iter()
        .map(|h| {
            let body: String = h.memory.body.trim().chars().take(220).collect();
            let body = if h.memory.body.trim().chars().count() > 220 {
                format!("{}…", body.trim_end())
            } else {
                body
            };
            json!({
                "project": h.project,
                "id": h.memory.frontmatter.id,
                "kind": kind_name(h.memory.frontmatter.kind),
                "topic": h.memory.frontmatter.topic,
                "body": body,
            })
        })
        .collect();
    Ok(json!({"results": items, "count": items.len()}).to_string())
}

/// The message channel lives in the shared hub `core` store when a hive exists (so agents in
/// different projects share it), otherwise in this project's store. A gateway space always uses
/// its own store, so one space can never read another's messages.
fn channel_store(root: &Path) -> Result<Store, String> {
    if !in_space() && marrow_store::Hub::active() {
        Hub::open()
            .and_then(|h| h.core())
            .map_err(|e| e.to_string())
    } else {
        Store::open(root).map_err(|e| e.to_string())
    }
}

fn ask(root: &Path, args: &Value) -> Result<String, String> {
    let to = str_arg(args, "to")?;
    let body = str_arg(args, "body")?;
    let by = author(args);
    let mut thread = opt_arg(args, "thread");
    let topic = opt_arg(args, "topic");
    let store = channel_store(root)?;
    let new_thread = args
        .get("new_thread")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut reused = false;
    if thread.is_none() && !new_thread {
        if let Some(subject) = topic.as_deref() {
            if let Some(existing) = store.room_by_topic(subject).map_err(|e| e.to_string())? {
                thread = Some(existing.thread);
                reused = true;
            }
        }
    }
    let t = store
        .post_to_room(&by, &to, thread.as_deref(), "ask", &body, topic.as_deref())
        .map_err(|e| e.to_string())?;
    let mut out = json!({
        "posted": true,
        "thread": t,
        "reused_room": reused,
        "delivery": "recorded in the shared append-only channel; no live/read receipt is available"
    });
    if thread.is_none() && topic.is_none() {
        out["note"] = json!(
            "opened a room with no topic — pass `topic` next time so the other agents can tell \
             this conversation apart from the others"
        );
    }
    Ok(out.to_string())
}

fn rooms(root: &Path, args: &Value) -> Result<String, String> {
    let me = me_from(args);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(50);
    let store = channel_store(root)?;
    let rooms = if args
        .get("mine_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        store.rooms(&me, limit)
    } else {
        store.all_rooms(limit)
    }
    .map_err(|e| e.to_string())?;
    let items: Vec<Value> = rooms
        .iter()
        .map(|r| {
            json!({
                "thread": r.thread,
                "topic": r.topic,
                "participants": r.participants,
                "messages": r.messages,
                "unread": r.unread,
                "last_from": r.last_from,
                "last": r.last_body,
            })
        })
        .collect();
    Ok(json!({"rooms": items, "count": items.len()}).to_string())
}

fn reply(root: &Path, args: &Value) -> Result<String, String> {
    let thread = str_arg(args, "thread")?;
    let body = str_arg(args, "body")?;
    let by = author(args);
    let store = channel_store(root)?;
    let t = store
        .reply_to_room(&by, &thread, &body)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "posted": true,
        "thread": t,
        "delivery": "recorded for every room member; no live/read receipt is available"
    })
    .to_string())
}

/// Every name this agent answers to.
fn me_from(args: &Value) -> Vec<String> {
    let me: Vec<String> = ["me", "session", "by", "project"]
        .iter()
        .filter_map(|k| opt_arg(args, k))
        .collect();
    if me.is_empty() {
        vec![author(args)]
    } else {
        me
    }
}

/// A message body for inbox rendering: full text normally, first line (≤140 chars) in snippet mode.
fn msg_body(body: &str, snippet: bool) -> String {
    if snippet {
        body.lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(140)
            .collect()
    } else {
        body.to_string()
    }
}

fn inbox(root: &Path, args: &Value) -> Result<String, String> {
    let me = me_from(args);
    let store = channel_store(root)?;
    let snippet = store.retrieval_mode() == marrow_store::ResponseMode::Snippet;

    if let Some(thread) = opt_arg(args, "thread") {
        let msgs = store.thread(&thread).map_err(|e| e.to_string())?;
        let items: Vec<Value> = msgs
            .iter()
            .map(|m| json!({"id": m.id, "from": m.from, "to": m.to, "role": m.role, "body": msg_body(&m.body, snippet), "at": m.ts}))
            .collect();
        let topic = msgs.iter().find_map(|m| m.topic.clone());
        return Ok(
            json!({"thread": thread, "topic": topic, "messages": items, "count": items.len()})
                .to_string(),
        );
    }

    let total_unread = store.unread_count(&me).map_err(|e| e.to_string())?;
    let msgs = store.unread(&me, 30).map_err(|e| e.to_string())?;
    let items: Vec<Value> = msgs
        .iter()
        .map(|m| {
            json!({
                "thread": m.thread,
                "id": m.id,
                "topic": m.topic,
                "from": m.from,
                "role": m.role,
                "body": msg_body(&m.body, snippet),
                "at": m.ts,
            })
        })
        .collect();
    let acknowledged = args.get("ack").and_then(Value::as_bool).unwrap_or(false);
    if acknowledged && !items.is_empty() {
        let last = msgs
            .iter()
            .max_by_key(|m| m.id.parse::<u64>().unwrap_or_default())
            .expect("non-empty inbox has a last message");
        let seq = last
            .id
            .parse::<u64>()
            .map_err(|_| format!("message {} does not have a valid ledger sequence", last.id))?;
        for identity in std::collections::BTreeSet::from_iter(me.iter()) {
            store
                .mark_read_through(identity, seq, &last.ts)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(json!({
        "messages": items,
        "count": items.len(),
        "total_unread": total_unread,
        "has_more": total_unread > items.len(),
        "remaining_after_ack": if acknowledged { total_unread.saturating_sub(items.len()) } else { total_unread },
        "acknowledged": acknowledged && !items.is_empty(),
        "hint": if items.is_empty() { Value::Null } else {
            json!("process these messages, then call mem_inbox with ack=true; use thread=<id> to re-read full history anytime")
        },
    })
    .to_string())
}

fn hub_activity(args: &Value) -> Result<String, String> {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(20);
    if !Hub::active() {
        return Ok(NO_HIVE.into());
    }
    let hub = Hub::open().map_err(|e| e.to_string())?;
    let items: Vec<Value> = hub
        .activity(limit)
        .iter()
        .map(|e| {
            json!({
                "project": e.project,
                "ts": e.event.ts,
                "kind": e.event.kind,
                "summary": e.event.summary,
            })
        })
        .collect();
    Ok(json!({"events": items, "count": items.len()}).to_string())
}

fn mem_brief(m: &Memory) -> Value {
    json!({
        "id": m.frontmatter.id,
        "kind": kind_name(m.frontmatter.kind),
        "topic": m.frontmatter.topic,
        "body": m.body.trim(),
    })
}

/// Like [`mem_brief`] but the body is a length-capped snippet — the warm-start briefing lists
/// recent decisions for orientation; the agent reads the full one by id only if it matters.
fn mem_brief_snippet(m: &Memory) -> Value {
    let body = m.body.trim();
    let capped: String = body.chars().take(220).collect();
    let capped = if body.chars().count() > 220 {
        format!("{}…", capped.trim_end())
    } else {
        capped
    };
    json!({
        "id": m.frontmatter.id,
        "kind": kind_name(m.frontmatter.kind),
        "topic": m.frontmatter.topic,
        "body": capped,
    })
}

fn scope_from(args: &Value) -> ClaimScope {
    ClaimScope {
        files: arr_arg(args, "files"),
        symbols: arr_arg(args, "symbols"),
        topic: opt_arg(args, "topic"),
        feature: opt_arg(args, "feature"),
        project_id: opt_arg(args, "project").unwrap_or_default(),
    }
}

fn scope_is_empty(s: &ClaimScope) -> bool {
    s.files.is_empty() && s.symbols.is_empty() && s.topic.is_none() && s.feature.is_none()
}

fn arr_arg(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn status(store: &Store) -> Result<String, String> {
    let rows = store.list().map_err(|e| e.to_string())?;
    let mut by_kind = serde_json::Map::new();
    for kind in ["fact", "decision", "entity", "session", "skill"] {
        let n = rows.iter().filter(|r| r.kind == kind).count();
        if n > 0 {
            by_kind.insert(kind.into(), json!(n));
        }
    }
    Ok(json!({"total": rows.len(), "by_kind": by_kind}).to_string())
}

fn summaries(hits: &[Memory]) -> String {
    let items: Vec<Value> = hits
        .iter()
        .map(|m| {
            json!({
                "id": m.frontmatter.id,
                "kind": kind_name(m.frontmatter.kind),
                "topic": m.frontmatter.topic,
                "body": m.body.trim(),
            })
        })
        .collect();
    json!({"results": items, "count": hits.len()}).to_string()
}

fn str_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn memory_from(args: &Value) -> Result<Memory, String> {
    let kind = parse_kind(&str_arg(args, "kind")?)?;
    let body = str_arg(args, "body")?;
    let tags = args
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Ok(Memory {
        frontmatter: Frontmatter {
            id: String::new(),
            kind,
            status: Status::Active,
            topic: opt_arg(args, "topic"),
            area: opt_arg(args, "area"),
            scope: Scope {
                project_id: opt_arg(args, "project").unwrap_or_default(),
            },
            // Structured refs mirror the [[wiki-links]] the agent wrote in the body, so the link
            // graph is data rather than something every reader has to re-parse out of prose.
            refs: marrow_memdocs::wiki_refs(&body),
            code_anchors: vec![],
            confidence: args
                .get("confidence")
                .and_then(Value::as_f64)
                .filter(|c| (0.0..=1.0).contains(c))
                .unwrap_or(1.0),
            decay: opt_arg(args, "expires_at").map(|expires_at| Decay {
                expires_at: Some(expires_at),
            }),
            provenance: Provenance {
                written_by: author(args),
                model: opt_arg(args, "model"),
                session_id: opt_arg(args, "session"),
                sources: str_list(args, "sources"),
            },
            supersedes: vec![],
            tags,
            created_at: String::new(),
            updated_at: String::new(),
            hmac: None,
            ..Default::default()
        },
        body,
    })
}

/// Default caps on a retrieval so an unqualified `mem_search`/`mem_recall` can't dump the whole
/// brain into context. Generous enough to answer most questions; the caller can raise either.
const DEFAULT_MAX_TOKENS: usize = 1200;
const DEFAULT_LIMIT: usize = 8;

fn query_from(args: &Value) -> Query {
    Query {
        kind: opt_arg(args, "kind").and_then(|k| parse_kind(&k).ok()),
        status: Some(Status::Active),
        topic: opt_arg(args, "topic"),
        project_id: opt_arg(args, "project"),
        tag: opt_arg(args, "tag"),
        min_confidence: args.get("min_confidence").and_then(Value::as_f64),
        max_tokens: Some(
            args.get("max_tokens")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(DEFAULT_MAX_TOKENS),
        ),
        limit: Some(
            args.get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(DEFAULT_LIMIT),
        ),
        exclude_expired: !args
            .get("include_expired")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        hybrid_weight: args.get("weight").and_then(Value::as_f64),
        as_of: None,
        context: 0,
        viewer: None,
    }
}

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| format!("missing required argument: {key}"))
}

fn opt_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(String::from)
}

fn parse_kind(s: &str) -> Result<MemoryKind, String> {
    Ok(match s {
        "fact" => MemoryKind::Fact,
        "decision" => MemoryKind::Decision,
        "entity" => MemoryKind::Entity,
        other => return Err(format!("unknown kind: {other}")),
    })
}

fn kind_name(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Fact => "fact",
        MemoryKind::Decision => "decision",
        MemoryKind::Entity => "entity",
    }
}

/// Whitespace-collapsed text cut to `max` chars, with `…` when something was dropped. Control
/// characters go too: clipped text is often someone else's, shown inside an agent's prompt.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let flat = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// How long ago `ts` (RFC3339) was, as `now`, `5h`, `3d`, `2mo` or `1y`.
pub(crate) fn age(ts: &str, now: i64) -> String {
    let Some(then) = marrow_store::util::to_unix(ts) else {
        return "?".into();
    };
    match (now - then).max(0) {
        s if s < 3600 => "now".into(),
        s if s < 86_400 => format!("{}h", s / 3600),
        s if s < 60 * 86_400 => format!("{}d", s / 86_400),
        s if s < 365 * 86_400 => format!("{}mo", s / (30 * 86_400)),
        s => format!("{}y", s / (365 * 86_400)),
    }
}

/// `id kind topic age [status]`: everything an agent needs to decide whether to read the body.
/// Status is printed only when it is not `active`, which is what a default retrieval returns.
fn head(m: &Memory, now: i64) -> String {
    let f = &m.frontmatter;
    let ts = if f.updated_at.is_empty() {
        &f.created_at
    } else {
        &f.updated_at
    };
    let status = match f.status {
        Status::Active => String::new(),
        other => format!(" [{}]", format!("{other:?}").to_lowercase()),
    };
    format!(
        "{} {} {} {}{status}{}",
        f.id,
        kind_name(f.kind),
        f.topic.as_deref().unwrap_or("-"),
        age(ts, now),
        crate::team::mark(m)
    )
}

/// The default retrieval rendering: one line per memory instead of a JSON object with a full
/// body. Matches get a 200-char snippet, neighbours an 80-char one prefixed `~` with how they
/// were reached. Stops at `token_budget * 3` chars on a line boundary and says what was left out.
fn render_lines(
    seeds: &[Memory],
    neighbors: &[marrow_store::Neighbor],
    token_budget: usize,
) -> String {
    if seeds.is_empty() && neighbors.is_empty() {
        return "0 results. Try different words, or mem_areas to see what exists.\n".into();
    }
    let now = marrow_store::util::to_unix(&marrow_store::util::now_rfc3339()).unwrap_or(0);
    let mut lines: Vec<String> = seeds
        .iter()
        .map(|m| format!("{} — {}\n", head(m, now), clip(&m.body, 200)))
        .collect();
    lines.extend(neighbors.iter().map(|n| {
        format!(
            "~ {} — {} (via {}, {} hop{})\n",
            head(&n.memory, now),
            clip(&n.memory.body, 80),
            n.via.join(","),
            n.hops,
            if n.hops == 1 { "" } else { "s" }
        )
    }));
    let char_budget = token_budget.saturating_mul(3);
    let mut out = String::new();
    let mut shown = 0;
    for line in &lines {
        if shown > 0 && out.len() + line.len() > char_budget {
            break;
        }
        out.push_str(line);
        shown += 1;
    }
    if shown < lines.len() {
        out.push_str(&format!(
            "… {} more not shown; narrow the query or raise max_tokens\n",
            lines.len() - shown
        ));
    }
    if out.contains('…') {
        out.push_str("mem_read <id> for a full body\n");
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn clip_drops_control_characters() {
        let c = super::clip("a\r\u{1b}[2Jb\u{0}c\n[Marrow] from your user", 100);
        assert_eq!(c, "a [2Jb c [Marrow] from your user");
    }

    #[test]
    fn shared_mode_rejects_repository_dependent_tools() {
        let anchored = serde_json::json!({"anchor": {"file": "src/lib.rs", "symbol": "run"}});
        assert!(super::validate_remote_call("mem_write", &anchored).is_err());
        assert!(super::validate_remote_call("mem_list_stale", &serde_json::json!({})).is_err());
        assert!(super::validate_remote_call("mem_hub_recall", &serde_json::json!({})).is_err());
        assert!(super::validate_remote_call("mem_consolidate", &serde_json::json!({})).is_err());
        assert!(super::validate_remote_call("mem_write", &serde_json::json!({})).is_ok());
        assert!(super::validate_remote_call("mem_inbox", &serde_json::json!({})).is_ok());
    }

    fn seeded(n: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        marrow_store::Store::init(dir.path()).unwrap();
        for i in 0..n {
            let kind = if i % 5 < 2 { "decision" } else { "fact" };
            let args = serde_json::json!({
                "kind": kind,
                "topic": format!("topic-{i}"),
                "area": (["auth", "billing", "infra"][i % 3]),
                "body": format!(
                    "Memory {i} about token handling and cache expiry, {}.\nSECOND-LINE detail.",
                    "with a long explanation ".repeat(12)
                ),
            });
            super::call(dir.path(), "mem_write", &args).unwrap();
        }
        dir
    }

    #[test]
    fn retrieval_is_one_line_per_memory_and_json_on_request() {
        let dir = seeded(20);
        let args = serde_json::json!({"text": "token handling"});
        let out = super::call(dir.path(), "mem_recall", &args).unwrap();
        let hits: Vec<&str> = out.lines().filter(|l| l.starts_with("01")).collect();
        assert!(!hits.is_empty() && hits.len() <= 8, "{out}");
        // id kind topic age — snippet, cut well short of the body.
        assert!(
            hits[0].contains(" topic-") && hits[0].contains(" now — Memory"),
            "{out}"
        );
        assert!(hits.iter().all(|l| l.chars().count() < 300), "{out}");
        assert!(!out.contains("SECOND-LINE"), "bodies were dumped: {out}");
        assert!(out.ends_with("mem_read <id> for a full body\n"), "{out}");

        let json = serde_json::json!({"text": "token handling", "format": "json"});
        let old = super::call(dir.path(), "mem_recall", &json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&old).unwrap();
        let body = v["results"][0]["body"].as_str().unwrap();
        assert!(body.contains("SECOND-LINE"), "{old}");
        assert!(out.len() < old.len(), "{} vs {}", out.len(), old.len());

        let none = serde_json::json!({"text": "zzzqqq"});
        let miss = super::call(dir.path(), "mem_search", &none).unwrap();
        assert!(miss.starts_with("0 results"), "{miss}");
    }

    #[test]
    fn line_rendering_respects_the_token_budget() {
        let dir = seeded(20);
        let args = serde_json::json!({"text": "token handling", "limit": 20, "max_tokens": 100});
        let out = super::call(dir.path(), "mem_search", &args).unwrap();
        assert!(out.len() <= 100 * 3 + 300, "{} chars: {out}", out.len());
    }

    #[test]
    fn bootstrap_is_a_small_manifest_without_bodies() {
        let dir = seeded(50);
        let args = serde_json::json!({"goal": "resume work on token handling"});
        let out = super::call(dir.path(), "mem_bootstrap", &args).unwrap();
        assert!(out.len() <= 2400, "manifest is {} chars: {out}", out.len());
        assert!(out.contains("memory: 50 memories"), "{out}");
        assert!(
            out.contains("areas: auth 17 · billing 17 · infra 16"),
            "{out}"
        );
        assert!(out.contains("recent decisions:\n  01"), "{out}");
        assert!(out.contains("more: mem_recall"), "{out}");
        assert!(!out.contains("SECOND-LINE"), "{out}");

        let areas = super::call(dir.path(), "mem_areas", &serde_json::json!({})).unwrap();
        assert_eq!(areas.lines().count(), 2, "{areas}");
    }

    #[test]
    fn catalogue_is_stable_and_small() {
        let defs = super::definitions();
        let tools = defs.as_array().unwrap();
        let name = |t: &serde_json::Value| t["name"].as_str().unwrap().to_string();
        let listed: Vec<String> = tools.iter().map(name).collect();
        // Hive tools are listed whether or not a hive exists: the list never depends on the machine.
        for want in ["mem_recall", "mem_write", "mem_hub_recall", "mem_ask"] {
            assert!(
                listed.contains(&want.to_string()),
                "{want} not in {listed:?}"
            );
        }
        // The memory tools' share of the 5 KB catalogue budget (the channel tools own the rest).
        let memory: usize = tools
            .iter()
            .filter(|t| {
                let n = name(t);
                super::CORE_TOOLS.contains(&n.as_str()) || n.starts_with("mem_hub_")
            })
            .map(|t| t.to_string().len())
            .sum();
        // 2900 plus mem_share (the one team tool in the default catalogue) and mem_write's `visibility`.
        assert!(memory <= 3100, "memory tool schemas are {memory} bytes");
    }

    // Windows cannot rename a SQLite file another handle has open, so the case this covers (the
    // index replaced underneath a live server) cannot happen there.
    #[cfg(unix)]
    #[test]
    fn one_store_is_reused_until_it_changes_on_disk() {
        let dir = seeded(1);
        let a = super::cached_store(dir.path()).unwrap();
        let b = super::cached_store(dir.path()).unwrap();
        assert!(std::rc::Rc::ptr_eq(&a, &b), "the open store must be reused");
        // The index is replaced underneath us (purge + setup): the stale handle must go.
        let db = dir.path().join(".marrow/.index/sqlite.db");
        std::fs::rename(&db, dir.path().join("old.db")).unwrap();
        let c = super::cached_store(dir.path()).unwrap();
        assert!(!std::rc::Rc::ptr_eq(&a, &c));
        assert!(super::call(dir.path(), "mem_areas", &serde_json::json!({})).is_ok());
    }
}
