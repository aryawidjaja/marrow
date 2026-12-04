//! opencode HTTP server: `POST {base_url}/api/session/{id}/prompt` with one text part.
//! OWNER: W1-D2.
//!
//! NOT REACHABLE YET: nothing builds a `WakeAddress::OpencodeHttp`, so opencode sessions are
//! never pushed. The route is real (opencode.ai/docs/server), but an MCP server cannot learn where
//! to send it. opencode starts a local MCP server with its own inherited environment plus the
//! configured `environment` entries (opencode.ai/docs/mcp-servers); it sets no variable naming its
//! server URL or port, and the server answers 401 without a password or pairing token that is
//! not exposed either. Only the session id reaches us, per tool call, in
//! `params._meta["ai.opencode/sessionID"]`. Until opencode gives MCP servers (or a plugin) the URL
//! and a credential, guessing a port would push prompts at whatever listens there, so opencode
//! stays on `HookOnly` and reads its messages with `mem_inbox`.
use super::{WakeOutcome, Waker};
use crate::protocol::{Envelope, Priority, WakeAddress};
use std::time::Duration;

pub struct OpencodeWaker;

impl Waker for OpencodeWaker {
    fn wake(&self, addr: &WakeAddress, env: &Envelope) -> WakeOutcome {
        let WakeAddress::OpencodeHttp {
            base_url,
            session_id,
        } = addr
        else {
            return WakeOutcome::Unsupported;
        };
        if env.priority == Priority::Later {
            // A prompt always spends a turn; Later must not. Hooks deliver it instead.
            return WakeOutcome::Unsupported;
        }
        let safe = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if session_id.is_empty() || !session_id.chars().all(safe) {
            return WakeOutcome::Failed("opencode: bad session id".into());
        }
        let url = format!(
            "{}/api/session/{session_id}/prompt",
            base_url.trim_end_matches('/')
        );
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(1))
            .timeout(Duration::from_millis(2500))
            .build();
        let body = serde_json::json!({"parts": [{"type": "text", "text": super::render(env)}]});
        match agent.post(&url).send_json(body) {
            Ok(_) => WakeOutcome::Pushed,
            Err(ureq::Error::Status(code, _)) => {
                WakeOutcome::Failed(format!("opencode: HTTP {code}"))
            }
            // ponytail: connected and sent, no answer in time = the server is busy running the
            // turn (the endpoint may answer only when it ends). Switch to an async prompt
            // endpoint if opencode documents one for this route.
            Err(ureq::Error::Transport(t)) if timed_out(&t) => WakeOutcome::Pushed,
            Err(e) => WakeOutcome::Failed(format!("opencode: {e}")),
        }
    }
}

fn timed_out(t: &ureq::Transport) -> bool {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    t.kind() == ureq::ErrorKind::Io
        && std::error::Error::source(t)
            .and_then(|s| s.downcast_ref::<std::io::Error>())
            .is_some_and(|e| matches!(e.kind(), TimedOut | WouldBlock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::tests::env;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    /// One-request HTTP server. Returns (request line, JSON body). `None` = never answer.
    fn serve(status: Option<&'static str>) -> (String, JoinHandle<(String, serde_json::Value)>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut request = String::new();
            r.read_line(&mut request).unwrap();
            let mut len = 0;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let line = line.trim().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(v) = line.strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            match status {
                Some(st) => write!(s, "HTTP/1.1 {st}\r\ncontent-length: 2\r\n\r\n{{}}").unwrap(),
                // Hold the connection open until the client gives up.
                None => drop(r.read(&mut [0; 1])),
            }
            (
                request.trim().to_owned(),
                serde_json::from_slice(&body).unwrap(),
            )
        });
        (base, h)
    }

    fn addr(base_url: &str, session_id: &str) -> WakeAddress {
        WakeAddress::OpencodeHttp {
            base_url: base_url.into(),
            session_id: session_id.into(),
        }
    }

    #[test]
    fn posts_exact_prompt() {
        let (base, h) = serve(Some("200 OK"));
        let e = env(Priority::Now);
        assert_eq!(
            crate::wake::wake(&addr(&base, "ses_1"), &e),
            WakeOutcome::Pushed
        );
        let (request, body) = h.join().unwrap();
        assert_eq!(request, "POST /api/session/ses_1/prompt HTTP/1.1");
        assert_eq!(
            body,
            serde_json::json!({"parts": [{"type": "text", "text": crate::wake::render(&e)}]})
        );
    }

    #[test]
    fn http_error_and_dead_server_fail() {
        let (base, h) = serve(Some("404 Not Found"));
        assert_eq!(
            OpencodeWaker.wake(&addr(&base, "ses_1"), &env(Priority::Now)),
            WakeOutcome::Failed("opencode: HTTP 404".into())
        );
        h.join().unwrap();
        // The listener is gone now, so the same port refuses.
        assert!(matches!(
            OpencodeWaker.wake(&addr(&base, "ses_1"), &env(Priority::Now)),
            WakeOutcome::Failed(_)
        ));
    }

    #[test]
    fn busy_server_counts_as_pushed() {
        let (base, h) = serve(None);
        assert_eq!(
            OpencodeWaker.wake(&addr(&base, "ses_1"), &env(Priority::Now)),
            WakeOutcome::Pushed
        );
        h.join().unwrap();
    }

    #[test]
    fn later_and_bad_ids_never_touch_the_network() {
        let a = addr("http://127.0.0.1:1", "ses_1");
        assert_eq!(
            OpencodeWaker.wake(&a, &env(Priority::Later)),
            WakeOutcome::Unsupported
        );
        assert_eq!(
            OpencodeWaker.wake(&addr("http://127.0.0.1:1", "../x"), &env(Priority::Now)),
            WakeOutcome::Failed("opencode: bad session id".into())
        );
    }
}
