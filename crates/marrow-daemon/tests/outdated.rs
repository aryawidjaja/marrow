//! A daemon left running by an older install is stopped by `ensure_running` when a newer marrowd
//! would replace it; a current or newer one is left alone. The "daemon" is a stand-in socket and its pid a sleeper this test spawned.
#![cfg(unix)]

use marrow_daemon::client;
use marrow_daemon::protocol::{Request, Response, PROTOCOL_VERSION};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

#[test]
fn an_older_daemon_is_stopped_only_for_a_newer_one() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("MARROW_HOME", home.path());
    // No real daemon is ever started from this test.
    std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");
    let run = home.path().join("run");
    marrow_daemon::paths::ensure_private_dir(&run).unwrap();
    let listener = UnixListener::bind(run.join("marrowd.sock")).unwrap();
    let mut sleeper = Command::new("sleep").arg("120").spawn().unwrap();
    let pid = sleeper.id();
    let protocol = Arc::new(AtomicU32::new(0));
    let answers = protocol.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&conn).read_line(&mut line);
            let answer = match serde_json::from_str(&line) {
                Ok(Request::Ping) => Response::Pong {
                    version: "test".into(),
                    protocol: answers.load(Ordering::SeqCst),
                },
                Ok(Request::Stats) => Response::Stats(serde_json::json!({ "pid": pid })),
                _ => continue,
            };
            let _ = writeln!(conn, "{}", serde_json::to_string(&answer).unwrap());
        }
    });

    for current in [PROTOCOL_VERSION, PROTOCOL_VERSION + 1] {
        protocol.store(current, Ordering::SeqCst);
        client::ensure_running().expect("a current or newer daemon is accepted");
        assert!(sleeper.try_wait().unwrap().is_none(), "protocol {current}");
    }

    // The marrowd that would replace it is no newer (pinned, a partial install, one too old to
    // say): stopping this one would bring the same one back on every call. It is kept.
    protocol.store(PROTOCOL_VERSION - 1, Ordering::SeqCst);
    let stub = home.path().join("marrowd");
    let reports = |protocol: u32| {
        use std::os::unix::fs::PermissionsExt;
        let script = format!("#!/bin/sh\necho marrowd test protocol {protocol}\n");
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("MARROWD_BIN", &stub);
        // Run it once: macOS assesses a new executable on its first run, which is not what the
        // timing below measures.
        Command::new(&stub).output().unwrap();
    };
    for same in [false, true] {
        if same {
            reports(PROTOCOL_VERSION - 1);
        }
        let start = std::time::Instant::now();
        client::ensure_running().expect("an older daemon nothing newer can replace is kept");
        assert!(start.elapsed().as_secs() < 1, "{:?}", start.elapsed());
        assert!(sleeper.try_wait().unwrap().is_none(), "same build: {same}");
    }

    reports(PROTOCOL_VERSION);
    client::ensure_running().expect_err("the stand-in keeps answering and the stub is no daemon");
    let status = sleeper.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}
