//! The Channel API against a real `marrowd` (run in-process on a temp `MARROW_HOME`): fallback,
//! rooms, presence, human posts, the loop-guard pause and resume, and the SSE stream over HTTP.
//! One test function: the daemon's location is process-wide environment.
#![cfg(unix)]

use marrow_daemon::protocol::{Request, Response as Reply, SendRequest, Vendor, WakeAddress};
use marrow_daemon::{client, guard::Limits, paths, server};
use marrow_web::{route, ChannelWatch, MAX_STREAMS};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::Duration;

fn get(root: &Path, target: &str) -> Value {
    serde_json::from_str(&route(Some(root), "GET", target, "").body).unwrap()
}

fn post(root: &Path, target: &str, body: Value) -> (u16, Value) {
    let r = route(Some(root), "POST", target, &body.to_string());
    (r.status, serde_json::from_str(&r.body).unwrap())
}

fn register(project: &str, ext: &str) -> String {
    match client::request(&Request::Register {
        vendor: Vendor::ClaudeCode,
        project: project.into(),
        label: None,
        agent_pid: None,
        external_id: Some(ext.into()),
        wake: WakeAddress::ClaudeSocket {
            path: format!("/nonexistent/fake-{ext}.sock"),
            token: None,
        },
    })
    .unwrap()
    {
        Reply::Session(s) => s.session,
        r => panic!("{r:?}"),
    }
}

fn agent_says(project: &str, from: &str, room: &str, body: &str) {
    let r = client::request(&Request::Send(SendRequest {
        from: from.into(),
        project: project.into(),
        to: vec![],
        room: Some(room.into()),
        topic: None,
        body: body.into(),
        in_reply_to: None,
        expects_reply: true,
        priority: Default::default(),
        close: false,
    }))
    .unwrap();
    assert!(matches!(r, Reply::Sent(_)), "{r:?}");
}

/// Open the SSE stream with a raw request; returns the status line and the open connection.
fn open_stream(port: u16, host: &str) -> (String, BufReader<TcpStream>) {
    let token = std::fs::read_to_string(marrow_web::token_path()).unwrap_or_default();
    open_stream_with(port, host, &token)
}

fn open_stream_with(port: u16, host: &str, token: &str) -> (String, BufReader<TcpStream>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "GET /api/channel/stream HTTP/1.1\r\nHost: {host}\r\nX-Marrow-Token: {token}\r\n\r\n"
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let mut status = String::new();
    r.read_line(&mut status).unwrap();
    (status, r)
}

#[test]
fn channel_is_served_from_the_daemon() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    // Labels end in the project directory's name.
    let root = &proj.path().join("marrow");
    std::fs::create_dir_all(root).unwrap();
    std::env::set_var("MARROW_HOME", home.path());
    std::env::set_var("MARROW_HUB", home.path().join("hub"));
    std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");

    // No daemon and none can start: the old ledger channel, read-only, with a notice.
    let v = get(root, "/api/channel");
    assert_eq!(v["daemon"], false);
    assert!(v["notice"].as_str().is_some_and(|n| !n.is_empty()), "{v}");
    let (status, v) = post(
        root,
        "/api/channel/send",
        json!({ "topic": "t", "body": "hi" }),
    );
    assert_eq!(status, 500, "the fallback takes no posts: {v}");

    // A real daemon, in-process. Nothing is ever pushed: no wake workers are started.
    paths::ensure_private_dir(&paths::run_dir()).unwrap();
    paths::ensure_private_dir(&paths::daemon_dir()).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(paths::socket_path()).unwrap();
    let limits = Limits {
        max_agent_turns: 2,
        ..Limits::default()
    };
    let daemon = server::Daemon::open(&paths::db_path(), limits, None).unwrap();
    let (stop, _keep) = std::os::unix::net::UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        let _ = server::serve(daemon, listener, stop.as_raw_fd(), 600);
    });

    let project = root.canonicalize().unwrap().display().to_string();
    let a = register(&project, "a");
    let b = register(&project, "b");

    // Empty project: daemon-backed, presence already visible.
    let v = get(root, "/api/channel");
    assert_eq!(v["daemon"], true, "{v}");
    assert_eq!(v["rooms"], json!([]));
    let labels: Vec<&str> = v["presence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["claude-marrow", "claude-marrow-2"]);
    assert_eq!(v["presence"][0]["vendor"], "claude-code");

    // What a stream would have seen so far.
    let mut watch = ChannelWatch::default();
    watch.poll(root);
    assert!(watch.poll(root).is_empty(), "nothing changed yet");

    // Validation at the boundary.
    assert_eq!(
        post(root, "/api/channel/send", json!({ "topic": "t" })).0,
        500
    );
    assert_eq!(
        post(root, "/api/channel/send", json!({ "body": "x" })).0,
        500
    );
    assert_eq!(post(root, "/api/channel/resume", json!({})).0, 500);

    // A person starts a room: addressed to everyone, with a delivery per agent.
    let (status, sent) = post(
        root,
        "/api/channel/send",
        json!({ "topic": "deploy", "body": "Who owns the deploy?" }),
    );
    assert_eq!(status, 200, "{sent}");
    let room = sent["thread"].as_str().unwrap().to_string();
    assert_eq!(sent["deliveries"].as_array().unwrap().len(), 2, "{sent}");
    assert!(sent["deliveries"][0]["state"].is_string());

    // ...then addresses one agent by label.
    let (_, one) = post(
        root,
        "/api/channel/send",
        json!({ "thread": room, "to": ["claude-marrow-2"], "body": "claude-marrow-2, can you take it?" }),
    );
    assert_eq!(one["deliveries"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(one["deliveries"][0]["label"], "claude-marrow-2");
    let (status, bad) = post(
        root,
        "/api/channel/send",
        json!({ "thread": room, "to": "nobody", "body": "hello?" }),
    );
    assert_eq!(status, 500, "{bad}");

    let v = get(root, "/api/channel");
    assert_eq!(v["rooms"][0]["thread"], room.as_str());
    assert_eq!(v["rooms"][0]["topic"], "deploy");
    assert_eq!(v["rooms"][0]["message_count"], 2);
    assert_eq!(v["rooms"][0]["paused"], false);
    let t = get(root, &format!("/api/channel?thread={room}"));
    assert_eq!(t["messages"][0]["from"], "human");
    assert_eq!(t["messages"][0]["vendor"], "human");
    assert_eq!(
        t["messages"][1]["body"],
        "claude-marrow-2, can you take it?"
    );

    // The stream's view: exactly that room changed.
    assert_eq!(watch.poll(root), [json!({ "room": room })]);

    // Agents go back and forth past the budget: the guard pauses the room.
    for i in 0..4 {
        let from = if i % 2 == 0 { &a } else { &b };
        agent_says(&project, from, &room, &format!("Can you check step {i}?"));
    }
    let v = get(root, "/api/channel");
    assert_eq!(v["rooms"][0]["paused"], true, "{v}");
    assert_eq!(watch.poll(root), [json!({ "room": room })]);

    // Only a person resumes it.
    let (status, r) = post(root, "/api/channel/resume", json!({ "thread": room }));
    assert_eq!(status, 200, "{r}");
    assert_eq!(get(root, "/api/channel")["rooms"][0]["paused"], false);
    assert_eq!(
        post(root, "/api/channel/resume", json!({ "thread": "nope" })).0,
        500
    );

    // A session arriving is a presence change.
    watch.poll(root);
    register(&project, "c");
    assert_eq!(watch.poll(root), [json!({ "presence": true })]);

    // The same over HTTP: an SSE stream that reports the room and its latest message id.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let served = root.to_path_buf();
    std::thread::spawn(move || marrow_web::serve(Some(served), &format!("127.0.0.1:{port}")));
    let host = format!("127.0.0.1:{port}");
    let mut first = None;
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            first = Some(open_stream(port, &host));
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (status, mut events) = first.expect("dashboard came up");
    assert!(status.contains("200"), "{status}");
    assert!(
        open_stream(port, "attacker.example").0.contains("403"),
        "the Host check covers the stream"
    );
    assert!(
        open_stream_with(port, &host, "wrong").0.contains("401"),
        "the stream needs this launch's token"
    );

    // Wait for the stream's opening frame, so the post below lands after its baseline.
    let mut line = String::new();
    while !line.starts_with("retry:") {
        line.clear();
        assert_ne!(events.read_line(&mut line).unwrap(), 0, "stream closed");
    }
    std::thread::sleep(Duration::from_millis(300));
    let (_, sent) = post(
        root,
        "/api/channel/send",
        json!({ "thread": room, "body": "Carry on, one at a time." }),
    );
    let mut heartbeat = false;
    let event: Value = loop {
        line.clear();
        assert_ne!(events.read_line(&mut line).unwrap(), 0, "stream closed");
        heartbeat |= line.starts_with(": hb");
        if let Some(data) = line.strip_prefix("data: ") {
            break serde_json::from_str(data).unwrap();
        }
    };
    assert!(heartbeat, "a heartbeat precedes every frame");
    assert_eq!(event, json!({ "room": room, "msg": sent["msg_id"] }));

    // Streams are bounded: with MAX_STREAMS open, the next is refused.
    let held: Vec<_> = (1..MAX_STREAMS).map(|_| open_stream(port, &host)).collect();
    assert!(held.iter().all(|(status, _)| status.contains("200")));
    let (status, mut refused) = open_stream(port, &host);
    assert!(status.contains("503"), "{status}");
    let mut rest = String::new();
    let _ = refused.read_to_string(&mut rest);
}
