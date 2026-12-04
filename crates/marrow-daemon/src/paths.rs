//! Where the daemon keeps its socket, database and locks. Everything hangs off `MARROW_HOME`
//! (default `~/.marrow`) so tests can point a whole daemon at a tempdir.

use std::io;
use std::path::{Path, PathBuf};

/// `$MARROW_HOME`, else `~/.marrow` (`HOME`, then `USERPROFILE` on Windows).
pub fn marrow_home() -> PathBuf {
    if let Some(h) = std::env::var_os("MARROW_HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".marrow")
}

pub fn run_dir() -> PathBuf {
    marrow_home().join("run")
}

pub fn daemon_dir() -> PathBuf {
    marrow_home().join("daemon")
}

pub fn socket_path() -> PathBuf {
    socket_for(&marrow_home())
}

/// Unix socket paths must fit `sun_path` (104 bytes on macOS, 108 on Linux, NUL included).
const MAX_SOCKET_PATH: usize = 100;

/// `<home>/run/marrowd.sock`, or, when that is too long for `sun_path`, a short per-home path
/// `/tmp/marrowd-<uid>/<8 hex of sha256(home)>.sock` (dir 0700, checked to be ours by
/// [`ensure_socket_dir`]). Client and daemon both resolve through here, so they always agree.
pub fn socket_for(home: &Path) -> PathBuf {
    let p = home.join("run").join("marrowd.sock");
    if p.as_os_str().len() <= MAX_SOCKET_PATH {
        return p;
    }
    use sha2::{Digest, Sha256};
    let h = hex::encode(Sha256::digest(home.as_os_str().as_encoded_bytes()));
    #[cfg(unix)]
    // SAFETY: getuid never fails.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    PathBuf::from(format!("/tmp/marrowd-{uid}")).join(format!("{}.sock", &h[..8]))
}

/// Create the socket's directory 0700 and refuse one that another user owns (a planted
/// `/tmp/marrowd-<uid>` must not capture our socket).
pub fn ensure_socket_dir(sock: &Path) -> io::Result<()> {
    let dir = sock.parent().unwrap_or(Path::new("."));
    ensure_private_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(dir)?;
        // SAFETY: getuid never fails.
        if m.uid() != unsafe { libc::getuid() } || !m.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not a directory owned by this user", dir.display()),
            ));
        }
    }
    Ok(())
}

/// The canonical key for a project root: `canonicalize`, falling back to the string as given.
/// Every request that names a project goes through this, so registrants, dashboard and relay
/// agree even when one of them passed a symlinked or relative path.
pub fn project_key(project: &str) -> String {
    std::fs::canonicalize(project)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| project.to_string())
}

pub fn db_path() -> PathBuf {
    daemon_dir().join("marrowd.db")
}

/// Held (flock) by the running daemon for its whole life: the single-instance guarantee.
pub fn lock_path() -> PathBuf {
    daemon_dir().join("marrowd.lock")
}

/// Held briefly by a client while it spawns the daemon, so two clients never race to spawn.
pub fn spawn_lock_path() -> PathBuf {
    run_dir().join("spawn.lock")
}

/// Create `dir` (and parents) and force it to 0700 on unix.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Force a file to 0600 on unix (no-op elsewhere).
pub fn make_private_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn private_dir_is_0700() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("a/b");
        ensure_private_dir(&d).unwrap();
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn long_homes_get_a_short_stable_socket() {
        let short = Path::new("/tmp/h");
        assert_eq!(socket_for(short), short.join("run/marrowd.sock"));
        let long = PathBuf::from(format!("/tmp/{}", "x".repeat(120)));
        let s = socket_for(&long);
        assert!(s.as_os_str().len() < 104, "{}", s.display());
        assert_eq!(s, socket_for(&long), "stable");
        assert_ne!(s, socket_for(&long.join("y")), "per home");
        // A daemon can actually bind and a client connect at the fallback path.
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("z".repeat(110));
        let sock = socket_for(&home);
        ensure_socket_dir(&sock).unwrap();
        let _ = std::fs::remove_file(&sock);
        let _l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::os::unix::net::UnixStream::connect(&sock).unwrap();
        std::fs::remove_file(&sock).unwrap();
    }

    #[test]
    fn project_key_canonicalises_or_keeps_the_string() {
        assert_eq!(project_key("/no/such/dir"), "/no/such/dir");
        let t = tempfile::tempdir().unwrap();
        let canon = std::fs::canonicalize(t.path()).unwrap();
        let dotted = format!("{}/.", t.path().display());
        assert_eq!(project_key(&dotted), canon.to_string_lossy());
    }
}
