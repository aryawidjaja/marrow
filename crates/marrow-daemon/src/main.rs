//! `marrowd`: single instance per `MARROW_HOME`, event-driven, exits when idle or on SIGTERM.

#[cfg(not(unix))]
fn main() {
    eprintln!(
        "marrowd: not available on this platform yet; messages are delivered at turn boundaries"
    );
    std::process::exit(1);
}

#[cfg(unix)]
fn main() {
    // Read by `client::ensure_running` before it replaces a running daemon with this binary.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "marrowd {} protocol {}",
            env!("CARGO_PKG_VERSION"),
            marrow_daemon::protocol::PROTOCOL_VERSION
        );
        return;
    }
    std::process::exit(match unix::run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("marrowd: {e}");
            1
        }
    });
}

#[cfg(unix)]
mod unix {
    use marrow_daemon::{guard::Limits, paths, server};
    use std::os::unix::io::AsRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    static STOP_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_signal(_: libc::c_int) {
        let fd = STOP_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: write(2) is async-signal-safe; the fd is a non-blocking pipe we own.
            unsafe {
                libc::write(fd, b"x".as_ptr().cast(), 1);
            }
        }
    }

    /// Self-pipe: a signal on any thread makes the accept loop's poll() return.
    fn install_signals() -> std::io::Result<i32> {
        let mut fds = [0i32; 2];
        // SAFETY: plain libc calls on fds we create; the handler only writes to the pipe.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
            }
            STOP_WRITE_FD.store(fds[1], Ordering::Relaxed);
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
        Ok(fds[0])
    }

    pub fn run() -> Result<(), String> {
        // SAFETY: umask is always safe; everything we create is private to the user.
        unsafe { libc::umask(0o077) };
        paths::ensure_private_dir(&paths::run_dir()).map_err(|e| e.to_string())?;
        paths::ensure_private_dir(&paths::daemon_dir()).map_err(|e| e.to_string())?;

        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(paths::lock_path())
            .map_err(|e| format!("lock: {e}"))?;
        // SAFETY: flock on our own fd; held for the life of the process.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            eprintln!(
                "marrowd: already running for {}",
                paths::marrow_home().display()
            );
            return Ok(());
        }

        // We hold the lock, so any socket file left behind is stale.
        let sock = paths::socket_path();
        paths::ensure_socket_dir(&sock).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock)
            .map_err(|e| format!("bind {}: {e}", sock.display()))?;
        paths::make_private_file(&sock).map_err(|e| e.to_string())?;

        let wake_log = std::env::var_os("MARROWD_WAKE_LOG")
            .filter(|v| !v.is_empty())
            .map(Into::into);
        let d = server::Daemon::open(&paths::db_path(), Limits::from_env(), wake_log)?;
        d.start_workers();
        let stop = install_signals().map_err(|e| format!("signals: {e}"))?;
        let idle = std::env::var("MARROWD_IDLE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(server::IDLE_EXIT_SECS);

        let res = server::serve(d.clone(), listener, stop, idle).map_err(|e| e.to_string());
        let _ = std::fs::remove_file(&sock);
        d.shutdown();
        drop(lock);
        res
    }
}
