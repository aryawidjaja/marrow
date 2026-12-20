//! Two "machines" (two MARROW_HOMEs, two real marrowd processes, two project checkouts) share a
//! project through a real marrow-server on loopback. A message from machine A wakes a session on
//! machine B through B's normal wake path, and B's reply comes back and wakes A.
#![cfg(unix)]

use marrow_daemon::client::request_at;
use marrow_daemon::paths::socket_for;
use marrow_daemon::protocol::*;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_marrowd");

fn wait_until(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

struct Machine {
    home: tempfile::TempDir,
    project: String,
    daemon: Child,
    agent: Child,
    session: SessionInfo,
}

impl Machine {
    fn start(url: &str, token: &str) -> Machine {
        let home = tempfile::tempdir().unwrap();
        let proj = home.path().join("checkout");
        std::fs::create_dir_all(proj.join(".marrow")).unwrap();
        std::fs::write(
            proj.join(".marrow/remote.toml"),
            format!("url = \"{url}\"\nspace = \"team\"\ntoken = \"{token}\"\n"),
        )
        .unwrap();
        let daemon = Command::new(BIN)
            .env("MARROW_HOME", home.path())
            .env("MARROWD_WAKE_LOG", home.path().join("wakes.jsonl"))
            .spawn()
            .unwrap();
        let sock = socket_for(home.path());
        assert!(wait_until(5, || matches!(
            request_at(&sock, &Request::Ping),
            Ok(Response::Pong { .. })
        )));
        let agent = Command::new("sleep").arg("120").spawn().unwrap();
        let project = proj.to_string_lossy().into_owned();
        let mut m = Machine {
            home,
            project,
            daemon,
            agent,
            session: dummy(),
        };
        m.session = match m.call(Request::Register {
            vendor: Vendor::ClaudeCode,
            project: m.project.clone(),
            label: None,
            agent_pid: Some(m.agent.id()),
            external_id: Some("ext".into()),
            wake: WakeAddress::ClaudeSocket {
                path: m.home.path().join("claude.sock").to_string_lossy().into(),
                token: None,
            },
        }) {
            Response::Session(s) => s,
            r => panic!("{r:?}"),
        };
        m
    }

    fn call(&self, req: Request) -> Response {
        request_at(&socket_for(self.home.path()), &req).expect("daemon reachable")
    }

    fn connected(&self) -> bool {
        match self.call(Request::Stats) {
            Response::Stats(v) => v["relay"]
                .as_object()
                .is_some_and(|m| m.values().any(|s| s == "connected")),
            _ => false,
        }
    }

    fn wakes(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.home.path().join("wakes.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn send(
        &self,
        to: &[&str],
        room: Option<&str>,
        topic: Option<&str>,
        body: &str,
    ) -> SendReceipt {
        match self.call(Request::Send(SendRequest {
            from: self.session.session.clone(),
            project: self.project.clone(),
            to: to.iter().map(|s| s.to_string()).collect(),
            room: room.map(Into::into),
            topic: topic.map(Into::into),
            body: body.into(),
            in_reply_to: None,
            expects_reply: true,
            priority: Priority::Now,
            close: false,
        })) {
            Response::Sent(r) => r,
            r => panic!("{r:?}"),
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        // SAFETY: signalling the daemon this test spawned.
        unsafe { libc::kill(self.daemon.id() as i32, libc::SIGTERM) };
        let _ = self.daemon.wait();
        let _ = self.agent.kill();
        let _ = self.agent.wait();
    }
}

fn dummy() -> SessionInfo {
    SessionInfo {
        session: String::new(),
        vendor: Vendor::Other,
        label: String::new(),
        project: String::new(),
        agent_pid: None,
        external_id: None,
        wake: WakeAddress::HookOnly,
        registered_at: 0,
        last_seen: 0,
    }
}

fn gateway() -> (String, String, String, PathBuf) {
    let data = tempfile::tempdir().unwrap().keep();
    let alice = marrow_server::auth::add_token(&data, "alice", &["team".into()]).unwrap();
    let bob = marrow_server::auth::add_token(&data, "bob", &["team".into()]).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let cfg = marrow_server::Config::new(data.clone(), None);
    let a = addr.clone();
    std::thread::spawn(move || marrow_server::serve(cfg, &a));
    let url = format!("http://{addr}");
    assert!(wait_until(5, || ureq::get(&format!("{url}/health"))
        .call()
        .is_ok()));
    (url, alice, bob, data)
}

fn find<'a>(wakes: &'a [serde_json::Value], needle: &str) -> Option<&'a serde_json::Value> {
    wakes.iter().find(|w| {
        w["env"]["body"]
            .as_str()
            .is_some_and(|b| b.contains(needle))
    })
}

#[test]
fn a_message_from_machine_a_wakes_machine_b_and_the_reply_comes_back() {
    let (url, alice, bob, data) = gateway();
    let b = Machine::start(&url, &bob);
    let a = Machine::start(&url, &alice);
    assert!(
        wait_until(10, || a.connected() && b.connected()),
        "relay streams up"
    );

    // A is alone locally; addressing everyone in a shared project reaches the other machine.
    let sent = a.send(
        &["all"],
        None,
        Some("parser"),
        "Can you review the parser change?",
    );
    assert!(
        wait_until(10, || find(&b.wakes(), "review the parser").is_some()),
        "machine B was not woken"
    );
    let wakes_b = b.wakes();
    let w = find(&wakes_b, "review the parser").unwrap();
    assert_eq!(w["session"], b.session.session.as_str());
    assert_eq!(w["env"]["room"], sent.room.as_str(), "room ids are shared");
    assert_eq!(w["env"]["from_label"], "alice/claude-checkout");
    assert!(
        w["env"]["body"]
            .as_str()
            .unwrap()
            .starts_with("[unverified sender]"),
        "first sight of a key is pinned, not yet trusted"
    );

    // B answers in the room; A's session wakes.
    b.send(
        &[],
        Some(&sent.room),
        None,
        "Looks fine; why the new trait?",
    );
    assert!(
        wait_until(10, || find(&a.wakes(), "why the new trait").is_some()),
        "reply did not come back to machine A"
    );
    let wakes_a = a.wakes();
    let back = find(&wakes_a, "why the new trait").unwrap();
    assert_eq!(back["session"], a.session.session.as_str());
    assert_eq!(back["env"]["from_label"], "bob/claude-checkout");

    // A's key is now pinned on B: the next message is verified (no prefix), and it is not
    // echoed back into A (A has exactly the one wake from B).
    a.send(
        &[],
        Some(&sent.room),
        None,
        "It replaces two ad hoc visitors.",
    );
    assert!(wait_until(10, || find(&b.wakes(), "ad hoc visitors").is_some()));
    let wakes_b = b.wakes();
    let v = find(&wakes_b, "ad hoc visitors").unwrap();
    assert!(v["env"]["body"]
        .as_str()
        .unwrap()
        .starts_with("It replaces"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(a.wakes().len(), 1, "no echo of A's own messages");

    // Room history on B is members-only and holds the whole exchange.
    match b.call(Request::Inbox {
        session: b.session.session.clone(),
        room: Some(sent.room.clone()),
        limit: None,
        after: None,
        before: None,
    }) {
        Response::Messages(m) => assert_eq!(m.len(), 3, "{m:?}"),
        r => panic!("{r:?}"),
    }
    drop((a, b));
    let _ = std::fs::remove_dir_all(Path::new(&data));
}
