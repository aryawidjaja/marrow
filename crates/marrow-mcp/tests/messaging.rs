//! End to end through the MCP `tools::call` path against a real marrowd server (in-process, on a
//! temp MARROW_HOME, wake log instead of vendors). Sessions are told apart the way real ones are:
//! by the Claude inbox socket env var and the agent pid. No vendor is ever contacted.
#![cfg(unix)]

use marrow_daemon::guard::Limits;
use marrow_daemon::protocol::Vendor;
use marrow_daemon::server::{self, Daemon};
use marrow_mcp::{messaging, tools};
use serde_json::json;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

fn sleeper() -> Child {
    Command::new("sleep").arg("60").spawn().unwrap()
}

/// Act as one agent session: its Claude socket (or none = hook-only) and its agent pid.
fn as_session(socket: Option<&str>, pid: u32) {
    match socket {
        Some(s) => std::env::set_var("CLAUDE_CODE_MESSAGING_SOCKET", s),
        None => std::env::remove_var("CLAUDE_CODE_MESSAGING_SOCKET"),
    }
    std::env::set_var("MARROW_AGENT_PID", pid.to_string());
}

fn call(root: &Path, name: &str, args: serde_json::Value) -> String {
    tools::call(root, name, &args).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn wakes(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default()
}

fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn two_sessions_talk_through_mcp() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    // Labels end in the project directory's name.
    let root = &proj.path().join("marrow");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let log = home.path().join("wakes.jsonl");
    std::env::set_var("MARROW_HOME", home.path());
    std::env::set_var("MARROW_HUB", home.path().join("no-hub"));
    // Never spawn a real daemon from this test.
    std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");
    std::env::remove_var("CLAUDE_CODE_MESSAGING_TOKEN");

    std::fs::create_dir_all(home.path().join("run")).unwrap();
    std::fs::create_dir_all(home.path().join("daemon")).unwrap();
    let listener = UnixListener::bind(home.path().join("run/marrowd.sock")).unwrap();
    let d = Daemon::open(
        &home.path().join("daemon/marrowd.db"),
        Limits::default(),
        Some(log.clone()),
    )
    .unwrap();
    d.start_workers();
    let (mut stop_tx, stop_rx) = UnixStream::pair().unwrap();
    let srv = std::thread::spawn(move || {
        let fd = stop_rx.as_raw_fd();
        server::serve(d, listener, fd, 600).unwrap();
        drop(stop_rx);
    });

    tools::remember_client(&json!({"name": "claude-code"}));
    let (pa, pb, pc) = (sleeper(), sleeper(), sleeper());

    // Lazy self-registration on first messaging call; presence shows who is who.
    as_session(Some("/tmp/marrow-test-a.sock"), pa.id());
    assert!(call(root, "mem_who", json!({})).contains("claude-marrow (claude-code, push, you)"));
    as_session(Some("/tmp/marrow-test-b.sock"), pb.id());
    let who = call(root, "mem_who", json!({}));
    assert!(who.contains("claude-marrow (claude-code, push)"), "{who}");
    assert!(
        who.contains("claude-marrow-2 (claude-code, push, you)"),
        "{who}"
    );
    as_session(None, pc.id());
    assert!(
        call(root, "mem_who", json!({})).contains("claude-marrow-3 (claude-code, next turn, you)")
    );

    // A asks B: pushed through B's socket (wake log stands in for the vendor).
    as_session(Some("/tmp/marrow-test-a.sock"), pa.id());
    let r = call(
        root,
        "mem_ask",
        json!({"to": ["claude-marrow-2"], "topic": "parser", "body": "can you review the parser change?"}),
    );
    assert!(r.starts_with("sent #"), "{r}");
    assert!(r.contains("claude-marrow-2 pushing"), "{r}");
    assert!(wait_for(3, || wakes(&log).len() == 1));
    assert!(wakes(&log)[0].contains("/tmp/marrow-test-b.sock"));
    let room = r
        .split_whitespace()
        .nth(3)
        .unwrap()
        .trim_end_matches(':')
        .to_string();
    assert!(room.starts_with("r_"), "{room}");

    // A asks the hook-only session C: stored, no push path.
    let r = call(
        root,
        "mem_ask",
        json!({"to": "claude-marrow-3", "body": "FYI the build is green", "expects_reply": false}),
    );
    assert!(
        r.contains("claude-marrow-3 not woken (no reply expected)"),
        "{r}"
    );
    let r = call(
        root,
        "mem_ask",
        json!({"to": ["claude-marrow-3"], "body": "please rebase on main?"}),
    );
    assert!(r.contains("claude-marrow-3 recorded (no push path)"), "{r}");

    // B's inbox: compact index, then ack empties it.
    as_session(Some("/tmp/marrow-test-b.sock"), pb.id());
    let inbox = call(root, "mem_inbox", json!({}));
    assert!(
        inbox.starts_with("1 unread for claude-marrow-2:"),
        "{inbox}"
    );
    assert!(
        inbox.contains(&format!(
            "{room} [parser] claude-marrow: can you review the parser change?"
        )),
        "{inbox}"
    );
    assert!(call(root, "mem_inbox", json!({"ack": true})).contains("acked through"));
    assert!(call(root, "mem_inbox", json!({})).starts_with("no unread messages"));

    // Ack loop terminates: content reply wakes A once, then "thanks"/"ok" wake nobody.
    let r = call(
        root,
        "mem_reply",
        json!({"room": room, "body": "Reviewed: one nit in lexer.rs line 40."}),
    );
    assert!(r.contains("claude-marrow pushing"), "{r}");
    assert!(wait_for(3, || wakes(&log).len() == 2));
    as_session(Some("/tmp/marrow-test-a.sock"), pa.id());
    let r = call(root, "mem_reply", json!({"room": room, "body": "Thanks!"}));
    assert!(r.contains("not woken (acknowledgement)"), "{r}");
    as_session(Some("/tmp/marrow-test-b.sock"), pb.id());
    let r = call(
        root,
        "mem_reply",
        json!({"room": room, "body": "ok, done", "close": true}),
    );
    assert!(!r.contains("pushing"), "{r}");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(wakes(&log).len(), 2, "acks must not wake anyone");

    // Room history and the room list.
    let hist = call(root, "mem_inbox", json!({"room": room}));
    assert!(hist.contains("claude-marrow (ack):\n> Thanks!"), "{hist}");
    // The read cursor is one per session, not per room: a room read says it acked nothing.
    let hist = call(root, "mem_inbox", json!({"room": room, "ack": true}));
    assert!(hist.contains("nothing acked"), "{hist}");
    let rooms = call(root, "mem_rooms", json!({}));
    assert!(rooms.contains(&format!("{room} [parser]")), "{rooms}");

    // Turn boundary for C: only its not-pushed messages, injected exactly once.
    as_session(None, pc.id());
    let project = messaging::project_key(root);
    let n = messaging::turn_notice(&project, Vendor::ClaudeCode, None).expect("notice");
    assert!(
        n.contains("FYI the build is green") && n.contains("please rebase on main?"),
        "{n}"
    );
    assert!(n.lines().count() <= 5);
    assert!(messaging::turn_notice(&project, Vendor::ClaudeCode, None).is_none());
    // B's messages were pushed, so nothing is injected for B.
    as_session(Some("/tmp/marrow-test-b.sock"), pb.id());
    assert!(messaging::turn_notice(&project, Vendor::ClaudeCode, None).is_none());

    // B names itself: same session, new label, and the name alone is enough.
    let who = call(
        root,
        "mem_who",
        json!({"name": "Headmaster", "model": "opus-5.5"}),
    );
    assert!(
        who.contains("claude-opus-5.5-headmaster-marrow (claude-code, push, you)"),
        "{who}"
    );
    assert!(!who.contains("claude-marrow-2 "), "{who}");
    let who = call(root, "mem_who", json!({"name": "reviewer"}));
    assert!(
        who.contains("claude-reviewer-marrow (claude-code, push, you)"),
        "{who}"
    );
    assert_eq!(who.lines().count(), 3, "{who}");

    // An agent that never acks still gets new mail at its turn boundary, however much handled
    // mail sits before it in the inbox.
    let fyi = |body: String| {
        as_session(Some("/tmp/marrow-test-a.sock"), pa.id());
        call(
            root,
            "mem_ask",
            json!({"to": ["claude-marrow-3"], "body": body, "expects_reply": false}),
        );
        as_session(None, pc.id());
    };
    for i in 0..200 {
        fyi(format!("build {i} is green"));
    }
    let n = messaging::turn_notice(&project, Vendor::ClaudeCode, None).expect("notice");
    assert!(n.contains("more in mem_inbox"), "{n}");
    fyi("the release branch is cut".into());
    let n = messaging::turn_notice(&project, Vendor::ClaudeCode, None).expect("new mail is shown");
    assert!(n.contains("the release branch is cut"), "{n}");

    // Daemon gone: the ledger channel takes over.
    stop_tx.write_all(b"x").unwrap();
    srv.join().unwrap();
    marrow_store::Store::init(root).unwrap();
    let r = call(
        root,
        "mem_ask",
        json!({"to": ["codex"], "topic": "fallback", "body": "still here"}),
    );
    assert!(r.contains("\"posted\":true"), "{r}");

    // A daemon that is there but breaks off mid-call is an error, not "no daemon": the ledger
    // must not hand out a receipt for a message no session reads, or show an empty inbox.
    let sock = home.path().join("run/marrowd.sock");
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    // Once set, the stand-in is a 1.0.2 daemon instead: this ack cursor, and no `Inbox.after`.
    let old_cursor = std::sync::Arc::new(std::sync::Mutex::new(None::<i64>));
    let cursor = old_cursor.clone();
    let me = marrow_daemon::protocol::SessionInfo {
        session: "s_01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        vendor: Vendor::ClaudeCode,
        label: "claude-marrow".into(),
        project: project.clone(),
        agent_pid: None,
        external_id: None,
        wake: marrow_daemon::protocol::WakeAddress::HookOnly,
        registered_at: 0,
        last_seen: 0,
    };
    let session = me.session.clone();
    std::thread::spawn(move || {
        use marrow_daemon::protocol::{DeliveryState, Message, MsgKind, Request, Response};
        use std::io::{BufRead, BufReader};
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&conn).read_line(&mut line);
            let mut cursor = cursor.lock().unwrap();
            let answer = match (serde_json::from_str(&line), *cursor) {
                (Ok(Request::Ping), _) => Response::Pong {
                    version: "test".into(),
                    protocol: 1,
                },
                (Ok(Request::Whoami { .. }), Some(_)) => Response::Session(me.clone()),
                // 200 pushed messages, then one that was only recorded.
                (Ok(Request::Inbox { .. }), Some(at)) => Response::Messages(
                    (at + 1..=201)
                        .take(200)
                        .map(|id| Message {
                            id,
                            room: "r_1".into(),
                            topic: None,
                            from_session: "s_other".into(),
                            from_label: "codex-marrow".into(),
                            from_vendor: Vendor::Codex,
                            body: format!("message {id}"),
                            in_reply_to: None,
                            expects_reply: false,
                            kind: MsgKind::Normal,
                            ts: 0,
                            delivery: Some(if id == 201 {
                                DeliveryState::Recorded
                            } else {
                                DeliveryState::Pushed
                            }),
                            in_flight: false,
                        })
                        .collect(),
                ),
                (Ok(Request::Ack { until, .. }), Some(_)) => {
                    *cursor = Some(until);
                    Response::Ok
                }
                _ => continue,
            };
            let _ = writeln!(conn, "{}", serde_json::to_string(&answer).unwrap());
        }
    });
    marrow_daemon::client::ensure_running().expect("the stand-in answers pings");
    for (tool, args) in [
        ("mem_ask", json!({"to": ["codex"], "body": "lost?"})),
        ("mem_inbox", json!({})),
    ] {
        let e = tools::call(root, tool, &args).expect_err(tool);
        assert!(e.contains("marrowd"), "{e}");
    }

    // Binaries upgraded, daemon not restarted: it ignores `after` and reads from the ack cursor.
    // A full window of mail this hook has already passed must not hide what comes after it.
    *old_cursor.lock().unwrap() = Some(0);
    std::fs::write(home.path().join("run/shown").join(&session), "200").unwrap();
    let n = messaging::turn_notice(&project, Vendor::ClaudeCode, None)
        .expect("mail behind a full window of an old daemon is shown");
    assert!(n.contains("message 201"), "{n}");

    for mut c in [pa, pb, pc] {
        let _ = c.kill();
        let _ = c.wait();
    }
}
