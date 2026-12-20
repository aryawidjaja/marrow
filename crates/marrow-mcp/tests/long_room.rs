//! A long room between two agents, through the MCP tools against a real marrowd: no turn budget or
//! depth cap stops it, and reading it back is compact but loses nothing (every message is reachable
//! by paging back, and opens in full by id).
#![cfg(unix)]

use marrow_daemon::guard::Limits;
use marrow_daemon::server::{self, Daemon};
use marrow_mcp::tools;
use serde_json::json;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;

fn call(root: &Path, name: &str, args: serde_json::Value) -> String {
    tools::call(root, name, &args).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn a_long_room_never_stops_and_reads_back_whole() {
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let root = &proj.path().join("marrow");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::env::set_var("MARROW_HOME", home.path());
    std::env::set_var("MARROW_HUB", home.path().join("no-hub"));
    std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");
    std::env::remove_var("CLAUDE_CODE_MESSAGING_SOCKET");
    std::fs::create_dir_all(home.path().join("run")).unwrap();
    std::fs::create_dir_all(home.path().join("daemon")).unwrap();
    let listener = UnixListener::bind(home.path().join("run/marrowd.sock")).unwrap();
    let d = Daemon::open(
        &home.path().join("daemon/marrowd.db"),
        Limits::default(),
        Some(home.path().join("wakes.jsonl")),
    )
    .unwrap();
    let (mut stop_tx, stop_rx) = UnixStream::pair().unwrap();
    let srv = std::thread::spawn(move || {
        server::serve(d, listener, stop_rx.as_raw_fd(), 600).unwrap();
        drop(stop_rx);
    });
    tools::remember_client(&json!({"name": "claude-code"}));
    let (mut pa, mut pb) = (
        Command::new("sleep").arg("60").spawn().unwrap(),
        Command::new("sleep").arg("60").spawn().unwrap(),
    );
    let be = |pid: u32| std::env::set_var("MARROW_AGENT_PID", pid.to_string());

    be(pa.id());
    assert!(
        call(root, "mem_who", json!({})).contains("claude-marrow (claude-code, next turn, you)")
    );
    be(pb.id());
    call(root, "mem_who", json!({}));
    be(pa.id());
    let first = call(
        root,
        "mem_ask",
        json!({"to": ["claude-marrow-2"], "topic": "migration", "body": "step 1: plan the migration?"}),
    );
    let room = first
        .split_whitespace()
        .nth(3)
        .unwrap()
        .trim_end_matches(':')
        .to_string();
    let long = format!(
        "step 5: {}",
        "the full design detail that must survive. ".repeat(20)
    );
    for i in 2..=250 {
        be(if i % 2 == 0 { pb.id() } else { pa.id() });
        let body = if i == 5 {
            long.clone()
        } else {
            format!("step {i}: next part done, can you check it?")
        };
        let r = call(root, "mem_reply", json!({"room": room, "body": body}));
        assert!(
            !r.contains("not woken") && !r.contains("paused"),
            "message {i} was held back: {r}"
        );
    }

    // The newest page: older messages one line each, the latest 20 in full, and a way further back.
    let page = call(root, "mem_inbox", json!({"room": room}));
    assert!(page.contains("Earlier, one line each"), "{page}");
    assert_eq!(
        page.matches("\n> step ").count() + page.starts_with("> step ") as usize,
        20,
        "{page}"
    );
    assert!(
        page.contains("step 250:") && page.contains("step 51:"),
        "{page}"
    );
    let back = page
        .split("mem_inbox(room, before=")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .unwrap_or_else(|| panic!("no way back: {page}"));
    let older = call(
        root,
        "mem_inbox",
        json!({"room": room, "before": back.parse::<i64>().unwrap()}),
    );
    assert!(
        older.contains("an older page") && !older.contains("before="),
        "{older}"
    );

    // Nothing is lost: every message is on one of the two pages.
    for i in 1..=250 {
        assert!(
            page.contains(&format!("step {i}:")) || older.contains(&format!("step {i}:")),
            "step {i} is unreachable"
        );
    }
    // A compacted line is cut, but the message opens in full by its id.
    let line = older.lines().find(|l| l.contains("step 5:")).unwrap();
    assert!(line.ends_with('…'), "{line}");
    let id: i64 = line
        .trim_start_matches('#')
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let full = call(root, "mem_inbox", json!({"room": room, "id": id}));
    assert!(full.contains(long.trim_end()), "{full}");
    assert!(call(root, "mem_inbox", json!({"room": room, "id": 999_999})).contains("no message"));

    stop_tx.write_all(b"x").unwrap();
    srv.join().unwrap();
    for p in [&mut pa, &mut pb] {
        let _ = p.kill();
        let _ = p.wait();
    }
}
