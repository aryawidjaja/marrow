//! The Marrow served backbone.
//!
//! A single HTTP endpoint, `POST /v1/rpc`, carries the same tool calls the local MCP server runs —
//! so a device points its Marrow at this backbone and every device sharing a project shares one
//! brain. Requests are routed to a per-space store under a server-side data dir.
//!
//! Threat model: callers are authenticated by bearer token (see [`auth`]); a user token reaches
//! only its own spaces and is recorded as the author of what it writes. Every call runs through
//! [`marrow_mcp::tools::call_in_space`], so only remote-safe tools run and nothing — channel
//! included — ever reaches the host's own hive or files outside the space. [`handle`] is a plain
//! function so the whole API is testable without a socket; [`serve`] runs the tiny_http loop.

pub mod auth;
pub mod relay;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Server configuration.
pub struct Config {
    /// Directory holding one store per space (`<data_dir>/<space>/.marrow`) and `tokens.toml`.
    pub data_dir: PathBuf,
    /// Admin bearer token (`MARROW_TOKEN`): every space, client-chosen authors.
    pub token: Option<String>,
    /// Requests per minute per principal; 0 disables the limit.
    pub rate_limit: u32,
    hits: Mutex<HashMap<String, (Instant, u32)>>,
}

impl Config {
    pub fn new(data_dir: PathBuf, token: Option<String>) -> Self {
        Config {
            data_dir,
            token,
            rate_limit: DEFAULT_RATE_LIMIT,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Whether any credential is configured. Without one, every request is authorized, so main
    /// binds loopback only.
    pub fn requires_auth(&self) -> bool {
        self.token.is_some() || auth::tokens_path(&self.data_dir).exists()
    }

    /// Fixed one-minute window per principal; bounded by the number of principals.
    fn allow(&self, who: &str) -> bool {
        if self.rate_limit == 0 {
            return true;
        }
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let entry = hits.entry(who.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(60) {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= self.rate_limit
    }
}

const DEFAULT_RATE_LIMIT: u32 = 600;

/// A ready-to-send response.
pub struct Reply {
    pub status: u16,
    pub body: String,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        body: body.to_string(),
    }
}

fn refuse(status: u16, error: &str) -> Reply {
    reply(status, json!({"ok": false, "error": error}))
}

/// The default space when a request names none.
const DEFAULT_PROJECT: &str = "default";

/// A plain slug: can never escape the data dir.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with('.')
}

fn safe_project(name: &str) -> Option<String> {
    let name = if name.is_empty() {
        DEFAULT_PROJECT
    } else {
        name
    };
    valid_name(name).then(|| name.to_string())
}

/// Serializes first-touch initialization of a space so two concurrent requests can't race to
/// create the same store. Contended only on a space's very first request; a no-op afterward.
static INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn store_root(cfg: &Config, project: &str) -> Result<PathBuf, String> {
    let project = safe_project(project).ok_or("invalid project name")?;
    let root = cfg.data_dir.join(project);
    if !root.join(".marrow").is_dir() {
        let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !root.join(".marrow").is_dir() {
            marrow_store::Store::init(&root).map_err(|e| e.to_string())?;
        }
    }
    Ok(root)
}

/// Request body cap: a memory is small, and a giant or slow POST must not exhaust memory.
pub const MAX_BODY: usize = 256 * 1024;

/// Channel tools: their reader identity comes from `me`/`session`/`by`, never the space name.
const CHANNEL_TOOLS: &[&str] = &["mem_ask", "mem_rooms", "mem_inbox", "mem_reply"];

/// Handle one request. `auth` is the Authorization header value, `body` the raw request body.
pub fn handle(cfg: &Config, method: &str, path: &str, auth: Option<&str>, body: &str) -> Reply {
    if method == "GET" && path == "/health" {
        return reply(
            200,
            json!({"ok": true, "service": "marrow-server", "version": env!("CARGO_PKG_VERSION")}),
        );
    }
    if body.len() > MAX_BODY {
        return refuse(413, "request body too large");
    }
    let principal = match auth::authenticate(&cfg.data_dir, cfg.token.as_deref(), auth) {
        Ok(p) => p,
        Err((status, e)) => return refuse(status, &e),
    };
    if !cfg.allow(&principal.name) {
        return refuse(429, "rate limit exceeded; retry in a minute");
    }
    match (method, path) {
        ("POST", "/v1/rpc") => rpc(cfg, &principal, body),
        ("POST", "/v1/relay/send") => relay::send(cfg, &principal, body),
        _ => refuse(404, "not found"),
    }
}

fn rpc(cfg: &Config, principal: &auth::Principal, body: &str) -> Reply {
    let req: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => return refuse(400, &format!("bad json: {e}")),
    };
    let Some(tool) = req.get("tool").and_then(Value::as_str) else {
        return refuse(400, "missing 'tool'");
    };
    let project = match safe_project(req.get("project").and_then(Value::as_str).unwrap_or("")) {
        Some(project) => project,
        None => return refuse(400, "invalid project name"),
    };
    if !principal.may_use(&project) {
        return refuse(403, "this token has no access to that space");
    }
    let mut args = req.get("args").cloned().unwrap_or_else(|| json!({}));
    let Some(fields) = args.as_object_mut() else {
        return refuse(400, "'args' must be an object");
    };
    if CHANNEL_TOOLS.contains(&tool) {
        // The space name is shared by every reader: as an identity it would let one reader's ack
        // mark the channel read for everyone.
        fields.remove("project");
    } else {
        fields.insert("project".into(), json!(project));
    }
    if !principal.admin {
        // A user token speaks only as itself: it is the author and the only reader identity.
        fields.insert("by".into(), json!(principal.name));
        if CHANNEL_TOOLS.contains(&tool) {
            fields.insert("me".into(), json!(principal.name));
            fields.remove("session");
        }
    }
    let root = match store_root(cfg, &project) {
        Ok(r) => r,
        Err(e) => return refuse(400, &e),
    };
    // The token principal is the viewer of every retrieval lane; the admin token owns the store.
    let viewer = marrow_store::Viewer {
        principal: principal.name.clone(),
        is_owner_of_store: principal.admin,
    };
    match marrow_mcp::team::call_as(&root, tool, &args, viewer) {
        Ok(text) => reply(200, json!({"ok": true, "result": passthrough(&text)})),
        Err(e) => reply(200, json!({"ok": false, "error": e})),
    }
}

/// Tool results are already JSON strings; re-embed them as JSON when they parse, else as text.
fn passthrough(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

/// Run the backbone until the process is killed. A small thread pool serves requests concurrently
/// so many devices don't queue behind one another; SQLite serializes writes under the hood.
pub fn serve(cfg: Config, addr: &str) -> Result<(), String> {
    use std::sync::Arc;
    let server = Arc::new(tiny_http::Server::http(addr).map_err(|e| e.to_string())?);
    let cfg = Arc::new(cfg);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);
    let auth_note = if cfg.requires_auth() {
        "token required"
    } else {
        "OPEN (no token)"
    };
    println!(
        "Marrow backbone on http://{addr}  (data: {}, {auth_note}, {workers} workers)",
        cfg.data_dir.display()
    );
    let mut handles = Vec::new();
    for _ in 0..workers {
        let server = Arc::clone(&server);
        let cfg = Arc::clone(&cfg);
        handles.push(std::thread::spawn(move || {
            while let Ok(request) = server.recv() {
                serve_one(&cfg, request);
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

fn serve_one(cfg: &Config, mut request: tiny_http::Request) {
    let method = request.method().as_str().to_string();
    let path = request.url().split('?').next().unwrap_or("/").to_string();
    if path == "/v1/relay/stream" {
        return relay::stream(cfg, request);
    }
    let auth = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().to_string());
    let mut raw = Vec::new();
    // Read one byte past the cap so an oversized body is refused rather than silently truncated.
    let mut reader = std::io::Read::take(request.as_reader(), MAX_BODY as u64 + 1);
    let _ = std::io::Read::read_to_end(&mut reader, &mut raw);
    let body = String::from_utf8_lossy(&raw);
    let r = handle(cfg, &method, &path, auth.as_deref(), &body);
    let resp = tiny_http::Response::from_string(r.body).with_status_code(r.status);
    let resp = match tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
        Ok(h) => resp.with_header(h),
        Err(_) => resp,
    };
    let _ = request.respond(resp);
}

/// Resolve config from CLI-style overrides falling back to env then defaults.
pub fn config_from(data_dir: Option<PathBuf>, token: Option<String>) -> Config {
    let data_dir = data_dir
        .or_else(|| std::env::var_os("MARROW_DATA").map(PathBuf::from))
        .unwrap_or_else(|| Path::new("marrow-data").to_path_buf());
    let token = token
        .or_else(|| std::env::var("MARROW_TOKEN").ok())
        .filter(|t| !t.is_empty());
    let mut cfg = Config::new(data_dir, token);
    if let Some(n) = std::env::var("MARROW_RATE_LIMIT")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        cfg.rate_limit = n;
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(token: Option<&str>) -> (Config, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (
            Config::new(dir.path().to_path_buf(), token.map(String::from)),
            dir,
        )
    }

    fn call(c: &Config, auth: Option<&str>, body: Value) -> Reply {
        handle(c, "POST", "/v1/rpc", auth, &body.to_string())
    }

    #[test]
    fn health_is_open_and_rpc_round_trips() {
        let (c, _d) = cfg(None);
        let h = handle(&c, "GET", "/health", None, "");
        assert_eq!(h.status, 200);

        let write = handle(
            &c,
            "POST",
            "/v1/rpc",
            None,
            r#"{"tool":"mem_write","project":"team","args":{"kind":"decision","topic":"auth","body":"Use JWT."}}"#,
        );
        assert_eq!(write.status, 200);
        assert!(write.body.contains("\"ok\":true"));

        let search = handle(
            &c,
            "POST",
            "/v1/rpc",
            None,
            r#"{"tool":"mem_search","project":"team","args":{"text":"JWT"}}"#,
        );
        assert!(search.body.contains("Use JWT"), "{}", search.body);

        let bootstrap = handle(
            &c,
            "POST",
            "/v1/rpc",
            None,
            r#"{"tool":"mem_bootstrap","project":"team","args":{"goal":"authentication"}}"#,
        );
        assert!(bootstrap.body.contains("Use JWT"), "{}", bootstrap.body);
    }

    #[test]
    fn token_guards_everything_but_health() {
        let (c, _d) = cfg(Some("s3cret"));
        assert_eq!(handle(&c, "GET", "/health", None, "").status, 200);
        assert_eq!(handle(&c, "POST", "/v1/rpc", None, "{}").status, 401);
        assert_eq!(
            handle(
                &c,
                "POST",
                "/v1/rpc",
                Some("Bearer s3cret"),
                r#"{"tool":"mem_status"}"#
            )
            .status,
            200
        );
        assert_eq!(
            handle(&c, "POST", "/v1/rpc", Some("Bearer wrong"), "{}").status,
            401
        );
    }

    #[test]
    fn user_tokens_are_scoped_to_spaces_and_pinned_as_author() {
        let (c, d) = cfg(Some("admin-secret"));
        let alice = auth::add_token(d.path(), "alice", &["team".into()]).unwrap();
        let bearer = format!("Bearer {alice}");
        let other = call(
            &c,
            Some(&bearer),
            json!({"tool": "mem_status", "project": "other"}),
        );
        assert_eq!(other.status, 403);

        let w = call(
            &c,
            Some(&bearer),
            json!({"tool": "mem_write", "project": "team",
                   "args": {"kind": "fact", "body": "Deploys run on Fridays.", "by": "mallory"}}),
        );
        assert!(w.body.contains("\"ok\":true"), "{}", w.body);
        let id = serde_json::from_str::<Value>(&w.body).unwrap()["result"].to_string();
        let id = id.trim_matches('"');
        let read = call(
            &c,
            Some(&bearer),
            json!({"tool": "mem_read", "project": "team", "args": {"id": id}}),
        );
        assert!(read.body.contains("alice"), "{}", read.body);
        assert!(!read.body.contains("mallory"), "{}", read.body);

        auth::revoke_token(d.path(), "alice").unwrap();
        let revoked = call(
            &c,
            Some(&bearer),
            json!({"tool": "mem_status", "project": "team"}),
        );
        assert_eq!(revoked.status, 401);
        // The admin token still reaches every space.
        let admin = call(
            &c,
            Some("Bearer admin-secret"),
            json!({"tool": "mem_status", "project": "other"}),
        );
        assert_eq!(admin.status, 200);
    }

    #[test]
    fn token_principals_are_viewers_and_writes_start_private() {
        let (c, d) = cfg(Some("admin-secret"));
        let alice = format!(
            "Bearer {}",
            auth::add_token(d.path(), "alice", &["team".into()]).unwrap()
        );
        let bob = format!(
            "Bearer {}",
            auth::add_token(d.path(), "bob", &["team".into()]).unwrap()
        );
        let rpc = |who: &str, tool: &str, args: Value| {
            call(
                &c,
                Some(who),
                json!({"tool": tool, "project": "team", "args": args}),
            )
            .body
        };
        let w = rpc(
            &alice,
            "mem_write",
            json!({"kind": "decision", "topic": "pricing", "body": "WOMBAT tier costs 9 dollars."}),
        );
        let id = serde_json::from_str::<Value>(&w).unwrap()["result"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(rpc(&alice, "mem_search", json!({"text": "WOMBAT"})).contains(&id));
        for (tool, args) in [
            ("mem_search", json!({"text": "WOMBAT tier"})),
            ("mem_recall", json!({"text": "WOMBAT tier"})),
            ("mem_read", json!({"id": id})),
            ("mem_areas", json!({})),
            ("mem_bootstrap", json!({"goal": "pricing tier"})),
        ] {
            let out = rpc(&bob, tool, args);
            if tool == "mem_read" {
                // Exactly what a nonexistent id answers.
                assert!(out.contains(&format!("no memory with id {id}")), "{out}");
            } else {
                assert!(!out.contains(&id), "{tool}: {out}");
            }
            assert!(!out.contains("WOMBAT"), "{tool}: {out}");
        }
        // The same topic is free for bob: alice's private decision cannot collide with his.
        let w = rpc(
            &bob,
            "mem_write",
            json!({"kind": "decision", "topic": "pricing", "body": "Bob's draft."}),
        );
        assert!(w.contains("\"ok\":true") && !w.contains(&id), "{w}");
        // The admin token owns the store and sees everything.
        assert!(rpc("Bearer admin-secret", "mem_read", json!({"id": id})).contains("WOMBAT"));
        // Once a human approves, bob sees it, and alice can see that he read it.
        marrow_store::Store::open(d.path().join("team"))
            .unwrap()
            .approve_share(&id, false)
            .unwrap();
        assert!(rpc(&bob, "mem_read", json!({"id": id})).contains("WOMBAT"));
        let audit = rpc(&alice, "mem_audit_reads", json!({}));
        assert!(audit.contains("bob read"), "{audit}");
    }

    #[test]
    fn one_readers_ack_does_not_mark_the_channel_read_for_others() {
        let (c, _d) = cfg(None);
        let post = |args: Value, tool: &str| {
            call(
                &c,
                None,
                json!({"tool": tool, "project": "team", "args": args}),
            )
            .body
        };
        post(
            json!({"to": "all", "topic": "t", "body": "hello team", "by": "alice"}),
            "mem_ask",
        );
        let bob = post(json!({"me": "bob", "ack": true}), "mem_inbox");
        assert!(bob.contains("hello team"), "{bob}");
        let carol = post(json!({"me": "carol"}), "mem_inbox");
        assert!(
            carol.contains("hello team"),
            "bob's ack hid it from carol: {carol}"
        );
    }

    #[test]
    fn oversized_bodies_and_floods_are_refused() {
        let (mut c, _d) = cfg(None);
        let big = "x".repeat(MAX_BODY + 1);
        assert_eq!(handle(&c, "POST", "/v1/rpc", None, &big).status, 413);
        c.rate_limit = 2;
        let status = json!({"tool": "mem_status"});
        assert_eq!(call(&c, None, status.clone()).status, 200);
        assert_eq!(call(&c, None, status.clone()).status, 200);
        assert_eq!(call(&c, None, status).status, 429);
    }

    #[test]
    fn project_names_cannot_escape_the_data_dir() {
        assert!(safe_project("../etc").is_none());
        assert!(safe_project(".hidden").is_none());
        assert_eq!(safe_project("").unwrap(), "default");
        assert_eq!(safe_project("team-app.1").unwrap(), "team-app.1");
    }
}
