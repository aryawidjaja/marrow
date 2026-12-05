//! The Channel view's live half: rooms, messages, presence and human actions served from
//! `marrowd`, plus the Server-Sent Events stream that tells an open dashboard what changed.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use marrow_daemon::client;
use marrow_daemon::protocol::{Request, Response as Reply, SendRequest};
use serde_json::{json, Value};

use crate::{error, json_ok, Response};

/// Rooms listed (and watched) per project.
const ROOMS: u32 = 50;
/// Messages shown when a room is opened: the daemon's page cap.
const MESSAGES: u32 = 200;
/// tiny_http gives every request a thread, and a stream holds its thread for as long as the tab
/// stays open, so streams are capped. A fifth tab still works; it just does not update live.
pub const MAX_STREAMS: usize = 4;
/// How often an open stream asks the daemon whether anything changed.
const POLL: Duration = Duration::from_secs(2);

static STREAMS: AtomicUsize = AtomicUsize::new(0);

/// The daemon keys rooms and presence by the canonical project root.
fn project_key(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .display()
        .to_string()
}

/// One daemon call, starting `marrowd` if nothing answers. `Err` means "no daemon here".
fn call(req: &Request) -> Result<Reply, String> {
    client::request(req).or_else(|_| {
        client::ensure_running()?;
        client::request(req)
    })
}

/// Serde's own spelling of a protocol enum (`claude-code`, `pushed`, ...).
fn name<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn unexpected(reply: Reply) -> Response {
    match reply {
        Reply::Error { message } => error(&message),
        other => error(&format!("unexpected daemon reply: {other:?}")),
    }
}

/// `GET /api/channel`: the project's rooms and who is online, or with `thread` one room's
/// messages. `Err` carries why the daemon is unavailable, so the caller can fall back.
pub(crate) fn get(root: &Path, query: &HashMap<String, String>) -> Result<Response, String> {
    let project = project_key(root);
    if let Some(room) = query.get("thread").filter(|s| !s.is_empty()) {
        let reply = call(&Request::Inbox {
            session: "human".into(),
            room: Some(room.clone()),
            limit: Some(MESSAGES),
            after: None,
        })?;
        let Reply::Messages(messages) = reply else {
            return Ok(unexpected(reply));
        };
        let items: Vec<Value> = messages
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "from": m.from_label,
                    "vendor": name(&m.from_vendor),
                    "body": m.body,
                    "kind": name(&m.kind),
                    "in_reply_to": m.in_reply_to,
                    "expects_reply": m.expects_reply,
                    "ts": m.ts * 1000,
                })
            })
            .collect();
        return Ok(json_ok(json!({
            "daemon": true,
            "thread": room,
            "topic": messages.iter().find_map(|m| m.topic.clone()),
            "messages": items,
        })));
    }

    let reply = call(&Request::Rooms {
        session: None,
        project: project.clone(),
        limit: Some(ROOMS),
    })?;
    let Reply::Rooms(rooms) = reply else {
        return Ok(unexpected(reply));
    };
    let reply = call(&Request::Presence { project })?;
    let Reply::Sessions(sessions) = reply else {
        return Ok(unexpected(reply));
    };
    let rooms: Vec<Value> = rooms
        .iter()
        .map(|r| {
            json!({
                "thread": r.room,
                "topic": r.topic,
                "participants": r.participants,
                "message_count": r.messages,
                "last": r.last,
                "paused": r.paused,
                "closed": r.closed,
            })
        })
        .collect();
    let presence: Vec<Value> = sessions
        .iter()
        .map(|s| {
            json!({
                "session": s.session,
                "label": s.label,
                "vendor": name(&s.vendor),
                "last_seen": s.last_seen * 1000,
            })
        })
        .collect();
    Ok(json_ok(json!({
        "daemon": true,
        "rooms": rooms,
        "presence": presence,
        // The budget the loop guard pauses a room at, for the banner. A daemon started with a
        // test override may differ; the pause notice in the room carries the exact number.
        "max_agent_turns": marrow_daemon::guard::MAX_AGENT_TURNS,
    })))
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `POST /api/channel/send`: a person speaks. `thread` continues a room, `topic` starts (or
/// reuses) one; `to` addresses labels, session ids or `all`. The daemon treats `from = "human"`
/// as the loop guard's reset.
pub(crate) fn send(root: &Path, v: &Value) -> Response {
    let Some(body) = text(v, "body") else {
        return error("a message needs a body");
    };
    let (room, topic) = (text(v, "thread"), text(v, "topic"));
    if room.is_none() && topic.is_none() {
        return error("a new room needs a topic");
    }
    let mut to: Vec<String> = match v.get("to") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(many)) => many
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    to.retain(|t| !t.trim().is_empty());
    if room.is_none() && to.is_empty() {
        // A new room with nobody in it would reach no one.
        to.push("all".into());
    }
    let req = Request::Send(SendRequest {
        from: "human".into(),
        project: project_key(root),
        to,
        room: room.map(str::to_string),
        topic: topic.map(str::to_string),
        body: body.to_string(),
        in_reply_to: v.get("in_reply_to").and_then(Value::as_i64),
        expects_reply: true,
        priority: Default::default(),
        close: false,
    });
    match call(&req) {
        Ok(Reply::Sent(receipt)) => json_ok(json!({
            "ok": true,
            "msg_id": receipt.msg_id,
            "thread": receipt.room,
            "deliveries": receipt.deliveries.iter().map(|d| json!({
                "session": d.session,
                "label": d.label,
                "state": name(&d.state),
                "note": d.note,
            })).collect::<Vec<_>>(),
        })),
        Ok(other) => unexpected(other),
        Err(e) => error(&e),
    }
}

/// `POST /api/channel/resume`: un-pause a room the loop guard halted. Only this endpoint (a
/// person at the dashboard) and the CLI do this; agents have no such tool.
pub(crate) fn resume(v: &Value) -> Response {
    let Some(room) = text(v, "thread") else {
        return error("resume needs a thread");
    };
    match call(&Request::Resume { room: room.into() }) {
        Ok(Reply::Ok) => json_ok(json!({ "ok": true, "thread": room })),
        Ok(other) => unexpected(other),
        Err(e) => error(&e),
    }
}

/// What one stream last saw, so each poll reports only the difference.
#[derive(Default)]
pub struct ChannelWatch {
    rooms: HashMap<String, (u64, bool, bool)>,
    presence: Vec<String>,
}

impl ChannelWatch {
    /// Ask the daemon (two small requests, never spawning it) and return one notification per
    /// room whose message count or paused/closed state moved (`{"room": id}`), plus
    /// `{"presence": true}` when the set of live sessions changed. A daemon that does not answer
    /// yields nothing; the next poll tries again.
    pub fn poll(&mut self, root: &Path) -> Vec<Value> {
        let project = project_key(root);
        let mut out = Vec::new();
        if let Ok(Reply::Rooms(rooms)) = client::request(&Request::Rooms {
            session: None,
            project: project.clone(),
            limit: Some(ROOMS),
        }) {
            for r in rooms {
                let sig = (r.messages, r.paused, r.closed);
                if self.rooms.insert(r.room.clone(), sig) != Some(sig) {
                    out.push(json!({ "room": r.room }));
                }
            }
        }
        if let Ok(Reply::Sessions(sessions)) = client::request(&Request::Presence { project }) {
            let now: Vec<String> = sessions.into_iter().map(|s| s.session).collect();
            if now != self.presence {
                self.presence = now;
                out.push(json!({ "presence": true }));
            }
        }
        out
    }
}

/// The newest message id in a room, asked only for rooms that changed.
fn latest(room: &str) -> Option<i64> {
    match client::request(&Request::Inbox {
        session: "human".into(),
        room: Some(room.into()),
        limit: Some(1),
        after: None,
    }) {
        Ok(Reply::Messages(m)) => m.last().map(|m| m.id),
        _ => None,
    }
}

struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        STREAMS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn refuse(request: tiny_http::Request, status: u16, why: &str) {
    let _ = request.respond(tiny_http::Response::from_string(why).with_status_code(status));
}

/// `GET /api/channel/stream`: Server-Sent Events, one `data: {"room", "msg"}` per changed room
/// (`msg` is its latest message id). The polling lives in the connection's own thread, so with no
/// dashboard open nothing runs at all. Every tick writes a heartbeat comment; a closed tab makes
/// that write fail, which ends the thread and frees its slot.
// ponytail: each stream polls for itself (at most MAX_STREAMS x 2 requests per 2 s). Share one
// poller, or have marrowd push, if the cap ever needs to grow.
pub(crate) fn stream(request: tiny_http::Request, root: Option<&Path>) {
    let Some(root) = root else {
        return refuse(request, 404, "no project");
    };
    if STREAMS.fetch_add(1, Ordering::SeqCst) >= MAX_STREAMS {
        STREAMS.fetch_sub(1, Ordering::SeqCst);
        return refuse(request, 503, "too many live channel streams");
    }
    let _slot = Slot;
    let mut w = request.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
                Connection: close\r\n\r\nretry: 5000\n\n";
    if w.write_all(head.as_bytes())
        .and_then(|_| w.flush())
        .is_err()
    {
        return;
    }
    let mut watch = ChannelWatch::default();
    // Baseline: the page has just fetched this state itself.
    watch.poll(root);
    loop {
        std::thread::sleep(POLL);
        let mut frame = String::from(": hb\n\n");
        for mut change in watch.poll(root) {
            if let Some(id) = change.get("room").and_then(Value::as_str).and_then(latest) {
                change["msg"] = json!(id);
            }
            frame.push_str(&format!("data: {change}\n\n"));
        }
        if w.write_all(frame.as_bytes())
            .and_then(|_| w.flush())
            .is_err()
        {
            return;
        }
    }
}
