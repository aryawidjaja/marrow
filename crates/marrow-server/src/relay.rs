//! Cross-machine relay: agent messages for a space, passed between the `marrowd`s of every machine
//! that shares it. No broker: `POST /v1/relay/send` appends an envelope to the space's log, and
//! `GET /v1/relay/stream?space=…&after=<cursor>` streams it as server-sent events, resuming after
//! the cursor (or from the current head when there is none) with a heartbeat comment every 25 s.
//!
//! The server never reads message bodies; it only pins `from_principal` to the caller's token (a
//! body can never claim another sender) and stamps `id` (the resume cursor) and `ts`. Envelope
//! signatures are checked by the receiving daemons. Bounded: 7 days / 10k envelopes per space,
//! a few concurrent streams per token, the same body cap and rate limit as every other request.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::{auth, refuse, reply, valid_name, Config, Reply};

pub const RETAIN_SECS: i64 = 7 * 86_400;
pub const RETAIN_PER_SPACE: i64 = 10_000;
pub const MAX_STREAMS_PER_TOKEN: usize = 4;
/// Every stream holds a thread; this bounds them.
pub const MAX_STREAMS: usize = 256;
pub const HEARTBEAT: Duration = Duration::from_secs(25);
const PAGE: i64 = 200;
const MAX_ROOM: usize = 64;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One relay log per data dir (`<data_dir>/relay.db`).
pub struct Relay {
    db: Mutex<Connection>,
    /// Bumped on every append; streams wait on `bell` for it to move.
    gen: Mutex<u64>,
    bell: Condvar,
    streams: Mutex<HashMap<String, usize>>,
}

/// Process-wide registry so the relay needs no field in [`Config`].
fn relays() -> &'static Mutex<HashMap<PathBuf, Arc<Relay>>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, Arc<Relay>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn relay(data_dir: &Path) -> Result<Arc<Relay>, String> {
    let mut all = lock(relays());
    if let Some(r) = all.get(data_dir) {
        return Ok(Arc::clone(r));
    }
    let r = Arc::new(Relay::open(data_dir)?);
    all.insert(data_dir.to_path_buf(), Arc::clone(&r));
    Ok(r)
}

impl Relay {
    fn open(data_dir: &Path) -> Result<Relay, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let path = data_dir.join("relay.db");
        let conn = Connection::open(&path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=2000;
             CREATE TABLE IF NOT EXISTS relay (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 space TEXT NOT NULL,
                 ts INTEGER NOT NULL,
                 env TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS relay_space ON relay(space, id);",
        )
        .map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Relay {
            db: Mutex::new(conn),
            gen: Mutex::new(0),
            bell: Condvar::new(),
            streams: Mutex::new(HashMap::new()),
        })
    }

    /// Store one envelope (the server's fields set here), prune the space, wake its streams.
    fn append(&self, space: &str, mut env: serde_json::Map<String, Value>) -> Result<i64, String> {
        let t = now();
        let id = {
            let mut c = lock(&self.db);
            let tx = c.transaction().map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO relay (space, ts, env) VALUES (?1, ?2, '')",
                params![space, t],
            )
            .map_err(|e| e.to_string())?;
            let id = tx.last_insert_rowid();
            env.insert("id".into(), json!(id));
            env.insert("ts".into(), json!(t));
            tx.execute(
                "UPDATE relay SET env = ?2 WHERE id = ?1",
                params![id, Value::Object(env).to_string()],
            )
            .map_err(|e| e.to_string())?;
            prune(&tx, space, t, RETAIN_PER_SPACE).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            id
        };
        *lock(&self.gen) += 1;
        self.bell.notify_all();
        Ok(id)
    }

    fn head(&self, space: &str) -> rusqlite::Result<i64> {
        lock(&self.db).query_row(
            "SELECT COALESCE(MAX(id), 0) FROM relay WHERE space = ?1",
            params![space],
            |r| r.get(0),
        )
    }

    fn after(&self, space: &str, cursor: i64) -> rusqlite::Result<Vec<(i64, String)>> {
        let c = lock(&self.db);
        let mut st = c.prepare(
            "SELECT id, env FROM relay WHERE space = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = st.query_map(params![space, cursor, PAGE], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Take a stream slot for `who`, or `None` when it (or the server) is at its cap.
    fn acquire(self: &Arc<Self>, who: &str) -> Option<Slot> {
        let mut s = lock(&self.streams);
        if s.values().sum::<usize>() >= MAX_STREAMS
            || s.get(who).copied().unwrap_or(0) >= MAX_STREAMS_PER_TOKEN
        {
            return None;
        }
        *s.entry(who.to_string()).or_insert(0) += 1;
        Some(Slot {
            relay: Arc::clone(self),
            who: who.to_string(),
        })
    }

    /// Write the SSE response: a `hello` event carrying the starting cursor and the caller's
    /// principal, every envelope after the cursor, then new ones as they arrive. Every heartbeat
    /// re-checks `still_allowed` so a revoked token is cut off within 25 s. Returns when the
    /// client goes away (a write fails) or access ends.
    pub fn pump<W: Write>(
        &self,
        mut w: W,
        space: &str,
        after: Option<i64>,
        principal: &str,
        heartbeat: Duration,
        still_allowed: impl Fn() -> bool,
    ) -> std::io::Result<()> {
        let io = |e: rusqlite::Error| std::io::Error::other(e.to_string());
        w.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
              Connection: close\r\nX-Accel-Buffering: no\r\n\r\n",
        )?;
        let mut cursor = match after {
            Some(c) => c,
            None => self.head(space).map_err(io)?,
        };
        let hello = json!({"cursor": cursor, "principal": principal});
        write!(w, "event: hello\ndata: {hello}\n\n")?;
        w.flush()?;
        loop {
            let seen = *lock(&self.gen);
            let rows = self.after(space, cursor).map_err(io)?;
            if !rows.is_empty() {
                for (id, env) in rows {
                    write!(w, "id: {id}\ndata: {env}\n\n")?;
                    cursor = id;
                }
                w.flush()?;
                continue;
            }
            let g = lock(&self.gen);
            let (_g, waited) = self
                .bell
                .wait_timeout_while(g, heartbeat, |g| *g == seen)
                .unwrap_or_else(|e| e.into_inner());
            if waited.timed_out() {
                if !still_allowed() {
                    return Ok(());
                }
                w.write_all(b": hb\n\n")?;
                w.flush()?;
            }
        }
    }
}

/// Drop a space's envelopes older than [`RETAIN_SECS`] or beyond the newest `keep`.
fn prune(c: &Connection, space: &str, now: i64, keep: i64) -> rusqlite::Result<usize> {
    let floor: Option<i64> = c
        .query_row(
            "SELECT id FROM relay WHERE space = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2",
            params![space, keep],
            |r| r.get(0),
        )
        .optional()?;
    c.execute(
        "DELETE FROM relay WHERE space = ?1 AND (ts < ?2 OR id <= ?3)",
        params![space, now - RETAIN_SECS, floor.unwrap_or(0)],
    )
}

/// A held stream slot; released on drop.
pub struct Slot {
    relay: Arc<Relay>,
    who: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut s = lock(&self.relay.streams);
        if let Some(n) = s.get_mut(&self.who) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.remove(&self.who);
            }
        }
    }
}

/// `POST /v1/relay/send`: `{space, room, body, ...}`. Everything else the sender put in the
/// envelope (label, recipients, signature) is passed through untouched.
pub fn send(cfg: &Config, principal: &auth::Principal, body: &str) -> Reply {
    let mut env = match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return refuse(400, "envelope must be a JSON object"),
        Err(e) => return refuse(400, &format!("bad json: {e}")),
    };
    let space = env.get("space").and_then(Value::as_str).unwrap_or("");
    if !valid_name(space) {
        return refuse(400, "invalid space name");
    }
    let space = space.to_string();
    if !principal.may_use(&space) {
        return refuse(403, "this token has no access to that space");
    }
    let room_ok = env
        .get("room")
        .and_then(Value::as_str)
        .is_some_and(|r| !r.is_empty() && r.len() <= MAX_ROOM);
    let body_ok = env
        .get("body")
        .and_then(Value::as_str)
        .is_some_and(|b| !b.trim().is_empty());
    if !room_ok || !body_ok {
        return refuse(400, "envelope needs a room and a body");
    }
    // The sender is whoever holds the token, never what the body says.
    env.insert("from_principal".into(), json!(principal.name));
    match relay(&cfg.data_dir).and_then(|r| r.append(&space, env)) {
        Ok(id) => reply(200, json!({"ok": true, "id": id})),
        Err(e) => refuse(500, &format!("relay: {e}")),
    }
}

fn respond(request: tiny_http::Request, r: Reply) {
    let resp = tiny_http::Response::from_string(r.body).with_status_code(r.status);
    let resp = match tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
        Ok(h) => resp.with_header(h),
        Err(_) => resp,
    };
    let _ = request.respond(resp);
}

fn query_param<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    url.split_once('?')?
        .1
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

/// `GET /v1/relay/stream?space=…&after=…`. Authorizes on the calling worker, then hands the
/// connection to its own thread so a long-lived stream never occupies a request worker.
pub fn stream(cfg: &Config, request: tiny_http::Request) {
    if request.method().as_str() != "GET" {
        return respond(request, refuse(405, "use GET"));
    }
    let url = request.url().to_string();
    let header = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().to_string());
    let principal = match auth::authenticate(&cfg.data_dir, cfg.token.as_deref(), header.as_deref())
    {
        Ok(p) => p,
        Err((status, e)) => return respond(request, refuse(status, &e)),
    };
    if !cfg.allow(&principal.name) {
        return respond(
            request,
            refuse(429, "rate limit exceeded; retry in a minute"),
        );
    }
    let space = query_param(&url, "space").unwrap_or("").to_string();
    if !valid_name(&space) {
        return respond(request, refuse(400, "invalid space name"));
    }
    if !principal.may_use(&space) {
        return respond(
            request,
            refuse(403, "this token has no access to that space"),
        );
    }
    let after = match query_param(&url, "after").map(str::parse::<i64>) {
        None => None,
        Some(Ok(n)) if n >= 0 => Some(n),
        Some(_) => return respond(request, refuse(400, "after must be a cursor")),
    };
    let relay = match relay(&cfg.data_dir) {
        Ok(r) => r,
        Err(e) => return respond(request, refuse(500, &format!("relay: {e}"))),
    };
    let Some(slot) = relay.acquire(&principal.name) else {
        return respond(request, refuse(429, "too many open streams for this token"));
    };
    let (data_dir, admin) = (cfg.data_dir.clone(), cfg.token.clone());
    let spawned = std::thread::Builder::new()
        .name("relay-stream".into())
        .spawn(move || {
            let _slot = slot;
            let still = || {
                auth::authenticate(&data_dir, admin.as_deref(), header.as_deref())
                    .is_ok_and(|p| p.may_use(&space))
            };
            let w = request.into_writer();
            let _ = relay.pump(w, &space, after, &principal.name, HEARTBEAT, still);
        });
    // On spawn failure the closure (request + slot) is dropped: connection closed, slot freed.
    let _ = spawned;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpStream;

    /// A real tiny_http server on an ephemeral loopback port, served by the crate's own loop.
    fn server(cfg: Config) -> String {
        let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = srv.server_addr().to_ip().unwrap().to_string();
        std::thread::spawn(move || {
            while let Ok(r) = srv.recv() {
                crate::serve_one(&cfg, r);
            }
        });
        addr
    }

    fn get(addr: &str, path: &str, token: &str) -> BufReader<TcpStream> {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"
        )
        .unwrap();
        BufReader::new(s)
    }

    /// Next SSE `data:` line (skipping headers, ids, comments, blank lines).
    fn next_data(r: &mut BufReader<TcpStream>) -> Value {
        loop {
            let mut line = String::new();
            assert!(r.read_line(&mut line).unwrap() > 0, "stream closed");
            if let Some(d) = line.strip_prefix("data: ") {
                return serde_json::from_str(d.trim()).unwrap();
            }
        }
    }

    fn status(r: &mut BufReader<TcpStream>) -> String {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        line
    }

    #[test]
    fn send_stream_resume_auth_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_path_buf();
        let alice = auth::add_token(&d, "alice", &["team".into()]).unwrap();
        let bob = auth::add_token(&d, "bob", &["team".into()]).unwrap();
        let eve = auth::add_token(&d, "eve", &["other".into()]).unwrap();
        let cfg = Config::new(d.clone(), None);
        let post = |tok: &str, env: Value| {
            crate::handle(
                &cfg,
                "POST",
                "/v1/relay/send",
                Some(&format!("Bearer {tok}")),
                &env.to_string(),
            )
        };
        let env = |body: &str| json!({"space": "team", "room": "r_1", "body": body, "from_principal": "mallory"});

        // Auth: no token, foreign space, malformed envelope.
        assert_eq!(
            crate::handle(&cfg, "POST", "/v1/relay/send", None, "{}").status,
            401
        );
        assert_eq!(post(&eve, env("x")).status, 403);
        assert_eq!(post(&alice, json!({"space": "team"})).status, 400);

        let addr = server(Config::new(d.clone(), None));
        // Live stream from the head: hello first, then what is sent after it.
        let mut live = get(&addr, "/v1/relay/stream?space=team", &bob);
        assert!(status(&mut live).contains("200"));
        let hello = next_data(&mut live);
        assert_eq!(hello["principal"], "bob");
        assert_eq!(post(&alice, env("one")).status, 200);
        let r2 = post(&alice, env("two"));
        let id2 = serde_json::from_str::<Value>(&r2.body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let m1 = next_data(&mut live);
        assert_eq!(m1["body"], "one");
        assert_eq!(m1["from_principal"], "alice", "sender pinned to the token");
        assert_eq!(next_data(&mut live)["body"], "two");

        // Resume after the first id: only the second comes back.
        let first = m1["id"].as_i64().unwrap();
        let mut resumed = get(
            &addr,
            &format!("/v1/relay/stream?space=team&after={first}"),
            &bob,
        );
        next_data(&mut resumed); // hello
        let again = next_data(&mut resumed);
        assert_eq!(again["id"].as_i64(), Some(id2));

        // Auth on the stream: wrong space, no token.
        let mut denied = get(&addr, "/v1/relay/stream?space=team", &eve);
        assert!(status(&mut denied).contains("403"));
        let mut anon = get(&addr, "/v1/relay/stream?space=team", "nope");
        assert!(status(&mut anon).contains("401"));

        // Per-token stream cap (bob already holds two).
        let _more: Vec<_> = (0..MAX_STREAMS_PER_TOKEN - 2)
            .map(|_| {
                let mut s = get(&addr, "/v1/relay/stream?space=team", &bob);
                next_data(&mut s);
                s
            })
            .collect();
        let mut over = get(&addr, "/v1/relay/stream?space=team", &bob);
        assert!(status(&mut over).contains("429"));
    }

    #[test]
    fn heartbeat_and_revocation_end_a_stream() {
        let dir = tempfile::tempdir().unwrap();
        let r = Relay::open(dir.path()).unwrap();
        let mut out = Vec::new();
        let calls = std::cell::Cell::new(0);
        r.pump(
            &mut out,
            "team",
            None,
            "bob",
            Duration::from_millis(20),
            || {
                calls.set(calls.get() + 1);
                calls.get() < 3
            },
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches(": hb").count(), 2, "{text}");
    }

    #[test]
    fn retention_by_age_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let r = Relay::open(dir.path()).unwrap();
        let c = lock(&r.db);
        for ts in [0, 1_000_000, 1_000_000, 1_000_000, 1_000_000] {
            c.execute(
                "INSERT INTO relay (space, ts, env) VALUES ('team', ?1, '{}')",
                params![ts],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO relay (space, ts, env) VALUES ('other', 0, '{}')",
            [],
        )
        .unwrap();
        // Age: the ts=0 row is older than 7 days at t=1_000_000; count: keep the newest 3.
        assert_eq!(prune(&c, "team", 1_000_000, 3).unwrap(), 2);
        let left: Vec<i64> = c
            .prepare("SELECT id FROM relay WHERE space = 'team' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(left, vec![3, 4, 5]);
        let other: i64 = c
            .query_row("SELECT COUNT(*) FROM relay WHERE space='other'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(other, 1, "other spaces untouched");
    }
}
