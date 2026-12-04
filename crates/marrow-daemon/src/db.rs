//! The daemon's SQLite store: sessions, rooms, members, messages, per-session cursors, deliveries.
//! WAL + `synchronous=NORMAL`; one transaction per logical write (done by the callers); bounded by
//! [`retain`] (30 days, 20k messages per project) with incremental vacuum.

use rusqlite::{params, Connection};
use std::path::Path;

pub const RETAIN_DAYS: i64 = 30;
pub const RETAIN_PER_PROJECT: i64 = 20_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    session TEXT PRIMARY KEY,
    vendor TEXT NOT NULL,
    label TEXT NOT NULL,
    project TEXT NOT NULL,
    agent_pid INTEGER,
    external_id TEXT,
    wake TEXT NOT NULL,
    wake_path TEXT,
    registered_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_project ON sessions(project, label);
CREATE INDEX IF NOT EXISTS sessions_ext ON sessions(external_id);
CREATE INDEX IF NOT EXISTS sessions_pid ON sessions(agent_pid);
CREATE INDEX IF NOT EXISTS sessions_wake_path ON sessions(wake_path);

CREATE TABLE IF NOT EXISTS rooms (
    room TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    topic TEXT,
    members_key TEXT,
    created_at INTEGER NOT NULL,
    last_ts INTEGER NOT NULL,
    agent_turns INTEGER NOT NULL DEFAULT 0,
    paused INTEGER NOT NULL DEFAULT 0,
    closed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS rooms_project ON rooms(project, last_ts);

CREATE TABLE IF NOT EXISTS room_members (
    room TEXT NOT NULL,
    session TEXT NOT NULL,
    label TEXT NOT NULL,
    closed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (room, session)
);
CREATE INDEX IF NOT EXISTS room_members_session ON room_members(session);

CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    room TEXT NOT NULL,
    project TEXT NOT NULL,
    from_session TEXT NOT NULL,
    from_label TEXT NOT NULL,
    from_vendor TEXT NOT NULL,
    body TEXT NOT NULL,
    body_hash TEXT NOT NULL,
    in_reply_to INTEGER,
    expects_reply INTEGER NOT NULL,
    kind TEXT NOT NULL,
    depth INTEGER NOT NULL DEFAULT 0,
    ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_room ON messages(room, id);
CREATE INDEX IF NOT EXISTS messages_project ON messages(project, id);
CREATE INDEX IF NOT EXISTS messages_echo ON messages(from_session, body_hash, ts);
CREATE INDEX IF NOT EXISTS messages_ts ON messages(ts);

CREATE TABLE IF NOT EXISTS deliveries (
    msg_id INTEGER NOT NULL,
    session TEXT NOT NULL,
    from_session TEXT NOT NULL,
    label TEXT NOT NULL,
    state TEXT NOT NULL,
    note TEXT,
    woke_at INTEGER,
    PRIMARY KEY (msg_id, session)
);
CREATE INDEX IF NOT EXISTS deliveries_session ON deliveries(session, msg_id);
CREATE INDEX IF NOT EXISTS deliveries_rate ON deliveries(from_session, session, woke_at);

CREATE TABLE IF NOT EXISTS cursors (
    session TEXT PRIMARY KEY,
    until INTEGER NOT NULL
);

-- Ended sessions whose conversation can come back under the same vendor id (see registry::remove).
CREATE TABLE IF NOT EXISTS retired (
    vendor TEXT NOT NULL,
    external_id TEXT NOT NULL,
    session TEXT NOT NULL,
    label TEXT NOT NULL,
    PRIMARY KEY (vendor, external_id)
);

-- Cross-machine relay (shared projects): message uids, stream cursors, pinned sender keys.
CREATE TABLE IF NOT EXISTS relay_msgs (
    uid TEXT PRIMARY KEY,
    msg_id INTEGER NOT NULL,
    project TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS relay_msgs_msg ON relay_msgs(msg_id);
CREATE TABLE IF NOT EXISTS relay_cursors (
    gateway TEXT PRIMARY KEY,
    cursor INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_keys (
    gateway TEXT NOT NULL,
    principal TEXT NOT NULL,
    key TEXT NOT NULL,
    PRIMARY KEY (gateway, principal)
);
-- Inbound relay events per remote principal ('msg' | 'room'), for its rate and new-room caps.
CREATE TABLE IF NOT EXISTS relay_rate (
    principal TEXT NOT NULL,
    kind TEXT NOT NULL,
    ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS relay_rate_p ON relay_rate(principal, kind, ts);
";

/// Serialise a unit enum to its serde name (`Vendor::ClaudeCode` → `claude-code`).
pub(crate) fn enum_str<T: serde::Serialize>(t: T) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub(crate) fn enum_from<T: serde::de::DeserializeOwned>(s: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(s.into())).ok()
}

/// Open (creating if needed) the daemon database with crash-safe pragmas and the schema.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    // auto_vacuum only takes effect before the first table exists; harmless afterwards.
    conn.execute_batch(
        "PRAGMA auto_vacuum=INCREMENTAL;
         PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=OFF;
         PRAGMA busy_timeout=2000;",
    )?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// Drop messages older than [`RETAIN_DAYS`] and beyond [`RETAIN_PER_PROJECT`] per project, their
/// deliveries, and rooms left empty and stale; then hand freed pages back to the OS.
/// Returns the number of messages deleted.
pub fn retain(conn: &mut Connection, now: i64) -> rusqlite::Result<usize> {
    let cutoff = now - RETAIN_DAYS * 86_400;
    let tx = conn.transaction()?;
    let mut n = tx.execute("DELETE FROM messages WHERE ts < ?1", params![cutoff])?;
    let projects: Vec<String> = {
        let mut st =
            tx.prepare("SELECT project FROM messages GROUP BY project HAVING COUNT(*) > ?1")?;
        let rows = st.query_map(params![RETAIN_PER_PROJECT], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for p in projects {
        n += tx.execute(
            "DELETE FROM messages WHERE project = ?1 AND id <= (
                SELECT id FROM messages WHERE project = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
            params![p, RETAIN_PER_PROJECT],
        )?;
    }
    if n > 0 {
        tx.execute(
            "DELETE FROM deliveries WHERE msg_id NOT IN (SELECT id FROM messages)",
            [],
        )?;
        tx.execute(
            "DELETE FROM relay_msgs WHERE msg_id NOT IN (SELECT id FROM messages)",
            [],
        )?;
    }
    tx.execute(
        "DELETE FROM rooms WHERE last_ts < ?1 AND room NOT IN (SELECT DISTINCT room FROM messages)",
        params![cutoff],
    )?;
    tx.execute(
        "DELETE FROM room_members WHERE room NOT IN (SELECT room FROM rooms)",
        [],
    )?;
    // A retired session is kept for its rooms; once they are gone, so is the reason.
    tx.execute(
        "DELETE FROM retired WHERE session NOT IN (SELECT session FROM room_members)",
        [],
    )?;
    tx.execute(
        "DELETE FROM cursors WHERE session NOT IN (SELECT session FROM sessions)
            AND session NOT IN (SELECT session FROM retired)",
        [],
    )?;
    tx.commit()?;
    if n > 0 {
        conn.execute_batch("PRAGMA incremental_vacuum;")?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(conn: &Connection, project: &str, ts: i64) {
        conn.execute(
            "INSERT INTO messages (room, project, from_session, from_label, from_vendor, body, body_hash,
                in_reply_to, expects_reply, kind, ts) VALUES ('r', ?1, 's', 'l', 'codex', 'b', 'h', NULL, 1, 'normal', ?2)",
            params![project, ts],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO deliveries (msg_id, session, from_session, label, state) VALUES (?1, 'x', 's', 'x', 'recorded')",
            params![id],
        )
        .unwrap();
    }

    #[test]
    fn wal_and_incremental_vacuum_are_on() {
        let t = tempfile::tempdir().unwrap();
        let c = open(&t.path().join("d.db")).unwrap();
        let mode: String = c
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let av: i64 = c.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(av, 2);
    }

    #[test]
    fn retention_drops_old_and_caps_per_project() {
        let t = tempfile::tempdir().unwrap();
        let mut c = open(&t.path().join("d.db")).unwrap();
        let now = 100 * 86_400;
        c.execute_batch("BEGIN").unwrap();
        insert(&c, "p", now - 31 * 86_400);
        for _ in 0..(RETAIN_PER_PROJECT + 5) {
            insert(&c, "p", now);
        }
        insert(&c, "q", now);
        c.execute_batch("COMMIT").unwrap();
        let n = retain(&mut c, now).unwrap();
        assert_eq!(n, 6);
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM messages WHERE project='p'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, RETAIN_PER_PROJECT);
        let orphans: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM deliveries WHERE msg_id NOT IN (SELECT id FROM messages)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);
    }
}
