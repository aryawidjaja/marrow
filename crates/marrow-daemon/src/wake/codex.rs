//! Codex app-server control socket: WebSocket over AF_UNIX, JSON-RPC. OWNER: W1-D2.
//!
//! Shapes are from `codex app-server generate-json-schema` (codex-cli 0.172.0 and 0.174.0):
//! `initialize {clientInfo}` + `initialized` notification, `thread/read {threadId}` (its
//! `thread.status.type` says notLoaded/idle/active), `thread/resume {threadId}`, then
//! `turn/steer {threadId, expectedTurnId, input}` into a turn in flight or
//! `turn/start {threadId, input}` when idle. We only ever connect to the socket the running
//! app-server owns; nothing here spawns one.
//!
//! One app-server hosts every thread of every Codex window, and it will happily load a thread
//! nobody has open and run a turn in it that no one sees. So "is this conversation in use" is
//! asked first, and the answer is whether the thread is LOADED: the app-server keeps a thread in
//! memory while a client is subscribed to it and unloads it `thread_unload_delay_secs` (default
//! 60) after the last one leaves (codex-rs/app-server thread_lifecycle.rs). The protocol exposes
//! no subscriber count, so that delay is the limit: for up to a minute after a window closes its
//! thread still looks open.
use super::{WakeOutcome, Waker};
use crate::protocol::{Envelope, WakeAddress};

pub struct CodexWaker;

impl Waker for CodexWaker {
    fn wake(&self, addr: &WakeAddress, env: &Envelope) -> WakeOutcome {
        let WakeAddress::CodexAppServer { socket, thread_id } = addr else {
            return WakeOutcome::Unsupported;
        };
        #[cfg(unix)]
        return imp::send(socket, thread_id, env).unwrap_or_else(WakeOutcome::Failed);
        #[cfg(not(unix))]
        {
            let _ = (socket, thread_id, env);
            WakeOutcome::Unsupported
        }
    }
}

/// Ids of the threads the app-server at `socket` has loaded (`thread/loaded/list`): the Codex
/// conversations that are open right now. `None` when the server did not say within a second
/// (callers answer a client that gives up after two).
pub fn loaded_threads(socket: &str) -> Option<std::collections::HashSet<String>> {
    #[cfg(unix)]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let socket = socket.to_string();
        std::thread::spawn(move || tx.send(imp::loaded_threads(&socket)));
        rx.recv_timeout(std::time::Duration::from_secs(1))
            .ok()?
            .ok()
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        None
    }
}

#[cfg(unix)]
mod imp {
    use crate::protocol::{Envelope, Priority};
    use crate::wake::{render, WakeOutcome};
    use serde_json::{json, Value};
    use std::collections::HashSet;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};
    use tungstenite::{Message, WebSocket};

    pub const NOT_OPEN: &str = "codex thread is not open in any window";

    pub struct Rpc {
        ws: WebSocket<UnixStream>,
        deadline: Instant,
        next_id: i64,
    }

    impl Rpc {
        /// Connect and complete the `initialize` handshake. Returns the server's reply to it.
        pub fn connect(socket: &str) -> Result<(Self, Value), String> {
            let deadline = Instant::now() + Duration::from_millis(2500);
            let io = |e: std::io::Error| format!("codex socket: {e}");
            let s = UnixStream::connect(socket).map_err(io)?;
            s.set_read_timeout(Some(Duration::from_secs(1)))
                .map_err(io)?;
            s.set_write_timeout(Some(Duration::from_secs(1)))
                .map_err(io)?;
            let (ws, _) = tungstenite::client("ws://localhost/", s)
                .map_err(|e| format!("codex ws handshake: {e}"))?;
            let mut rpc = Rpc {
                ws,
                deadline,
                next_id: 0,
            };
            let info = rpc.call(
                "initialize",
                json!({"clientInfo": {
                    "name": "marrowd", "title": "Marrow", "version": env!("CARGO_PKG_VERSION"),
                }}),
            )?;
            rpc.send(&json!({"method": "initialized"}))?;
            Ok((rpc, info))
        }

        fn send(&mut self, v: &Value) -> Result<(), String> {
            self.ws
                .send(Message::text(v.to_string()))
                .map_err(|e| format!("codex send: {e}"))
        }

        /// One request, then read until its response, skipping notifications and the
        /// server's own requests (those carry a `method`, and their ids may collide with ours).
        fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
            self.next_id += 1;
            let id = self.next_id;
            self.send(&json!({"id": id, "method": method, "params": params}))?;
            loop {
                if Instant::now() > self.deadline {
                    return Err(format!("codex {method}: timed out"));
                }
                let msg = self.ws.read().map_err(|e| format!("codex {method}: {e}"))?;
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if v["id"] != id || v.get("method").is_some() {
                    continue;
                }
                if let Some(e) = v.get("error") {
                    let why = e["message"].as_str().unwrap_or("error");
                    return Err(format!("codex {method}: {why}"));
                }
                return Ok(v["result"].clone());
            }
        }
    }

    pub fn loaded_threads(socket: &str) -> Result<HashSet<String>, String> {
        let (mut rpc, _) = Rpc::connect(socket)?;
        let mut out = HashSet::new();
        let mut cursor = Value::Null;
        loop {
            let page = rpc.call("thread/loaded/list", json!({"cursor": cursor}))?;
            let ids = page["data"]
                .as_array()
                .ok_or("codex thread/loaded/list: no data")?;
            out.extend(ids.iter().filter_map(Value::as_str).map(String::from));
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                return Ok(out);
            }
        }
    }

    pub fn send(socket: &str, thread_id: &str, env: &Envelope) -> Result<WakeOutcome, String> {
        let (mut rpc, _) = Rpc::connect(socket)?;
        // `thread/read` never loads a thread; `thread/resume` below does, and a turn started in
        // a thread no window has open runs unseen while the message counts as delivered.
        let read = rpc.call("thread/read", json!({"threadId": thread_id}))?;
        if read["thread"]["status"]["type"] == "notLoaded" {
            return Err(NOT_OPEN.into());
        }
        let resumed = rpc.call(
            "thread/resume",
            json!({"threadId": thread_id, "excludeTurns": true}),
        )?;
        let status = &resumed["thread"]["status"];
        let input = json!([{"type": "text", "text": render(env)}]);

        if status["type"] == "active" {
            let turns = rpc.call(
                "thread/turns/list",
                json!({"threadId": thread_id, "limit": 1, "sortDirection": "desc",
                       "itemsView": "notLoaded"}),
            )?;
            let turn = &turns["data"][0];
            if let (Some(turn_id), true) = (turn["id"].as_str(), turn["status"] == "inProgress") {
                rpc.call(
                    "turn/steer",
                    json!({"threadId": thread_id, "expectedTurnId": turn_id, "input": input}),
                )?;
                // waitingOnApproval / waitingOnUserInput: accepted, but parked behind the user.
                let flags: Vec<&str> = status["activeFlags"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                return Ok(if flags.is_empty() {
                    WakeOutcome::Pushed
                } else {
                    WakeOutcome::Held(format!("codex turn is {}", flags.join(", ")))
                });
            }
        }
        if env.priority == Priority::Later {
            // Nothing in flight to steer, and Later must not spend a turn: leave it to hooks.
            return Ok(WakeOutcome::Unsupported);
        }
        rpc.call("turn/start", json!({"threadId": thread_id, "input": input}))?;
        Ok(WakeOutcome::Pushed)
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::Priority;
    use crate::wake::tests::env;
    use crate::wake::{render, wake};
    use serde_json::{json, Value};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use tungstenite::Message;

    pub(crate) type Seen = Arc<Mutex<Vec<Value>>>;

    /// A WS-over-unix JSON-RPC app-server. `reply` maps a method and its params to a result
    /// (`Err` = JSON-RPC error). Returns the socket path and every frame clients sent.
    pub(crate) fn serve(
        reply: impl Fn(&str, &Value) -> Result<Value, &'static str> + Send + 'static,
    ) -> (tempfile::TempDir, String, Seen) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex.sock").to_string_lossy().into_owned();
        let l = UnixListener::bind(&path).unwrap();
        let seen = Seen::default();
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in l.incoming() {
                let mut ws = tungstenite::accept(stream.unwrap()).unwrap();
                while let Ok(msg) = ws.read() {
                    let Message::Text(t) = msg else { continue };
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    log.lock().unwrap().push(v.clone());
                    let Some(id) = v.get("id") else { continue };
                    // Noise the client must skip: a notification and a server request reusing its id.
                    for noise in [
                        json!({"method": "thread/status/changed", "params": {}}),
                        json!({"id": id, "method": "item/tool/call", "params": {}}),
                    ] {
                        ws.send(Message::text(noise.to_string())).unwrap();
                    }
                    let out = match reply(v["method"].as_str().unwrap(), &v["params"]) {
                        Ok(r) => json!({"id": id, "result": r}),
                        Err(m) => json!({"id": id, "error": {"code": -32600, "message": m}}),
                    };
                    ws.send(Message::text(out.to_string())).unwrap();
                }
            }
        });
        (dir, path, seen)
    }

    /// An app-server whose open windows are `loaded` (shared, so a test can close one). Like the
    /// real one, every other thread reads as `notLoaded`, and `thread/resume` loads whatever it
    /// is given.
    pub(crate) fn app_server(loaded: Arc<Mutex<Vec<String>>>) -> (tempfile::TempDir, String, Seen) {
        serve(move |m, p| {
            let mut loaded = loaded.lock().unwrap();
            let id = p["threadId"].as_str().unwrap_or_default().to_string();
            let status = |open| {
                let kind = if open { "idle" } else { "notLoaded" };
                json!({"thread": {"status": {"type": kind}}})
            };
            Ok(match m {
                "thread/loaded/list" => json!({"data": *loaded, "nextCursor": null}),
                "thread/read" => status(loaded.contains(&id)),
                "thread/resume" => {
                    loaded.push(id);
                    status(true)
                }
                _ => json!({}),
            })
        })
    }

    fn addr(socket: String) -> WakeAddress {
        WakeAddress::CodexAppServer {
            socket,
            thread_id: "t-1".into(),
        }
    }

    /// What every wake starts with: the handshake, then the read that asks if the thread is open.
    fn preamble() -> Vec<Value> {
        vec![
            json!({"id": 1, "method": "initialize", "params": {"clientInfo": {
                "name": "marrowd", "title": "Marrow", "version": env!("CARGO_PKG_VERSION")}}}),
            json!({"method": "initialized"}),
            json!({"id": 2, "method": "thread/read", "params": {"threadId": "t-1"}}),
        ]
    }

    fn resume() -> Value {
        json!({"id": 3, "method": "thread/resume",
               "params": {"threadId": "t-1", "excludeTurns": true}})
    }

    fn idle() -> Result<Value, &'static str> {
        Ok(json!({"thread": {"status": {"type": "idle"}}}))
    }

    #[test]
    fn idle_thread_gets_turn_start() {
        let (_d, sock, seen) = serve(|m, _| match m {
            "thread/read" | "thread/resume" => idle(),
            _ => Ok(json!({})),
        });
        let e = env(Priority::Now);
        assert_eq!(wake(&addr(sock), &e), WakeOutcome::Pushed);
        let mut want = preamble();
        want.extend([
            resume(),
            json!({"id": 4, "method": "turn/start", "params": {
                "threadId": "t-1", "input": [{"type": "text", "text": render(&e)}]}}),
        ]);
        assert_eq!(*seen.lock().unwrap(), want);
    }

    #[test]
    fn active_thread_gets_turn_steer_and_reports_waiting_as_held() {
        for (flags, want) in [
            (json!([]), WakeOutcome::Pushed),
            (
                json!(["waitingOnApproval"]),
                WakeOutcome::Held("codex turn is waitingOnApproval".into()),
            ),
        ] {
            let (_d, sock, seen) = serve(move |m, _| match m {
                "thread/read" | "thread/resume" => Ok(json!({"thread": {"status": {
                    "type": "active", "activeFlags": flags.clone()}}})),
                "thread/turns/list" => {
                    Ok(json!({"data": [{"id": "turn-9", "status": "inProgress"}]}))
                }
                _ => Ok(json!({})),
            });
            // Later still steers: the turn is already running, no extra turn is spent.
            let e = env(Priority::Later);
            assert_eq!(CodexWaker.wake(&addr(sock), &e), want);
            let seen = seen.lock().unwrap();
            assert_eq!(seen[3], resume());
            assert_eq!(
                seen[4..],
                [
                    json!({"id": 4, "method": "thread/turns/list", "params": {
                        "threadId": "t-1", "limit": 1, "sortDirection": "desc",
                        "itemsView": "notLoaded"}}),
                    json!({"id": 5, "method": "turn/steer", "params": {
                        "threadId": "t-1", "expectedTurnId": "turn-9",
                        "input": [{"type": "text", "text": render(&e)}]}}),
                ]
            );
        }
    }

    #[test]
    fn later_on_idle_thread_spends_no_turn() {
        let (_d, sock, seen) = serve(|m, _| match m {
            "thread/read" | "thread/resume" => idle(),
            _ => Ok(json!({})),
        });
        assert_eq!(
            CodexWaker.wake(&addr(sock), &env(Priority::Later)),
            WakeOutcome::Unsupported
        );
        assert_eq!(seen.lock().unwrap().last(), Some(&resume()));
    }

    /// The 2026-12-04 loss: a thread whose window was closed got `thread/resume` + `turn/start`,
    /// so the message ran a turn nobody saw and was marked pushed.
    #[test]
    fn a_thread_no_window_has_open_is_never_resumed_or_started() {
        let (_d, sock, seen) = app_server(Default::default());
        assert_eq!(
            CodexWaker.wake(&addr(sock), &env(Priority::Now)),
            WakeOutcome::Failed("codex thread is not open in any window".into())
        );
        assert_eq!(*seen.lock().unwrap(), preamble());
    }

    #[test]
    fn loaded_threads_follows_the_cursor() {
        let (_d, sock, _seen) = serve(|m, p| match (m, p["cursor"].as_str()) {
            ("thread/loaded/list", None) => Ok(json!({"data": ["a", "b"], "nextCursor": "2"})),
            ("thread/loaded/list", Some("2")) => Ok(json!({"data": ["c"], "nextCursor": null})),
            _ => Ok(json!({})),
        });
        let got = loaded_threads(&sock).unwrap();
        assert_eq!(got, ["a", "b", "c"].map(String::from).into());
        assert!(loaded_threads("/nonexistent/marrow-test.sock").is_none());
    }

    #[test]
    fn errors_fail_without_starting_a_turn() {
        let (_d, sock, seen) = serve(|m, _| match m {
            "thread/read" => idle(),
            "thread/resume" => Err("no rollout found for thread id t-1"),
            _ => Ok(json!({})),
        });
        assert_eq!(
            CodexWaker.wake(&addr(sock), &env(Priority::Now)),
            WakeOutcome::Failed("codex thread/resume: no rollout found for thread id t-1".into())
        );
        assert_eq!(seen.lock().unwrap().len(), 4);
        assert!(matches!(
            CodexWaker.wake(
                &addr("/nonexistent/marrow-test.sock".into()),
                &env(Priority::Now)
            ),
            WakeOutcome::Failed(_)
        ));
    }

    /// Read-only `initialize` against a real app-server; no thread or turn calls.
    /// `MARROW_LIVE_CODEX_SOCK=<socket> cargo test -p marrow-daemon live_codex -- --ignored`
    #[test]
    #[ignore]
    fn live_codex_initialize_handshake() {
        let sock = std::env::var("MARROW_LIVE_CODEX_SOCK").unwrap();
        let (_rpc, info) = imp::Rpc::connect(&sock).unwrap();
        eprintln!("codex initialize -> {info}");
        assert!(info["userAgent"].is_string());
    }
}
