//! Codex with no app-server control socket (the VS Code extension runs a private one): nothing can
//! push into it, so its PostToolUse and Stop hooks deliver instead. Real marrowd in-process, temp
//! MARROW_HOME; two Codex threads play the two agents.
#![cfg(unix)]

use clap::Parser;
use marrow_cli::{run, Cli};
use marrow_daemon::guard::Limits;
use marrow_daemon::server::{self, Daemon};
use serde_json::Value;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

fn marrow(root: &Path, args: &[&str]) -> String {
    let mut full = vec!["marrow", "--root", root.to_str().unwrap()];
    full.extend_from_slice(args);
    let mut buf = Vec::new();
    run(Cli::parse_from(full), &mut buf).unwrap_or_else(|e| panic!("{args:?}: {e}"));
    String::from_utf8(buf).unwrap()
}

fn hook(root: &Path, thread: &str, event: &str) -> String {
    let args = [
        "watch",
        "--vendor",
        "codex",
        "--session",
        thread,
        "--event",
        event,
    ];
    marrow(root, &[&args[..], &["--wait", "10"]].concat())
}

#[test]
fn hooks_deliver_mid_turn_and_hold_the_turn_for_an_answer() {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return; // run interactively, `marrow send` is the person at the terminal
    }
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let root = &proj.path().join("marrow");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::env::set_var("MARROW_HOME", home.path());
    std::env::set_var("MARROW_HUB", home.path().join("no-hub"));
    std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");
    std::env::remove_var("CLAUDE_CODE_MESSAGING_SOCKET");
    // A Codex home with no control socket in it.
    std::env::set_var("CODEX_HOME", home.path().join("codex"));

    std::fs::create_dir_all(home.path().join("run")).unwrap();
    std::fs::create_dir_all(home.path().join("daemon")).unwrap();
    let listener = UnixListener::bind(home.path().join("run/marrowd.sock")).unwrap();
    let d = Daemon::open(
        &home.path().join("daemon/marrowd.db"),
        Limits::default(),
        Some(home.path().join("wakes.jsonl")),
    )
    .unwrap();
    d.start_workers();
    let (mut stop_tx, stop_rx) = UnixStream::pair().unwrap();
    let srv = std::thread::spawn(move || {
        let fd = stop_rx.as_raw_fd();
        server::serve(d, listener, fd, 600).unwrap();
        drop(stop_rx);
    });
    let mut app_server = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    std::env::set_var("MARROW_AGENT_PID", app_server.id().to_string());
    let say = |thread: &str, args: &[&str]| {
        std::env::set_var("CODEX_THREAD_ID", thread);
        let out = marrow(root, &[&["send"][..], args].concat());
        std::env::remove_var("CODEX_THREAD_ID");
        out
    };
    let register = |thread: &str| {
        let args = ["session", "register", "--vendor", "codex", "--external-id"];
        marrow(root, &[&args[..], &[thread]].concat())
    };
    assert!(register("vs-a").starts_with("codex-marrow s_"));
    assert!(register("vs-b").starts_with("codex-marrow-2 s_"));
    let who = marrow(root, &["who"]);
    assert!(who.contains("codex-marrow (codex, next turn)"), "{who}");

    // Nothing for A and nothing asked: both hooks are silent and Stop lets the turn end at once.
    let t = Instant::now();
    assert_eq!(hook(root, "vs-a", "post-tool"), "");
    assert_eq!(hook(root, "vs-a", "stop"), "");
    assert!(t.elapsed() < Duration::from_secs(2));

    // B asks A while A is mid-turn: the next PostToolUse hands it over as extra context, once.
    say("vs-b", &["--to", "codex-marrow", "Is the parser done?"]);
    let mid: Value = serde_json::from_str(&hook(root, "vs-a", "post-tool")).unwrap();
    assert_eq!(mid["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    let ctx = mid["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("Is the parser done?"), "{ctx}");
    assert_eq!(hook(root, "vs-a", "post-tool"), "", "shown once");
    // A was asked, it did not ask: Stop does not wait.
    let t = Instant::now();
    assert_eq!(hook(root, "vs-a", "stop"), "");
    assert!(t.elapsed() < Duration::from_secs(2));

    // Mail that lands after the last tool call becomes the next prompt at Stop.
    say("vs-b", &["--to", "codex-marrow", "Also: which branch?"]);
    let end: Value = serde_json::from_str(&hook(root, "vs-a", "stop")).unwrap();
    assert_eq!(end["decision"], "block");
    assert!(end["reason"].as_str().unwrap().contains("which branch?"));

    // A asks B and finishes its turn: Stop holds the turn until B answers, then hands it over.
    say(
        "vs-a",
        &["--to", "codex-marrow-2", "Can you review src/parse.rs?"],
    );
    let waiting = std::thread::spawn({
        let root = root.clone();
        move || {
            let t = Instant::now();
            (hook(&root, "vs-a", "stop"), t.elapsed())
        }
    });
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!waiting.is_finished(), "Stop returned before the answer");
    say(
        "vs-b",
        &["--to", "codex-marrow", "Reviewed: one nit on line 40."],
    );
    let (out, took) = waiting.join().unwrap();
    let answer: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(answer["decision"], "block");
    assert!(answer["reason"]
        .as_str()
        .unwrap()
        .contains("one nit on line 40"));
    assert!(took < Duration::from_secs(8), "{took:?}");

    // Answered, or only an FYI from A: nothing left to wait for.
    say(
        "vs-a",
        &["--to", "codex-marrow-2", "--fyi", "Thanks, fixed."],
    );
    let t = Instant::now();
    assert_eq!(hook(root, "vs-a", "stop"), "");
    assert!(t.elapsed() < Duration::from_secs(2));

    // An unanswered question gives up at the deadline instead of holding the turn forever.
    say("vs-a", &["--to", "codex-marrow-2", "One more: tests too?"]);
    let t = Instant::now();
    let args = [
        "watch",
        "--vendor",
        "codex",
        "--session",
        "vs-a",
        "--event",
        "stop",
    ];
    assert_eq!(marrow(root, &[&args[..], &["--wait", "3"]].concat()), "");
    assert!(t.elapsed() >= Duration::from_secs(3) && t.elapsed() < Duration::from_secs(6));

    // A person reading a long room with `marrow inbox --room` gets all of it, not the last page.
    let sent = say(
        "vs-a",
        &["--to", "codex-marrow-2", "--topic", "long", "long 0"],
    );
    let room = sent
        .split_whitespace()
        .nth(3)
        .unwrap()
        .trim_end_matches(':');
    for i in 1..=400 {
        let who = if i % 2 == 0 { "vs-a" } else { "vs-b" };
        say(who, &["--room", room, &format!("long {i}")]);
    }
    let whole = marrow(root, &["inbox", "--room", room]);
    assert_eq!(whole.matches("> long ").count(), 401, "{whole}");
    assert!(whole.contains("> long 0\n") && whole.contains("> long 400\n"));

    stop_tx.write_all(b"x").unwrap();
    srv.join().unwrap();
    let _ = app_server.kill();
    let _ = app_server.wait();
}
