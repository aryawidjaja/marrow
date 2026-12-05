//! End to end: spawn the real `marrowd` on a temp MARROW_HOME with the wake-log test hook, drive it
//! through the client like hooks/MCP will. No vendor is ever contacted.
#![cfg(unix)]

use marrow_daemon::client;
use marrow_daemon::protocol::*;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_marrowd");

fn wait_until(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn call(req: Request) -> Response {
    client::request(&req).expect("daemon reachable")
}

fn register(pid: u32, ext: &str) -> SessionInfo {
    match call(Request::Register {
        vendor: Vendor::ClaudeCode,
        project: "/proj".into(),
        label: None,
        agent_pid: Some(pid),
        external_id: Some(ext.into()),
        wake: WakeAddress::ClaudeSocket {
            path: format!("/tmp/fake-{ext}.sock"),
            token: None,
        },
    }) {
        Response::Session(s) => s,
        r => panic!("{r:?}"),
    }
}

fn send(from: &str, to: &[&str], room: Option<&str>, body: &str) -> SendReceipt {
    let req = Request::Send(SendRequest {
        from: from.into(),
        project: "/proj".into(),
        to: to.iter().map(|s| s.to_string()).collect(),
        room: room.map(Into::into),
        topic: None,
        body: body.into(),
        in_reply_to: None,
        expects_reply: true,
        priority: Priority::Now,
        close: false,
    });
    match call(req) {
        Response::Sent(r) => r,
        r => panic!("{r:?}"),
    }
}

fn wake_lines(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn sleeper() -> Child {
    Command::new("sleep").arg("60").spawn().unwrap()
}

#[test]
fn spawned_daemon_end_to_end() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("wakes.jsonl");
    std::env::set_var("MARROW_HOME", home.path());
    std::env::set_var("MARROWD_BIN", BIN);
    std::env::set_var("MARROWD_WAKE_LOG", &log);

    // Auto-spawn, private socket and dirs.
    client::ensure_running().expect("spawn");
    client::ensure_running().expect("idempotent");
    let sock = home.path().join("run/marrowd.sock");
    assert_eq!(
        std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(home.path().join("daemon"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(matches!(
        call(Request::Ping),
        Response::Pong {
            protocol: PROTOCOL_VERSION,
            ..
        }
    ));

    // A second instance on the same home refuses to run.
    let second = Command::new(BIN)
        .env("MARROW_HOME", home.path())
        .output()
        .unwrap();
    assert!(second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));

    // Three live agent sessions (sleep processes stand in for agent pids).
    let mut agents: Vec<Child> = (0..3).map(|_| sleeper()).collect();
    let s: Vec<SessionInfo> = agents
        .iter()
        .enumerate()
        .map(|(i, c)| register(c.id(), &format!("e{i}")))
        .collect();
    assert_eq!(s[2].label, "claude-proj-3");
    let who = call(Request::Whoami {
        wake_path: None,
        external_id: None,
        ancestor_pids: vec![1, s[1].agent_pid.unwrap()],
    });
    assert!(matches!(who, Response::Session(w) if w.session == s[1].session));

    // Fan-out to all: two wakes, delivered by the worker pool.
    let r = send(
        &s[0].session,
        &["all"],
        None,
        "Kickoff: who takes the storage layer",
    );
    assert_eq!(r.deliveries.len(), 2);
    assert!(
        wait_until(3, || wake_lines(&log) == 2),
        "wakes: {}",
        wake_lines(&log)
    );
    let room = r.room.clone();

    // Ack loop ends: closure replies are stored, wake nobody.
    for (i, body) in ["me too", "I'm done", "yes, we're done 👍"]
        .iter()
        .enumerate()
    {
        let r = send(&s[(i + 1) % 3].session, &[], Some(&room), body);
        assert!(
            r.deliveries
                .iter()
                .all(|d| d.state == DeliveryState::Suppressed),
            "{r:?}"
        );
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(wake_lines(&log), 2);

    // Budget: fresh content keeps waking until 12 agent turns, then the room pauses.
    let mut turns = 1;
    loop {
        let r = send(
            &s[turns % 3].session,
            &[],
            Some(&room),
            &format!("progress note {turns}: module {turns} finished"),
        );
        if r.deliveries
            .iter()
            .all(|d| d.state == DeliveryState::Suppressed)
        {
            break;
        }
        turns += 1;
        assert!(turns < 40);
    }
    assert_eq!(turns, 12);
    let rooms = match call(Request::Rooms {
        session: Some(s[0].session.clone()),
        project: "/proj".into(),
        limit: None,
    }) {
        Response::Rooms(v) => v,
        r => panic!("{r:?}"),
    };
    let summary = rooms.iter().find(|x| x.room == room).unwrap();
    assert!(summary.paused && summary.participants.len() == 3 && summary.unread > 0);
    assert_eq!(call(Request::Resume { room: room.clone() }), Response::Ok);
    let r = send(
        &s[1].session,
        &[],
        Some(&room),
        "after resume: rebasing onto main now",
    );
    assert!(
        r.deliveries
            .iter()
            .all(|d| d.note.as_deref() == Some("waking")),
        "{r:?}"
    );

    // Inbox + per-session cursor.
    let unread = |sess: &str| match call(Request::Inbox {
        session: sess.into(),
        room: None,
        limit: Some(200),
        after: None,
    }) {
        Response::Messages(m) => m,
        r => panic!("{r:?}"),
    };
    let mine = unread(&s[2].session);
    assert!(!mine.is_empty());
    call(Request::Ack {
        session: s[2].session.clone(),
        until: mine.last().unwrap().id,
    });
    assert!(unread(&s[2].session).is_empty());
    assert!(!unread(&s[0].session).is_empty());

    // A dead agent pid is never woken and drops out of presence.
    agents[2].kill().unwrap();
    agents[2].wait().unwrap();
    let r = send(
        &s[0].session,
        &[&s[2].session],
        None,
        "are you still there, storage owner",
    );
    assert_eq!(r.deliveries[0].note.as_deref(), Some("session ended"));
    assert!(
        matches!(call(Request::Presence { project: "/proj".into() }), Response::Sessions(v) if v.len() == 2)
    );

    // SIGTERM: clean exit, socket removed.
    let pid = match call(Request::Stats) {
        Response::Stats(v) => v["pid"].as_i64().unwrap() as i32,
        r => panic!("{r:?}"),
    };
    // SAFETY: signalling the daemon this test spawned.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    assert!(
        wait_until(3, || !sock.exists()),
        "socket not removed after SIGTERM"
    );
    assert!(client::request(&Request::Ping).is_err());
    for mut a in agents {
        let _ = a.kill();
        let _ = a.wait();
    }
}

#[test]
fn idle_daemon_exits_by_itself() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(BIN)
        .env("MARROW_HOME", home.path())
        .env("MARROWD_IDLE_SECS", "1")
        .spawn()
        .unwrap();
    let exited = wait_until(6, || matches!(child.try_wait(), Ok(Some(_))));
    if !exited {
        let _ = child.kill();
    }
    let _ = child.wait();
    assert!(exited, "daemon did not exit when idle");
    assert!(!home.path().join("run/marrowd.sock").exists());
}
