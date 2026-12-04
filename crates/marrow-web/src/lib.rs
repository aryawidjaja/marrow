//! A local HTTP dashboard for a Marrow store.
//!
//! [`route`] turns a request into a response over an open [`Store`]; it is a plain function so
//! the whole API is testable without binding a socket. [`serve`] runs the tiny_http loop.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use marrow_memdocs::{Decay, Frontmatter, Memory, MemoryKind, Provenance, Scope, Status};
use marrow_store::{Hub, Store};
use serde_json::{json, Value};

mod channel;
mod graph;

pub use channel::{ChannelWatch, MAX_STREAMS};

/// The dashboard single-page app, embedded so the binary is self-contained.
pub const DASHBOARD: &str = include_str!("../assets/dashboard.html");

/// A ready-to-send HTTP response.
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

/// Route one request. The dashboard is hub-aware: hive and project-management endpoints need no
/// store, and project-scoped endpoints resolve their store from `?project=<name>` (falling back to
/// `default_root`, the store `marrow-serve --root` was started on, if any). `body` is the request
/// body for POSTs.
pub fn route(default_root: Option<&Path>, method: &str, target: &str, body: &str) -> Response {
    let (path, query) = split_target(target);
    let p = path.as_str();

    // Global endpoints — no single project store.
    match (method, p) {
        ("GET", "/") | ("GET", "/index.html") => return html(DASHBOARD),
        ("GET", "/api/hive") => return graph_hive(),
        ("GET", "/api/hive/path") => return graph_hive_path(&query),
        ("GET", "/api/hive/memory") => return hive_memory(&query),
        ("GET", "/api/projects") => return projects_list(default_root),
        ("GET", "/api/channel") => return channel(default_root, &query),
        ("GET", "/api/browse") => return browse(&query),
        ("GET", "/api/stale/hive") => return stale_hive(),
        ("GET", "/api/audit/hive") => return audit_hive(),
        ("GET", "/api/pulse") => return pulse(default_root, &query),
        ("POST", "/api/project/register") => return hub_register(body),
        ("POST", "/api/project/forget") => return hub_forget(body),
        ("POST", "/api/project/init") => return hub_init(body),
        ("POST", "/api/project/share") => return project_share(body),
        ("POST", "/api/project/unshare") => return project_unshare(body),
        ("POST", "/api/channel/send") => return channel_post(default_root, &query, body, false),
        ("POST", "/api/channel/resume") => return channel_post(default_root, &query, body, true),
        _ => {}
    }

    // Project-scoped endpoints.
    let Some(root) = project_root(default_root, query.get("project").map(String::as_str)) else {
        return error("no project — pass ?project=<name> or start marrow-serve with --root");
    };
    let store = match Store::open(&root) {
        Ok(s) => s,
        Err(e) => return error(&e.to_string()),
    };
    match (method, p) {
        ("GET", "/api/graph") => graph_project(&store, &root),
        ("GET", "/api/path") => graph_project_path(&store, &root, &query),
        ("GET", "/api/stale") => stale(&store, &root),
        ("GET", "/api/audit") => audit(&store),
        ("GET", "/api/onboarding") => onboarding(&store, &root),
        ("POST", "/api/memory") => create_memory(&store, body),
        ("POST", "/api/link") => link(&store, &root, &query, true),
        ("POST", "/api/unlink") => link(&store, &root, &query, false),
        ("POST", "/api/hide") => hide(&root, &query, true),
        ("POST", "/api/unhide") => hide(&root, &query, false),
        ("POST", pp) if pp.starts_with("/api/memory/") && pp.ends_with("/edit") => {
            edit_memory(&store, mem_id(pp, "/edit"), body)
        }
        ("POST", pp) if pp.starts_with("/api/memory/") && pp.ends_with("/delete") => {
            delete_memory(&store, mem_id(pp, "/delete"))
        }
        ("GET", pp) if pp.starts_with("/api/memory/") => {
            memory(&store, pp.trim_start_matches("/api/memory/"))
        }
        ("GET", pp) if pp.starts_with("/api/provenance/") => {
            provenance(&store, pp.trim_start_matches("/api/provenance/"))
        }
        _ => not_found(),
    }
}

/// Resolve which store a request targets: a named registered project, the shared `core`, or the
/// store the server was started on.
fn project_root(default_root: Option<&Path>, project: Option<&str>) -> Option<PathBuf> {
    match project {
        Some("core") => Hub::open()
            .ok()
            .and_then(|h| h.core().ok())
            .map(|s| s.root().to_path_buf()),
        Some(name) if !name.is_empty() => Hub::open()
            .ok()
            .and_then(|h| h.projects().into_iter().find(|p| p.name == name))
            .map(|p| p.root),
        _ => default_root.map(Path::to_path_buf),
    }
}

fn mem_id<'a>(path: &'a str, suffix: &str) -> &'a str {
    path.trim_start_matches("/api/memory/")
        .trim_end_matches(suffix)
}

/// The projects the switcher offers: every registered project, plus the served store when it isn't
/// itself registered. Each carries its sharing state (local, or shared to a gateway space) so the
/// dashboard can show a badge and manage it.
fn projects_list(default_root: Option<&Path>) -> Response {
    let mut items = Vec::new();
    let registered = Hub::open().map(|h| h.projects()).unwrap_or_default();
    if let Some(r) = default_root {
        let canon = r.canonicalize().unwrap_or_else(|_| r.to_path_buf());
        if !registered.iter().any(|p| p.root == canon) {
            items.push(project_item("· this project", "", r));
        }
    }
    for p in &registered {
        items.push(project_item(&p.name, &p.name, &p.root));
    }
    json_ok(json!({ "projects": items }))
}

/// One project row for the switcher / manager, with its sharing state folded in.
fn project_item(name: &str, project: &str, root: &Path) -> Value {
    let mut item = json!({
        "name": name,
        "project": project,
        "root": root.display().to_string(),
        "shared": false,
    });
    if let Some(remote) = marrow_store::SharedRemote::load(root) {
        item["shared"] = json!(true);
        item["gateway"] = json!(remote.url);
        item["space"] = json!(remote.space);
    }
    item
}

/// The ledger records lease bookkeeping (renew/release) alongside real work. A live feed of what
/// your agents are DOING should not be 90% lease renewals, so those never reach the panel.
const ACTIVITY_NOISE: &[&str] = &["renew", "release", "claim", "session_started", "finished"];

fn worth_showing(kind: &str) -> bool {
    !ACTIVITY_NOISE.contains(&kind)
}

/// Which memory should an activity row take you to?
///
/// A write names its memory directly. A recall doesn't, but it records the ids it pulled, so send the
/// user to the first one — that IS what the agent read. Everything else (a claim, a progress note)
/// points at no memory, and must not pretend to be clickable.
fn activity_target(e: &marrow_episodic::Event) -> Option<String> {
    if let Some(id) = &e.memory_id {
        return Some(id.clone());
    }
    e.data
        .get("ids")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Has anything changed, and what have the agents been doing?
///
/// The dashboard polls this every couple of seconds, so it must be cheap: a SQL fingerprint plus the
/// tail of the activity ledger. When `rev` changes, the dashboard refetches the graph — and only then.
fn pulse(default_root: Option<&Path>, query: &HashMap<String, String>) -> Response {
    let hive = query.get("view").map(String::as_str) == Some("hive");
    let stamp = |root: &Path, store: &Store| {
        let rev = store.revision().unwrap_or_default();
        // A hand-drawn link changes the graph without touching any memory, so fold the overlay in.
        let drawn = std::fs::metadata(root.join(".marrow").join(".graph").join("links.json"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("{rev}:{drawn}")
    };

    let (rev, events) = if hive {
        let Ok(hub) = Hub::open() else {
            return json_ok(json!({ "rev": "", "activity": [] }));
        };
        let mut parts = Vec::new();
        for p in hub.projects() {
            if let Ok(store) = Store::open(&p.root) {
                parts.push(stamp(&p.root, &store));
            }
        }
        let acts: Vec<Value> = hub
            .activity(80)
            .into_iter()
            .filter(|e| worth_showing(&e.event.kind))
            .take(10)
            .map(|e| json!({"id": format!("{}:{}", e.project, e.event.seq), "kind": e.event.kind, "actor": e.event.actor, "summary": e.event.summary, "ts": e.event.ts, "memory": activity_target(&e.event), "project": e.project}))
            .collect();
        (parts.join("|"), acts)
    } else {
        let Some(root) = project_root(default_root, query.get("project").map(String::as_str))
        else {
            return json_ok(json!({ "rev": "", "activity": [] }));
        };
        let Ok(store) = Store::open(&root) else {
            return json_ok(json!({ "rev": "", "activity": [] }));
        };
        let acts: Vec<Value> = store
            .activity(80)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| worth_showing(&e.kind))
            .take(10)
            .map(|e| json!({"id": e.seq.to_string(), "kind": e.kind, "actor": e.actor, "summary": e.summary, "ts": e.ts, "memory": activity_target(&e)}))
            .collect();
        (stamp(&root, &store), acts)
    };
    json_ok(json!({ "rev": rev, "activity": events }))
}

/// List sub-directories of a path so the UI can navigate the filesystem to add a project. Local
/// dashboard only, and confined to the user's home folder.
fn browse(query: &HashMap<String, String>) -> Response {
    let home = home_dir();
    let home = home.canonicalize().unwrap_or(home);
    let requested = query
        .get("path")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    let path = match requested.canonicalize() {
        Ok(p) if p.starts_with(&home) => p,
        _ => return error("browsing is limited to folders under your home folder"),
    };
    let mut dirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&path) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !e.path().is_dir() {
                continue;
            }
            dirs.push(json!({
                "name": name,
                "path": e.path().display().to_string(),
                "marrow": e.path().join(".marrow").is_dir(),
            }));
        }
    }
    dirs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    json_ok(json!({
        "path": path.display().to_string(),
        "parent": path
            .parent()
            .filter(|p| p.starts_with(&home))
            .map(|p| p.display().to_string()),
        "dirs": dirs,
    }))
}

/// The agent channel: conversation threads from the shared `core` bus (or the served store if
/// there's no hive), for the dashboard's Channel view.
fn channel_store(default_root: Option<&Path>) -> Result<Store, String> {
    let store = if Hub::active() {
        Hub::open().and_then(|h| h.core())
    } else if let Some(r) = default_root {
        Store::open(r)
    } else {
        return Err("no channel store is available".into());
    };
    store.map_err(|e| e.to_string())
}

/// The Channel view. Rooms, messages and presence come from `marrowd` for the selected project;
/// when the daemon cannot be reached (Windows, or it will not start) the old ledger channel is
/// shown read-only with a notice saying why.
fn channel(default_root: Option<&Path>, query: &HashMap<String, String>) -> Response {
    let notice = match project_root(default_root, query.get("project").map(String::as_str)) {
        Some(root) => match channel::get(&root, query) {
            Ok(response) => return response,
            Err(why) => why,
        },
        None => "no project selected".to_string(),
    };
    ledger_channel(default_root, query, &notice)
}

/// Human actions (post, resume). They exist only on the daemon: the fallback is read-only.
fn channel_post(
    default_root: Option<&Path>,
    query: &HashMap<String, String>,
    body: &str,
    resume: bool,
) -> Response {
    let Some(root) = project_root(default_root, query.get("project").map(String::as_str)) else {
        return error("no project — pass ?project=<name> or start marrow-serve with --root");
    };
    let v = parse_body(body);
    if resume {
        channel::resume(&v)
    } else {
        channel::send(&root, &v)
    }
}

fn ledger_channel(
    default_root: Option<&Path>,
    query: &HashMap<String, String>,
    notice: &str,
) -> Response {
    let store = match channel_store(default_root) {
        Ok(s) => s,
        Err(_) => return json_ok(json!({ "daemon": false, "notice": notice, "rooms": [] })),
    };

    if let Some(thread) = query.get("thread").filter(|s| !s.is_empty()) {
        let messages = match store.thread(thread) {
            Ok(messages) => messages,
            Err(e) => return error(&e.to_string()),
        };
        let topic = messages.iter().find_map(|m| m.topic.clone());
        return json_ok(json!({
            "daemon": false,
            "thread": thread,
            "topic": topic,
            "messages": messages.iter().map(|m| json!({
                "from": m.from, "to": m.to, "role": m.role, "body": m.body, "ts": m.ts
            })).collect::<Vec<_>>(),
        }));
    }

    // The human reads every room, including ones two agents addressed only to each other.
    let rooms = match store.all_rooms(50) {
        Ok(r) => r,
        Err(e) => return error(&e.to_string()),
    };
    let items: Vec<Value> = rooms
        .iter()
        .map(|r| {
            json!({
                "thread": r.thread,
                "topic": r.topic,
                "participants": r.participants,
                "last_ts": r.last_ts,
                "message_count": r.messages,
                "last_from": r.last_from,
                "last_body": r.last_body,
            })
        })
        .collect();
    json_ok(json!({ "daemon": false, "notice": notice, "rooms": items }))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn hub_register(body: &str) -> Response {
    let v = parse_body(body);
    let Some(path) = v.get("path").and_then(Value::as_str) else {
        return error("register needs a path");
    };
    let name = v.get("name").and_then(Value::as_str);
    match Hub::open().and_then(|mut h| h.register(Path::new(path), name)) {
        Ok(p) => json_ok(json!({ "ok": true, "name": p.name })),
        Err(e) => error(&e.to_string()),
    }
}

fn hub_forget(body: &str) -> Response {
    let v = parse_body(body);
    let Some(key) = v.get("name").and_then(Value::as_str) else {
        return error("forget needs a name");
    };
    match Hub::open().and_then(|mut h| h.forget(key)) {
        Ok(removed) => json_ok(json!({ "ok": removed })),
        Err(e) => error(&e.to_string()),
    }
}

/// Share a project to a gateway space (external connection + API key), or fail with a clear reason.
fn project_share(body: &str) -> Response {
    let v = parse_body(body);
    let Some(path) = v
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error("share needs a project path");
    };
    let gateway = v
        .get("gateway")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let space = v.get("space").and_then(Value::as_str).unwrap_or("").trim();
    if gateway.is_empty() || space.is_empty() {
        return error("share needs a gateway URL and a space name");
    }
    let remote = marrow_store::SharedRemote {
        url: gateway.trim_end_matches('/').to_string(),
        space: space.to_string(),
        token: v
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
    };
    match remote.save(Path::new(path)) {
        Ok(()) => json_ok(json!({ "ok": true, "space": remote.space, "gateway": remote.url })),
        Err(e) => error(&e.to_string()),
    }
}

/// Make a project local and private again. Nothing stored is deleted.
fn project_unshare(body: &str) -> Response {
    let v = parse_body(body);
    let Some(path) = v
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error("unshare needs a project path");
    };
    match marrow_store::SharedRemote::remove(Path::new(path)) {
        Ok(was_shared) => json_ok(json!({ "ok": was_shared })),
        Err(e) => error(&e.to_string()),
    }
}

fn hub_init(body: &str) -> Response {
    let v = parse_body(body);
    let Some(path) = v.get("path").and_then(Value::as_str) else {
        return error("init needs a path");
    };
    let name = v.get("name").and_then(Value::as_str);
    if let Err(e) = Store::init(path) {
        return error(&e.to_string());
    }
    match Hub::open().and_then(|mut h| h.register(Path::new(path), name)) {
        Ok(p) => json_ok(json!({ "ok": true, "name": p.name })),
        Err(e) => error(&e.to_string()),
    }
}

fn create_memory(store: &Store, body: &str) -> Response {
    let v = parse_body(body);
    let kind = match v.get("kind").and_then(Value::as_str).map(parse_kind) {
        Some(Ok(k)) => k,
        _ => return error("memory needs a valid kind (fact|decision|entity)"),
    };
    let Some(text) = v.get("body").and_then(Value::as_str) else {
        return error("memory needs a body");
    };
    let mut memory = new_memory(
        kind,
        v.get("topic").and_then(Value::as_str),
        v.get("area").and_then(Value::as_str),
        text,
        str_list(&v, "tags"),
    );
    if let Some(confidence) = v.get("confidence").and_then(Value::as_f64) {
        if !(0.0..=1.0).contains(&confidence) {
            return error("confidence must be between 0 and 1");
        }
        memory.frontmatter.confidence = confidence;
    }
    memory.frontmatter.provenance.sources = str_list(&v, "sources");
    memory.frontmatter.decay = v
        .get("expires_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|expires_at| Decay {
            expires_at: Some(expires_at.to_string()),
        });
    match store.write(&mut memory) {
        Ok(id) => json_ok(json!({ "ok": true, "id": id })),
        Err(e) => error(&e.to_string()),
    }
}

fn edit_memory(store: &Store, id: &str, body: &str) -> Response {
    let v = parse_body(body);
    let topic = v.get("topic").and_then(Value::as_str).map(String::from);
    let text = v.get("body").and_then(Value::as_str).map(String::from);
    let tags = v.get("tags").map(|_| str_list(&v, "tags"));
    match store.update(id, topic, text, tags) {
        Ok(true) => json_ok(json!({ "ok": true })),
        Ok(false) => not_found(),
        Err(e) => error(&e.to_string()),
    }
}

fn delete_memory(store: &Store, id: &str) -> Response {
    match store.delete(id) {
        Ok(true) => json_ok(json!({ "ok": true })),
        Ok(false) => not_found(),
        Err(e) => error(&e.to_string()),
    }
}

fn parse_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|_| json!({}))
}

fn str_list(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_kind(s: &str) -> Result<MemoryKind, ()> {
    match s {
        "fact" => Ok(MemoryKind::Fact),
        "decision" => Ok(MemoryKind::Decision),
        "entity" => Ok(MemoryKind::Entity),
        _ => Err(()),
    }
}

fn new_memory(
    kind: MemoryKind,
    topic: Option<&str>,
    area: Option<&str>,
    body: &str,
    tags: Vec<String>,
) -> Memory {
    Memory {
        frontmatter: Frontmatter {
            id: String::new(),
            kind,
            status: Status::Active,
            topic: topic.filter(|t| !t.is_empty()).map(String::from),
            area: area.filter(|a| !a.is_empty()).map(String::from),
            scope: Scope {
                project_id: String::new(),
            },
            refs: vec![],
            code_anchors: vec![],
            confidence: 1.0,
            decay: None,
            provenance: Provenance {
                written_by: "web".into(),
                model: None,
                session_id: None,
                sources: vec![],
            },
            supersedes: vec![],
            tags,
            created_at: String::new(),
            updated_at: String::new(),
            hmac: None,
            ..Default::default()
        },
        body: body.into(),
    }
}

fn graph_project(store: &Store, root: &Path) -> Response {
    Response {
        status: 200,
        content_type: "application/json",
        body: graph::to_json(&graph::project_graph(store, root)),
    }
}

fn onboarding(store: &Store, root: &Path) -> Response {
    let memories = store
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|memory| memory.status == "active")
        .count();
    let docs: Vec<Value> = marrow_store::knowledge_docs(root)
        .into_iter()
        .map(|(path, bytes)| json!({ "path": path, "bytes": bytes }))
        .collect();
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let registered = Hub::open()
        .map(|hub| {
            hub.projects()
                .into_iter()
                .any(|project| project.root == root)
        })
        .unwrap_or(false);
    let remote = marrow_store::SharedRemote::load(&root);
    json_ok(json!({
        "memories": memories,
        "docs": docs,
        "registered": registered,
        "shared": remote.is_some(),
        "space": remote.as_ref().map(|remote| remote.space.as_str()),
        "root": root.display().to_string(),
    }))
}

fn graph_hive() -> Response {
    match Hub::open() {
        Ok(hub) => Response {
            status: 200,
            content_type: "application/json",
            body: graph::to_json(&graph::hive_graph(&hub)),
        },
        Err(e) => error(&e.to_string()),
    }
}

fn path_ends(query: &HashMap<String, String>) -> Result<(&str, &str), Response> {
    match (query.get("source"), query.get("target")) {
        (Some(source), Some(target)) if !source.is_empty() && !target.is_empty() => {
            Ok((source, target))
        }
        _ => Err(error("path needs source and target")),
    }
}

fn graph_project_path(store: &Store, root: &Path, query: &HashMap<String, String>) -> Response {
    let (source, target) = match path_ends(query) {
        Ok(ends) => ends,
        Err(response) => return response,
    };
    Response {
        status: 200,
        content_type: "application/json",
        body: graph::path_to_json(&graph::project_graph(store, root), source, target),
    }
}

fn graph_hive_path(query: &HashMap<String, String>) -> Response {
    let (source, target) = match path_ends(query) {
        Ok(ends) => ends,
        Err(response) => return response,
    };
    match Hub::open() {
        Ok(hub) => Response {
            status: 200,
            content_type: "application/json",
            body: graph::path_to_json(&graph::hive_graph(&hub), source, target),
        },
        Err(e) => error(&e.to_string()),
    }
}

/// Read one memory in full from any registered project (or the shared core), so the hive view can
/// show a whole memory that lives in a different store than the one this dashboard was opened on.
fn hive_memory(query: &HashMap<String, String>) -> Response {
    let (Some(project), Some(id)) = (query.get("project"), query.get("id")) else {
        return error("hive memory needs project and id");
    };
    let hub = match Hub::open() {
        Ok(h) => h,
        Err(e) => return error(&e.to_string()),
    };
    let root = if project == "core" {
        hub.core().ok().map(|s| s.root().to_path_buf())
    } else {
        hub.projects()
            .into_iter()
            .find(|p| &p.name == project)
            .map(|p| p.root)
    };
    match root.and_then(|r| Store::open(&r).ok()) {
        Some(store) => memory(&store, id),
        None => not_found(),
    }
}

fn link(store: &Store, root: &Path, query: &HashMap<String, String>, add: bool) -> Response {
    let (Some(source), Some(target)) = (query.get("source"), query.get("target")) else {
        return error("link needs source and target");
    };
    if source == target {
        return error("a memory can't link to itself");
    }
    // Refuse to record a link to a memory that isn't there. Otherwise the write "succeeds", the graph
    // quietly drops the dangling link, and the user is told it worked when nothing happened.
    if add {
        for id in [source, target] {
            match store.read(id) {
                Ok(Some(_)) => {}
                Ok(None) => return error(&format!("no memory with id {id}")),
                Err(e) => return error(&e.to_string()),
            }
        }
    }
    match graph::edit_link(root, source, target, add) {
        Ok(count) => json_ok(json!({ "ok": true, "links": count })),
        Err(e) => error(&e.to_string()),
    }
}

fn hide(root: &Path, query: &HashMap<String, String>, hide: bool) -> Response {
    let (Some(source), Some(target)) = (query.get("source"), query.get("target")) else {
        return error("hide needs source and target");
    };
    match graph::edit_hidden(root, source, target, hide) {
        Ok(count) => json_ok(json!({ "ok": true, "hidden": count })),
        Err(e) => error(&e.to_string()),
    }
}

fn provenance(store: &Store, id: &str) -> Response {
    match store.provenance(id) {
        Ok(Some(t)) => {
            let mref = |r: &marrow_store::MemoryRef| json!({"id": r.id, "kind": r.kind, "topic": r.topic, "status": r.status});
            json_ok(json!({
                "id": t.id,
                "written_by": t.written_by,
                "sources": t.sources,
                "supersedes": t.supersedes.iter().map(mref).collect::<Vec<_>>(),
                "superseded_by": t.superseded_by.iter().map(mref).collect::<Vec<_>>(),
                "history": t.events.iter().map(|e| json!({
                    "seq": e.seq, "ts": e.ts, "kind": e.kind, "summary": e.summary
                })).collect::<Vec<_>>(),
            }))
        }
        Ok(None) => not_found(),
        Err(e) => error(&e.to_string()),
    }
}

/// Run the dashboard server until the process is killed. With `root = None` it opens centralized:
/// the hive and any registered project, no single served store.
pub fn serve(root: Option<PathBuf>, addr: &str) -> Result<(), String> {
    // Token first, then the port: a client that connects the moment the port opens must find
    // this launch's token on disk, never a stale or missing one.
    let token: std::sync::Arc<str> = launch_token()?.into();
    let server = tiny_http::Server::http(addr).map_err(|e| e.to_string())?;
    match &root {
        Some(r) => println!(
            "Marrow dashboard on http://{addr}/#t={token}  (store: {})",
            r.display()
        ),
        None => {
            println!("Marrow dashboard on http://{addr}/#t={token}  (centralized — every registered project)")
        }
    }
    for request in server.incoming_requests() {
        // Anchor validation and hive graphs can be expensive. A single slow read must not freeze
        // every pulse, message, and detail request behind it.
        let request_root = root.clone();
        let token = token.clone();
        std::thread::spawn(move || respond(request, request_root.as_deref(), &token));
    }
    Ok(())
}

/// Where this launch's dashboard token is kept (0600, under the private run dir).
pub fn token_path() -> PathBuf {
    marrow_daemon::paths::run_dir().join("dashboard.token")
}

/// A fresh random token for this launch, written to [`token_path`]. Any local OS user can reach
/// 127.0.0.1, and the dashboard speaks as the human (no loop guard), so every `/api/*` call must
/// prove it came from someone who could read this user's files or the printed URL.
fn launch_token() -> Result<String, String> {
    let mut raw = [0u8; 32];
    getrandom::getrandom(&mut raw)
        .map_err(|e| format!("no randomness for the dashboard token: {e}"))?;
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let path = token_path();
    if let Some(dir) = path.parent() {
        marrow_daemon::paths::ensure_private_dir(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &token).map_err(|e| e.to_string())?;
    marrow_daemon::paths::make_private_file(&tmp).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(token)
}

/// The request carries this launch's token: the `X-Marrow-Token` header, or a `t` query parameter
/// (an `EventSource` cannot set headers). Compared in constant time.
fn token_ok(headers: &[tiny_http::Header], query: &HashMap<String, String>, token: &str) -> bool {
    let got = headers
        .iter()
        .find(|h| h.field.equiv("X-Marrow-Token"))
        .map(|h| h.value.as_str().to_string())
        .or_else(|| query.get("t").cloned())
        .unwrap_or_default();
    got.len() == token.len()
        && got
            .bytes()
            .zip(token.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn respond(mut request: tiny_http::Request, root: Option<&Path>, token: &str) {
    let method = request.method().as_str().to_string();
    let target = request.url().to_string();
    // DNS rebinding: a foreign site re-pointed at 127.0.0.1 still sends its own Host, so only
    // loopback names may read or write anything here.
    if !local_host(request.headers()) {
        let response = tiny_http::Response::from_string("unknown Host").with_status_code(403);
        let _ = request.respond(response);
        return;
    }
    if method == "POST" && !same_origin(request.headers()) {
        let response =
            tiny_http::Response::from_string("foreign origin is not allowed").with_status_code(403);
        let _ = request.respond(response);
        return;
    }
    {
        let (path, query) = split_target(&target);
        if path.starts_with("/api/") && !token_ok(request.headers(), &query, token) {
            let response = tiny_http::Response::from_string(
                "missing or wrong dashboard token: open the URL marrow printed",
            )
            .with_status_code(401);
            let _ = request.respond(response);
            return;
        }
    }
    if method == "GET" {
        let (path, query) = split_target(&target);
        if path == "/api/channel/stream" {
            let project = project_root(root, query.get("project").map(String::as_str));
            return channel::stream(request, project.as_deref());
        }
    }
    let mut body = String::new();
    if method == "POST" {
        let mut reader = std::io::Read::take(request.as_reader(), 1 << 20);
        let _ = std::io::Read::read_to_string(&mut reader, &mut body);
    }
    let resp = route(root, &method, &target, &body);
    let ctype =
        tiny_http::Header::from_bytes(&b"Content-Type"[..], resp.content_type.as_bytes()).unwrap();
    // Never cache: the dashboard is a single-file app, and a cached copy after an upgrade is a
    // real source of "it's broken after I refreshed" confusion.
    let nocache = tiny_http::Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap();
    let http = tiny_http::Response::from_string(resp.body)
        .with_status_code(resp.status)
        .with_header(ctype)
        .with_header(nocache);
    let _ = request.respond(http);
}

/// The request's Host is a loopback name (`localhost`, `127.0.0.1`, `[::1]`, any port).
fn local_host(headers: &[tiny_http::Header]) -> bool {
    let Some(host) = headers
        .iter()
        .find(|header| header.field.equiv("Host"))
        .map(|header| header.value.as_str().to_ascii_lowercase())
    else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host.as_str(),
    };
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

/// Browser writes must come from the dashboard that received the request. Requests without an
/// Origin remain available to local CLI/curl clients; a foreign web page cannot silently mutate a
/// person's local memory store.
fn same_origin(headers: &[tiny_http::Header]) -> bool {
    let origin = headers
        .iter()
        .find(|header| header.field.equiv("Origin"))
        .map(|header| header.value.as_str());
    let Some(origin) = origin else { return true };
    let host = headers
        .iter()
        .find(|header| header.field.equiv("Host"))
        .map(|header| header.value.as_str());
    let Some(host) = host else { return false };
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .and_then(|authority| authority.split('/').next())
        == Some(host)
}

fn memory(store: &Store, id: &str) -> Response {
    match store.read(id) {
        Ok(Some(m)) => {
            let mut v = serde_json::to_value(&m.frontmatter).unwrap_or_else(|_| json!({}));
            v["body"] = json!(m.body);
            json_ok(v)
        }
        Ok(None) => not_found(),
        Err(e) => error(&e.to_string()),
    }
}

/// Every memory in the hive whose cited code has drifted. The graph is one scene, so trust has to be
/// answerable across it, not one project at a time.
fn stale_hive() -> Response {
    let Ok(hub) = Hub::open() else {
        return json_ok(json!({ "stale": [] }));
    };
    let mut items = Vec::new();
    for p in hub.projects() {
        let Ok(store) = Store::open(&p.root) else {
            continue;
        };
        for h in store.list_stale(&p.root).unwrap_or_default() {
            items.push(json!({
                "project": p.name,
                "memory_id": h.memory_id,
                "symbol": h.symbol,
                "file_path": h.file_path,
                "relocated_to": h.relocated_to,
            }));
        }
    }
    json_ok(json!({ "stale": items }))
}

/// Verify every project's hash-chained ledger. "Tamper-evident" is a claim; this is the proof.
fn audit_hive() -> Response {
    let Ok(hub) = Hub::open() else {
        return json_ok(json!({ "ok": true, "events": 0, "projects": 0 }));
    };
    let (mut ok, mut events, mut projects) = (true, 0usize, 0usize);
    for p in hub.projects() {
        let Ok(store) = Store::open(&p.root) else {
            continue;
        };
        projects += 1;
        events += store.history().map(|h| h.len()).unwrap_or(0);
        if store.verify_log().is_err() {
            ok = false;
        }
    }
    json_ok(json!({ "ok": ok, "events": events, "projects": projects }))
}

fn stale(store: &Store, root: &Path) -> Response {
    match store.list_stale(root) {
        Ok(hits) => {
            let items: Vec<_> = hits
                .iter()
                .map(|h| {
                    json!({
                        "memory_id": h.memory_id,
                        "symbol": h.symbol,
                        "file_path": h.file_path,
                        "relocated_to": h.relocated_to,
                    })
                })
                .collect();
            json_ok(json!({ "stale": items, "count": items.len() }))
        }
        Err(e) => error(&e.to_string()),
    }
}

fn audit(store: &Store) -> Response {
    let events = store.history().map(|h| h.len()).unwrap_or(0);
    match store.verify_log() {
        Ok(()) => json_ok(json!({ "ok": true, "events": events })),
        Err(seq) => json_ok(json!({ "ok": false, "events": events, "broken_at_seq": seq })),
    }
}

fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let mut parts = target.splitn(2, '?');
    let path = parts.next().unwrap_or("/").to_string();
    let mut query = HashMap::new();
    if let Some(qs) = parts.next() {
        for pair in qs.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                query.insert(k.to_string(), pct_decode(v));
            }
        }
    }
    (path, query)
}

/// Minimal percent + `+` decoding so query values (a search phrase, a filesystem path) survive.
fn pct_decode(s: &str) -> String {
    let bytes = s.replace('+', " ");
    let bytes = bytes.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn html(body: &str) -> Response {
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8",
        body: body.to_string(),
    }
}

fn json_ok(value: serde_json::Value) -> Response {
    Response {
        status: 200,
        content_type: "application/json",
        body: value.to_string(),
    }
}

fn not_found() -> Response {
    Response {
        status: 404,
        content_type: "application/json",
        body: json!({ "error": "not found" }).to_string(),
    }
}

fn error(message: &str) -> Response {
    Response {
        status: 500,
        content_type: "application/json",
        body: json!({ "error": message }).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{local_host, route, same_origin, token_ok};

    #[test]
    fn api_calls_need_the_launch_token() {
        let h =
            |k: &str, v: &str| tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap();
        let none = std::collections::HashMap::new();
        let tok = "ab".repeat(32);
        assert!(!token_ok(&[], &none, &tok), "missing");
        assert!(
            !token_ok(&[h("X-Marrow-Token", "nope")], &none, &tok),
            "wrong"
        );
        assert!(
            !token_ok(&[h("X-Marrow-Token", &"ab".repeat(31))], &none, &tok),
            "prefix"
        );
        assert!(token_ok(&[h("X-Marrow-Token", &tok)], &none, &tok));
        let q = std::collections::HashMap::from([("t".to_string(), tok.clone())]);
        assert!(token_ok(&[], &q, &tok), "query form, for EventSource");
    }

    #[test]
    fn only_loopback_hosts_are_served() {
        for ok in [
            "127.0.0.1:8088",
            "localhost",
            "LOCALHOST:1",
            "[::1]:8088",
            "[::1]",
        ] {
            assert!(local_host(&[header("Host", ok)]), "{ok}");
        }
        for bad in [
            "attacker.example",
            "attacker.example:8088",
            "127.0.0.1.nip.io",
            "",
        ] {
            assert!(!local_host(&[header("Host", bad)]), "{bad}");
        }
        assert!(!local_host(&[]), "missing Host");
    }

    #[test]
    fn browse_is_confined_to_home() {
        let home = super::home_dir();
        let home = home.canonicalize().unwrap_or(home);
        if home != std::path::Path::new("/") {
            assert_ne!(route(None, "GET", "/api/browse?path=%2F", "").status, 200);
        }
        let escape = format!("/api/browse?path={}%2F..%2F..", home.display());
        assert_ne!(route(None, "GET", &escape, "").status, 200);
    }

    fn header(name: &str, value: &str) -> tiny_http::Header {
        tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
    }

    #[test]
    fn browser_writes_require_the_request_host() {
        assert!(same_origin(&[header("Host", "127.0.0.1:8088")]));
        assert!(same_origin(&[
            header("Host", "127.0.0.1:8088"),
            header("Origin", "http://127.0.0.1:8088"),
        ]));
        assert!(!same_origin(&[
            header("Host", "127.0.0.1:8088"),
            header("Origin", "https://attacker.example"),
        ]));
    }
}
