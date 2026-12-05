//! Thin synchronous client: one request line, one response line, 2 s timeouts. Callers (hooks, MCP,
//! CLI) must treat every error as "daemon unavailable" and fail open.

use crate::protocol::{Request, Response};
use std::path::Path;
use std::time::Duration;

pub const TIMEOUT: Duration = Duration::from_secs(2);
/// Largest response a client will read (an inbox page of big messages fits well inside).
pub const MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
pub const UNAVAILABLE: &str = "marrowd unavailable on this platform";

/// Send `req` to the daemon at the default socket.
pub fn request(req: &Request) -> Result<Response, String> {
    request_at(&crate::paths::socket_path(), req)
}

/// A session id as the daemon mints them (`s_` + ULID). Anything else from the daemon is refused
/// before it is used, e.g. as a file name.
pub fn valid_session_id(s: &str) -> bool {
    s.strip_prefix("s_").is_some_and(|u| {
        u.len() == 26
            && u.bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
    })
}

/// Refuse a socket whose directory is not ours and private (another local user could plant one,
/// e.g. in the `/tmp` fallback).
#[cfg(unix)]
fn check_socket_dir(socket: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let dir = socket.parent().unwrap_or(Path::new("."));
    let m = std::fs::symlink_metadata(dir).map_err(|e| format!("marrowd not reachable: {e}"))?;
    // SAFETY: getuid never fails.
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } || m.mode() & 0o077 != 0 {
        return Err(format!(
            "refusing marrowd socket: {} is not a private directory owned by this user",
            dir.display()
        ));
    }
    Ok(())
}

/// The uid of the process on the other end of a connected unix socket.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_uid(s: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid writes two ids we own for a socket fd we own.
    (unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(s: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: SO_PEERCRED fills a ucred we own; len is its exact size.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// Other unixes: no peer check available, so the private-directory check stands alone.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    ))
))]
fn peer_uid(_s: &std::os::unix::net::UnixStream) -> Option<u32> {
    // SAFETY: getuid never fails.
    Some(unsafe { libc::getuid() })
}

#[cfg(unix)]
pub fn request_at(socket: &Path, req: &Request) -> Result<Response, String> {
    use std::io::{BufRead, BufReader, Read, Write};
    check_socket_dir(socket)?;
    let mut s = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|e| format!("marrowd not reachable: {e}"))?;
    // SAFETY: getuid never fails.
    if peer_uid(&s) != Some(unsafe { libc::getuid() }) {
        return Err("refusing marrowd socket: served by another user".into());
    }
    s.set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut line = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    line.push(b'\n');
    s.write_all(&line)
        .map_err(|e| format!("marrowd write: {e}"))?;
    let mut buf = Vec::new();
    BufReader::new(s.take(MAX_RESPONSE_BYTES))
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("marrowd read: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("marrowd reply: {e}"))
}

#[cfg(not(unix))]
pub fn request_at(_socket: &Path, _req: &Request) -> Result<Response, String> {
    Err(UNAVAILABLE.into())
}

/// Make sure a daemon of at least this protocol answers on the default socket, spawning a detached
/// `marrowd` if not. An older daemon left running by an upgrade is stopped first: it would ignore
/// request fields it does not know. A newer one is accepted as it is, and so is an older one
/// when the `marrowd` that would replace it is no newer.
/// Bounded: returns within ~6 s whatever happens (~4 s unless an older daemon is found).
#[cfg(unix)]
pub fn ensure_running() -> Result<(), String> {
    use crate::protocol::PROTOCOL_VERSION;
    use std::os::unix::io::AsRawFd;
    use std::time::Instant;
    let sock = crate::paths::socket_path();
    let answering = || match request_at(&sock, &Request::Ping) {
        Ok(Response::Pong { protocol, .. }) => Some(protocol),
        _ => None,
    };
    let alive = || answering().is_some_and(|p| p >= PROTOCOL_VERSION);
    if alive() {
        return Ok(());
    }
    crate::paths::ensure_private_dir(&crate::paths::run_dir()).map_err(|e| e.to_string())?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(crate::paths::spawn_lock_path())
        .map_err(|e| e.to_string())?;
    // Bounded wait for the spawn lock: whoever holds it is spawning right now.
    let deadline = Instant::now() + TIMEOUT;
    // SAFETY: flock on a file descriptor we own; released when `lock` drops.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if Instant::now() > deadline {
            return Err("timed out waiting for another client to start marrowd".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    match answering() {
        Some(p) if p >= PROTOCOL_VERSION => return Ok(()),
        // The marrowd we would start is no newer (pinned, a partial install): stopping this one
        // would bring the same one back, on every call. An older daemon beats none.
        Some(p) if spawn_protocol().is_none_or(|new| new <= p) => return Ok(()),
        // Under the spawn lock, so only one client stops it; the pid is the one it reports
        // (what `marrow daemon stop` uses).
        Some(_) => {
            let pid = match request_at(&sock, &Request::Stats) {
                Ok(Response::Stats(v)) => v["pid"].as_u64(),
                _ => None,
            }
            .and_then(|p| libc::pid_t::try_from(p).ok())
            .filter(|p| *p > 1);
            // SAFETY: SIGTERM to the pid a same-user daemon reported as its own.
            if pid.is_some_and(|p| unsafe { libc::kill(p, libc::SIGTERM) } == 0) {
                while answering().is_some() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        None => {}
    }
    spawn_detached()?;
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        if alive() {
            return Ok(());
        }
    }
    Err("marrowd did not start within 2 s".into())
}

#[cfg(not(unix))]
pub fn ensure_running() -> Result<(), String> {
    Err(UNAVAILABLE.into())
}

/// `MARROWD_BIN`, else a `marrowd` next to the current executable, else `marrowd` on PATH.
#[cfg(unix)]
fn daemon_bin() -> std::path::PathBuf {
    if let Some(b) = std::env::var_os("MARROWD_BIN").filter(|b| !b.is_empty()) {
        return b.into();
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("marrowd")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| "marrowd".into())
}

/// The protocol `marrowd --version` reports for the binary we would spawn. None from one older
/// than the flag: with a daemon running it finds the lock held and exits, printing nothing.
#[cfg(unix)]
fn spawn_protocol() -> Option<u32> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(daemon_bin())
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Generous: macOS assesses an executable the first time it runs, and right after an upgrade
    // this binary is new. Too short a wait reads as "no newer marrowd" and keeps the old daemon.
    let deadline = std::time::Instant::now() + TIMEOUT;
    while matches!(child.try_wait(), Ok(None)) {
        // Only if the running daemon exited meanwhile and an old binary took its place.
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    out.split_whitespace().last()?.parse().ok()
}

/// Start `marrowd` in its own session, double-forked so it is reparented to init (no zombie,
/// no controlling terminal, survives the spawning hook/MCP process).
#[cfg(unix)]
fn spawn_detached() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(daemon_bin());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe calls (setsid, fork, _exit) between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn marrowd: {e}"))?;
    // Reap the intermediate child (it exits immediately).
    let _ = child.wait();
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_validated() {
        assert!(valid_session_id("s_01HZX3K4M5N6P7Q8R9S0T1V2W3"));
        for bad in [
            "s_../../etc/passwd",
            "s_rm_0123456789abcdef",
            "",
            "s_01hzx3k4m5n6p7q8r9s0t1v2w3",
            "x_01HZX3K4M5N6P7Q8R9S0T1V2W3",
        ] {
            assert!(!valid_session_id(bad), "{bad}");
        }
    }

    #[test]
    fn refuses_a_socket_in_a_shared_directory() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("run");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let sock = dir.join("d.sock");
        let _l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let e = request_at(&sock, &Request::Ping).unwrap_err();
        assert!(e.contains("not a private directory"), "{e}");
        // Private and ours: it connects, and the peer (this process) passes the uid check.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        assert_eq!(peer_uid(&s), Some(unsafe { libc::getuid() }));
    }
}
