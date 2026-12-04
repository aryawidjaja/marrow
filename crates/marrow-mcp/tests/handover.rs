//! `mem_ask_owner` live (the owner's session is woken through a real marrowd on a temp
//! MARROW_HOME, wake log instead of vendors) and offline (cited, only what the owner published),
//! the not-found answer, and the handover brief's permissions, citations and determinism.
#![cfg(unix)]

use marrow_daemon::guard::Limits;
use marrow_daemon::server::{self, Daemon};
use marrow_mcp::{team, tools};
use marrow_store::{Store, Viewer};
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

fn as_session(socket: &str, pid: u32) {
    std::env::set_var("CLAUDE_CODE_MESSAGING_SOCKET", socket);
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

/// Write as `who`; with `share`, the owner's human approves it for the team.
fn write_as(root: &Path, who: &str, topic: &str, body: &str, share: bool) -> String {
    let out = team::call_as(
        root,
        "mem_write",
        &json!({"kind": "fact", "topic": topic, "area": "ops", "body": body}),
        Viewer::member(who),
    )
    .unwrap();
    let id = out.lines().next().unwrap().to_string();
    if share {
        Store::open(root)
            .unwrap()
            .approve_share(&id, false)
            .unwrap();
    }
    id
}

#[test]
fn ask_the_owner_live_then_offline_and_brief_the_successor() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(proj.path().join(".git")).unwrap();
    let log = home.path().join("wakes.jsonl");
    std::env::set_var("MARROW_HOME", home.path());
    std::env::set_var("MARROW_HUB", home.path().join("no-hub"));
    std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");
    std::env::remove_var("CLAUDE_CODE_MESSAGING_TOKEN");
    let root = proj.path();
    Store::init(root).unwrap();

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
    let me = marrow_store::identity::Identity::load_or_create()
        .unwrap()
        .principal();
    let (pa, pb) = (sleeper(), sleeper());
    as_session("/tmp/marrow-handover-b.sock", pb.id());
    assert!(call(root, "mem_who", json!({})).contains("you"));

    // Live: the owner (this machine's principal) has another session, so it is woken in a room.
    as_session("/tmp/marrow-handover-a.sock", pa.id());
    let r = call(
        root,
        "mem_ask_owner",
        json!({"owner": me, "question": "Why did we pick SQLite?"}),
    );
    assert!(r.starts_with("sent #") && r.contains("is live"), "{r}");
    assert!(wait_for(3, || wakes(&log).len() == 1));
    let wake = &wakes(&log)[0];
    assert!(wake.contains("/tmp/marrow-handover-b.sock"), "{wake}");
    assert!(wake.contains("ask: Why did we pick SQLite?"), "{wake}");
    as_session("/tmp/marrow-handover-b.sock", pb.id());
    let inbox = call(root, "mem_inbox", json!({}));
    assert!(inbox.contains("[ask: Why did we pick SQLite?]"), "{inbox}");

    // Offline: alice has no live session; only what she published answers, cited.
    let published = write_as(
        root,
        "alice",
        "deploys",
        "Deploys run on Fridays after the freeze.",
        true,
    );
    let private = write_as(
        root,
        "alice",
        "vault",
        "ZEBRAFISH deploys rotate from the vault host.",
        false,
    );
    as_session("/tmp/marrow-handover-a.sock", pa.id());
    let r = call(
        root,
        "mem_ask_owner",
        json!({"owner": "alice", "question": "When do deploys run?"}),
    );
    assert!(r.starts_with("alice is not live"), "{r}");
    assert!(
        r.contains(&format!("{published} deploys")) && r.contains("active"),
        "{r}"
    );
    assert!(!r.contains(&private) && !r.contains("ZEBRAFISH"), "{r}");
    assert_eq!(
        wakes(&log).len(),
        1,
        "nobody is woken for an offline answer"
    );
    let r = call(
        root,
        "mem_ask_owner",
        json!({"owner": "alice", "question": "kubernetes autoscaling"}),
    );
    assert_eq!(r, "not found — alice has published nothing on this");
    let r = call(
        root,
        "mem_ask_owner",
        json!({"owner": "alice", "question": "ZEBRAFISH vault"}),
    );
    assert_eq!(r, "not found — alice has published nothing on this");
    // The offline answer is a cross-person read alice can see.
    let audit =
        team::call_as(root, "mem_audit_reads", &json!({}), Viewer::member("alice")).unwrap();
    assert!(
        audit.contains(&format!("{me} read {published}")) && audit.contains("via mem_ask_owner"),
        "{audit}"
    );

    // The brief for bob: cited, deterministic, and never alice's private memory.
    let brief = call(root, "mem_handover", json!({"to": "bob"}));
    assert_eq!(brief, call(root, "mem_handover", json!({"to": "bob"})));
    assert!(brief.contains(&published), "{brief}");
    assert!(
        !brief.contains(&private) && !brief.contains("ZEBRAFISH"),
        "{brief}"
    );
    assert!(
        brief.contains("ask: Why did we pick SQLite?"),
        "open thread: {brief}"
    );
    for line in brief.lines().filter(|l| l.starts_with("- ")) {
        assert!(line.contains('[') || line == "- none", "uncited: {line}");
    }

    stop_tx.write_all(b"x").unwrap();
    srv.join().unwrap();
    for mut c in [pa, pb] {
        let _ = c.kill();
        let _ = c.wait();
    }
}
