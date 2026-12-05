//! Session registry: register / whoami / presence / labels, with lazy liveness.
//!
//! A session is an identity (`s_<ulid>`); its label is only a display name, unique among one
//! project's live sessions and its away sessions that are still room members, and ending in the
//! project's name (`claude-marrow`, `claude-opus-5.5-headmaster-marrow`). Liveness is checked lazily with `kill(pid, 0)` whenever a session is
//! looked up; dead sessions are removed on access (plus a periodic sweep driven by the server).

use crate::db::{enum_from, enum_str};
use crate::protocol::{SessionInfo, Vendor, WakeAddress};
use rusqlite::{params, Connection, OptionalExtension, Row};

/// Sessions registered without a pid are considered gone after this long without a refresh.
pub const PIDLESS_TTL_SECS: i64 = 24 * 3600;

fn default_prefix(v: Vendor) -> &'static str {
    match v {
        Vendor::ClaudeCode => "claude",
        Vendor::Codex => "codex",
        Vendor::Opencode => "opencode",
        Vendor::Cursor => "cursor",
        Vendor::Gemini => "gemini",
        Vendor::Human => "person",
        Vendor::Other => "agent",
    }
}

/// Is this pid a running process? (`kill(pid, 0)`: success or EPERM means it exists.)
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if p <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs only the existence/permission check, it delivers nothing.
    let r = unsafe { libc::kill(p, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
pub fn pid_alive(_pid: u32) -> bool {
    true
}

/// One process of this vendor hosts many conversations at once, and outlives each of them: every
/// Codex thread runs inside a shared `codex app-server`, every opencode session inside one
/// opencode server. Its pid therefore names no session and proves none alive. Claude Code is the
/// opposite: one process, one conversation.
fn shares_a_process(v: Vendor) -> bool {
    matches!(v, Vendor::Codex | Vendor::Opencode)
}

/// A Codex session that can be pushed into is also checked against the threads its app-server
/// has loaded ([`codex_threads`], driven by the server): that is what ends it when its window
/// closes. Here its pid can only prove it dead.
pub fn is_alive(s: &SessionInfo, now: i64) -> bool {
    let fresh = now - s.last_seen < PIDLESS_TTL_SECS;
    match s.agent_pid {
        Some(pid) if shares_a_process(s.vendor) => fresh && pid_alive(pid),
        Some(pid) => pid_alive(pid),
        None => fresh,
    }
}

const COLS: &str =
    "session, vendor, label, project, agent_pid, external_id, wake, registered_at, last_seen";

fn row(r: &Row) -> rusqlite::Result<SessionInfo> {
    let vendor: String = r.get(1)?;
    let wake: String = r.get(6)?;
    Ok(SessionInfo {
        session: r.get(0)?,
        vendor: enum_from(&vendor).unwrap_or(Vendor::Other),
        label: r.get(2)?,
        project: r.get(3)?,
        agent_pid: r.get(4)?,
        external_id: r.get(5)?,
        wake: serde_json::from_str(&wake).unwrap_or(WakeAddress::HookOnly),
        registered_at: r.get(7)?,
        last_seen: r.get(8)?,
    })
}

fn one(
    conn: &Connection,
    filter: &str,
    p: impl rusqlite::Params,
) -> rusqlite::Result<Option<SessionInfo>> {
    conn.query_row(
        &format!("SELECT {COLS} FROM sessions WHERE {filter} LIMIT 1"),
        p,
        row,
    )
    .optional()
}

pub fn get(conn: &Connection, session: &str) -> rusqlite::Result<Option<SessionInfo>> {
    one(conn, "session = ?1", params![session])
}

/// End a session. One whose vendor gave it an id can come back as the same conversation (a Codex
/// thread reopened, `claude --resume`): it is retired instead of forgotten. [`register`] gives it
/// the same session id back, so it is still in its rooms and its unread mail is still its own.
/// Being away closes nothing: a room it had open stays open for its return, and what is said
/// there meanwhile is recorded for it (see `Daemon::send`). Any other session is forgotten
/// everywhere except message history.
pub fn remove(conn: &Connection, session: &str) -> rusqlite::Result<()> {
    let retired = conn.execute(
        "INSERT OR REPLACE INTO retired (vendor, external_id, session, label)
         SELECT vendor, external_id, session, label FROM sessions
         WHERE session = ?1 AND external_id IS NOT NULL AND session NOT LIKE 's\\_rm\\_%' ESCAPE '\\'",
        params![session],
    )?;
    conn.execute("DELETE FROM sessions WHERE session = ?1", params![session])?;
    if retired > 0 {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM room_members WHERE session = ?1",
        params![session],
    )?;
    conn.execute("DELETE FROM cursors WHERE session = ?1", params![session])?;
    Ok(())
}

/// `Some(session)` if it exists and is alive; a dead one is removed on the spot.
pub fn live(
    conn: &Connection,
    s: Option<SessionInfo>,
    now: i64,
) -> rusqlite::Result<Option<SessionInfo>> {
    match s {
        Some(s) if is_alive(&s, now) => Ok(Some(s)),
        Some(s) => {
            remove(conn, &s.session)?;
            Ok(None)
        }
        None => Ok(None),
    }
}

/// Live sessions of a project, by label. Removes the dead ones it finds.
pub fn presence(conn: &Connection, project: &str, now: i64) -> rusqlite::Result<Vec<SessionInfo>> {
    let all: Vec<SessionInfo> = {
        let mut st = conn.prepare(&format!(
            "SELECT {COLS} FROM sessions WHERE project = ?1 ORDER BY label"
        ))?;
        let rows = st.query_map(params![project], row)?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut out = Vec::with_capacity(all.len());
    for s in all {
        if let Some(s) = live(conn, Some(s), now)? {
            out.push(s);
        }
    }
    Ok(out)
}

/// Remove every dead session. Returns how many were removed.
pub fn sweep(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    let all: Vec<SessionInfo> = {
        let mut st = conn.prepare(&format!("SELECT {COLS} FROM sessions"))?;
        let rows = st.query_map([], row)?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut n = 0;
    for s in all {
        if !is_alive(&s, now) {
            remove(conn, &s.session)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Every session pushed through a Codex app-server, as (session, socket, thread id).
pub fn codex_threads(conn: &Connection) -> rusqlite::Result<Vec<(String, String, String)>> {
    let mut st = conn.prepare(&format!(
        "SELECT {COLS} FROM sessions WHERE vendor = 'codex'"
    ))?;
    let rows = st.query_map([], row)?;
    let all = rows.collect::<rusqlite::Result<Vec<SessionInfo>>>()?;
    Ok(all
        .into_iter()
        .filter_map(|s| match s.wake {
            WakeAddress::CodexAppServer { socket, thread_id } => {
                Some((s.session, socket, thread_id))
            }
            _ => None,
        })
        .collect())
}

/// Local sessions (remote relay participants don't keep the daemon alive).
pub fn count(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE session NOT LIKE 's\\_rm\\_%' ESCAPE '\\'",
        [],
        |r| r.get(0),
    )
}

pub fn by_label(
    conn: &Connection,
    project: &str,
    label: &str,
    now: i64,
) -> rusqlite::Result<Option<SessionInfo>> {
    let s = one(
        conn,
        "project = ?1 AND label = ?2 COLLATE NOCASE",
        params![project, label],
    )?;
    live(conn, s, now)
}

fn wake_path(w: &WakeAddress) -> Option<String> {
    match w {
        // Only the Claude inbox socket is per-session; Codex/opencode endpoints are shared.
        WakeAddress::ClaudeSocket { path, .. } => Some(path.clone()),
        _ => None,
    }
}

/// Lowercase, everything outside `[a-z0-9.-]` becomes a dash, dashes collapsed, ends trimmed.
fn norm(s: &str) -> String {
    let mapped: String = s
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' => c,
            _ => '-',
        })
        .collect();
    let parts: Vec<&str> = mapped.split('-').filter(|p| !p.is_empty()).collect();
    parts.join("-").trim_matches(['-', '.']).to_string()
}

/// The project part of a label: the directory name, at most 24 chars.
fn project_slug(project: &str) -> String {
    let name = std::path::Path::new(project)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slug: String = norm(&name).chars().take(24).collect();
    slug.trim_matches(['-', '.']).to_string()
}

const MAX_LABEL: usize = 64;

/// `{prefix}-{mid}-{slug}`, skipping empty parts; `mid` is cut so the whole fits `MAX_LABEL`.
fn compose(prefix: &str, mid: &str, slug: &str) -> String {
    let fixed = prefix.len() + slug.len() + 2;
    let mid: String = mid.chars().take(MAX_LABEL.saturating_sub(fixed)).collect();
    let parts = [prefix, mid.trim_matches(['-', '.']), slug];
    let parts: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    parts.join("-")
}

/// A label an agent may ask for, as `{vendor}-{what it asked}-{project}`: no reserved words, no
/// address syntax; the vendor prefix and project suffix are added unless already there.
fn clean_label(l: &str, prefix: &str, slug: &str) -> Option<String> {
    let lower = l.trim().to_lowercase();
    let reserved = lower == "all" || lower == "human" || lower == "marrowd";
    if reserved || lower.starts_with("s_") || l.contains(':') || l.contains('/') {
        return None;
    }
    let n = norm(l);
    let mut mid = n.as_str();
    if mid == prefix {
        mid = "";
    } else if let Some(rest) = mid.strip_prefix(prefix).and_then(|r| r.strip_prefix('-')) {
        mid = rest;
    }
    if mid == slug {
        mid = "";
    } else if let Some(rest) = mid.strip_suffix(slug).and_then(|r| r.strip_suffix('-')) {
        mid = rest;
    }
    (!mid.is_empty()).then(|| compose(prefix, mid, slug))
}

/// First free label among the project's sessions (live, or away from a room): `base`, else
/// `<base>-2`, `-3`…
fn pick_label(taken: &[String], base: String) -> String {
    let free = |l: &str| !taken.iter().any(|t| t.eq_ignore_ascii_case(l));
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|l| free(l))
        .unwrap_or(base)
}

pub struct RegisterArgs {
    pub vendor: Vendor,
    pub project: String,
    pub label: Option<String>,
    pub agent_pid: Option<u32>,
    pub external_id: Option<String>,
    pub wake: WakeAddress,
}

/// Register or refresh. The same session is found by wake path, then (vendor, external_id), then
/// (vendor, agent_pid) — so a re-register after `/clear` keeps its identity and label.
///
/// Where one process hosts many conversations (Codex) the pid step would hand a new thread the
/// session of whichever thread registered before it. There the external id (the thread id) is
/// the identity: a pid only finds the session of a caller that has no thread id, and never one
/// that belongs to a thread.
pub fn register(conn: &mut Connection, a: RegisterArgs, now: i64) -> rusqlite::Result<SessionInfo> {
    let tx = conn.transaction()?;
    let wp = wake_path(&a.wake);
    let vendor = enum_str(a.vendor);
    let mut existing = None;
    if let Some(p) = &wp {
        existing = one(&tx, "wake_path = ?1", params![p])?;
    }
    if existing.is_none() {
        if let Some(e) = &a.external_id {
            existing = one(&tx, "vendor = ?1 AND external_id = ?2", params![vendor, e])?;
        }
    }
    if existing.is_none() {
        let by_pid = match (shares_a_process(a.vendor), &a.external_id) {
            (false, _) => Some("vendor = ?1 AND agent_pid = ?2"),
            (true, None) => Some("vendor = ?1 AND agent_pid = ?2 AND external_id IS NULL"),
            (true, Some(_)) => None,
        };
        if let (Some(by_pid), Some(pid)) = (by_pid, a.agent_pid) {
            existing = one(&tx, by_pid, params![vendor, pid])?;
        }
    }
    // A conversation that ended and is back: the (session, label) it was retired with.
    let back: Option<(String, String)> = match (&existing, &a.external_id) {
        (None, Some(e)) => tx
            .query_row(
                "SELECT session, label FROM retired WHERE vendor = ?1 AND external_id = ?2",
                params![vendor, e],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
        _ => None,
    };
    // A project change is a new identity in that project's namespace; keep the id, re-label.
    let mut taken: Vec<String> = presence(&tx, &a.project, now)?
        .into_iter()
        .filter(|s| {
            existing
                .as_ref()
                .map(|e| e.session != s.session)
                .unwrap_or(true)
        })
        .map(|s| s.label)
        .collect();
    // A live session keeps its label unless another live one holds it: the labels reserved
    // below only limit new picks, or it would be renamed in the middle of a conversation.
    let unrivalled = existing
        .as_ref()
        .is_some_and(|e| !taken.iter().any(|t| t.eq_ignore_ascii_case(&e.label)));
    // A member that is away is still known by its label in its rooms here: a newcomer taking it
    // would get the mail addressed to it, and it would come back renamed.
    {
        let me = existing
            .as_ref()
            .map(|e| &e.session)
            .or(back.as_ref().map(|b| &b.0));
        let mut st = tx.prepare(
            "SELECT label FROM retired WHERE session IS NOT ?2 AND session IN
                (SELECT m.session FROM room_members m JOIN rooms r ON r.room = m.room
                 WHERE r.project = ?1
                   AND EXISTS (SELECT 1 FROM messages x WHERE x.room = r.room AND x.ts >= ?3))",
        )?;
        // Only while its conversation is live (a message in the last hour): an answer may still be
        // addressed to it. Held for the rooms' whole retention, new windows would climb day by day.
        let rows = st.query_map(params![a.project, me, now - 3600], |r| r.get(0))?;
        for l in rows {
            taken.push(l?);
        }
    }
    let (prefix, slug) = (default_prefix(a.vendor), project_slug(&a.project));
    let asked = a
        .label
        .as_deref()
        .and_then(|l| clean_label(l, prefix, &slug));
    let keep = existing
        .as_ref()
        .filter(|e| {
            let same = asked
                .as_ref()
                .is_none_or(|l| l.eq_ignore_ascii_case(&e.label));
            e.project == a.project && same && unrivalled
        })
        .map(|e| e.label.clone());
    let (back_session, back_label) = back.unzip();
    // Its old label names its old project; elsewhere it is labelled afresh.
    // A numbered label (`codex-marrow-4`) is this project's too.
    let back_label = back_label.filter(|l: &String| {
        let base = match l.rsplit_once('-') {
            Some((b, n)) if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => b,
            _ => l.as_str(),
        };
        l.ends_with(&slug) || base.ends_with(&slug)
    });
    let label = keep.unwrap_or_else(|| {
        let fresh = || back_label.unwrap_or_else(|| compose(prefix, "", &slug));
        pick_label(&taken, asked.unwrap_or_else(fresh))
    });
    let wake = serde_json::to_string(&a.wake).unwrap_or_else(|_| "{\"kind\":\"hook-only\"}".into());
    let (session, registered_at) = match (&existing, &back_session) {
        (Some(e), _) => (e.session.clone(), e.registered_at),
        (None, Some(s)) => (s.clone(), now),
        (None, None) => (format!("s_{}", ulid::Ulid::new()), now),
    };
    // Back from retirement, or found dead above and retired a moment ago by `presence`.
    tx.execute("DELETE FROM retired WHERE session = ?1", params![session])?;
    tx.execute(
        "INSERT INTO sessions (session, vendor, label, project, agent_pid, external_id, wake, wake_path, registered_at, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(session) DO UPDATE SET vendor=?2, label=?3, project=?4, agent_pid=?5,
            external_id=?6, wake=?7, wake_path=?8, last_seen=?10",
        params![session, vendor, label, a.project, a.agent_pid, a.external_id, wake, wp, registered_at, now],
    )?;
    tx.execute(
        "UPDATE room_members SET label = ?2 WHERE session = ?1",
        params![session, label],
    )?;
    let info = get(&tx, &session)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    tx.commit()?;
    Ok(info)
}

pub fn touch(conn: &Connection, session: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE sessions SET last_seen = ?2 WHERE session = ?1",
        params![session, now],
    )?;
    Ok(())
}

/// Resolve the caller, in this exact order: `wake_path`, then `external_id`, then each of
/// `ancestor_pids` (nearest first) as an `agent_pid`. Only live sessions match.
///
/// A Codex thread's session (or an opencode session's) is found by its vendor id alone. Its
/// `agent_pid` is the server every other conversation of that vendor also runs in, so matching
/// on it would let one conversation read and speak as another.
pub fn whoami(
    conn: &Connection,
    wake_path: Option<&str>,
    external_id: Option<&str>,
    ancestor_pids: &[u32],
    now: i64,
) -> rusqlite::Result<Option<SessionInfo>> {
    if let Some(p) = wake_path.filter(|p| !p.is_empty()) {
        if let Some(s) = live(conn, one(conn, "wake_path = ?1", params![p])?, now)? {
            return Ok(Some(s));
        }
    }
    if let Some(e) = external_id.filter(|e| !e.is_empty()) {
        if let Some(s) = live(conn, one(conn, "external_id = ?1", params![e])?, now)? {
            return Ok(Some(s));
        }
    }
    for pid in ancestor_pids {
        let s = one(
            conn,
            "agent_pid = ?1 AND NOT (vendor IN ('codex', 'opencode') AND external_id IS NOT NULL)
             ORDER BY last_seen DESC",
            params![pid],
        )?;
        if let Some(s) = live(conn, s, now)? {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(vendor: Vendor, ext: Option<&str>, pid: Option<u32>) -> RegisterArgs {
        RegisterArgs {
            vendor,
            project: "/p".into(),
            label: None,
            agent_pid: pid,
            external_id: ext.map(Into::into),
            wake: WakeAddress::HookOnly,
        }
    }

    fn db() -> (tempfile::TempDir, Connection) {
        let t = tempfile::tempdir().unwrap();
        let c = crate::db::open(&t.path().join("d.db")).unwrap();
        (t, c)
    }

    /// A label reserved for an away member (a 1.0.2 newcomer took it before labels were
    /// reserved) stops new picks only: the live session that holds it is not renamed.
    #[test]
    fn a_live_session_keeps_a_label_an_away_member_also_holds() {
        let (_t, mut c) = db();
        let mut named = args(Vendor::Codex, Some("Y"), None);
        named.label = Some("headmaster".into());
        let y = register(&mut c, named, 10).unwrap();
        c.execute_batch(
            "INSERT INTO rooms (room, project, created_at, last_ts) VALUES ('r_1', '/p', 1, 1);
             INSERT INTO room_members (room, session, label) VALUES ('r_1', 's_x', 'codex-headmaster-p');
             INSERT INTO retired VALUES ('codex', 'X', 's_x', 'codex-headmaster-p');",
        )
        .unwrap();
        let again = register(&mut c, args(Vendor::Codex, Some("Y"), None), 20).unwrap();
        assert_eq!((&again.session, &again.label), (&y.session, &y.label));
        let mut same = args(Vendor::Codex, Some("Y"), None);
        same.label = Some("headmaster".into());
        assert_eq!(register(&mut c, same, 20).unwrap().label, y.label);
        let new = register(&mut c, args(Vendor::Codex, Some("Z"), None), 20).unwrap();
        assert_eq!(new.label, "codex-p");
        let mut dup = args(Vendor::Codex, Some("Z"), None);
        dup.label = Some("headmaster".into());
        assert_eq!(
            register(&mut c, dup, 30).unwrap().label,
            "codex-headmaster-p-2"
        );
    }

    #[test]
    fn labels_are_unique_and_registration_idempotent() {
        let (_t, mut c) = db();
        let a = register(&mut c, args(Vendor::ClaudeCode, Some("A"), None), 10).unwrap();
        let b = register(&mut c, args(Vendor::ClaudeCode, Some("B"), None), 10).unwrap();
        let b3 = register(&mut c, args(Vendor::ClaudeCode, Some("C"), None), 10).unwrap();
        let x = register(&mut c, args(Vendor::Codex, Some("X"), None), 10).unwrap();
        assert_eq!(
            [&a.label, &b.label, &b3.label, &x.label],
            ["claude-p", "claude-p-2", "claude-p-3", "codex-p"]
        );
        let a2 = register(&mut c, args(Vendor::ClaudeCode, Some("A"), None), 20).unwrap();
        assert_eq!(
            (a2.session, a2.label, a2.registered_at, a2.last_seen),
            (a.session.clone(), a.label, 10, 20)
        );
        // Asking for a name re-labels the same session; a plain re-register then keeps it.
        let mut named = args(Vendor::ClaudeCode, Some("A"), None);
        named.label = Some("headmaster".into());
        let n = register(&mut c, named, 30).unwrap();
        assert_eq!(
            (n.session.as_str(), n.label.as_str()),
            (a.session.as_str(), "claude-headmaster-p")
        );
        let kept = register(&mut c, args(Vendor::ClaudeCode, Some("A"), None), 40).unwrap();
        assert_eq!(kept.label, "claude-headmaster-p");
        let mut asked = args(Vendor::Codex, Some("Y"), None);
        asked.label = Some("headmaster".into());
        assert_eq!(
            register(&mut c, asked, 10).unwrap().label,
            "codex-headmaster-p"
        );
        let mut dup = args(Vendor::ClaudeCode, Some("D"), None);
        dup.label = Some("headmaster".into());
        assert_eq!(
            register(&mut c, dup, 10).unwrap().label,
            "claude-headmaster-p-2"
        );
        let mut bad = args(Vendor::Codex, Some("Z"), None);
        bad.label = Some("all".into());
        assert_eq!(register(&mut c, bad, 10).unwrap().label, "codex-p-2");
    }

    #[test]
    fn labels_carry_vendor_and_project() {
        assert_eq!(project_slug("/x/Marrow"), "marrow");
        assert_eq!(project_slug("/x/My  Cool_App!"), "my-cool-app");
        assert_eq!(project_slug(&format!("/x/{}", "a".repeat(40))).len(), 24);
        let c = |l: &str| clean_label(l, "claude", "marrow");
        assert_eq!(
            c("Opus 5.5 Headmaster").as_deref(),
            Some("claude-opus-5.5-headmaster-marrow")
        );
        // Already prefixed and/or suffixed: nothing is doubled.
        for l in [
            "claude-opus-5.5-headmaster-marrow",
            "claude-opus-5.5-headmaster",
            "opus-5.5-headmaster-marrow",
        ] {
            assert_eq!(c(l).as_deref(), Some("claude-opus-5.5-headmaster-marrow"));
        }
        for bad in [
            "all",
            "Human",
            "marrowd",
            "s_123",
            "a:b",
            "a/b",
            "  ",
            "claude-marrow",
        ] {
            assert_eq!(c(bad), None, "{bad}");
        }
        // The middle gives way; vendor and project survive the 64-char cap.
        let long = c(&"x".repeat(200)).unwrap();
        assert_eq!(long.len(), 64);
        assert!(long.starts_with("claude-x") && long.ends_with("x-marrow"));
        // A project with no usable name leaves just the vendor.
        assert_eq!(compose("claude", "", &project_slug("/")), "claude");
    }

    /// Every Codex thread registers from under the one shared app-server pid. Each is its own
    /// session, and a caller that is not a known thread never resolves to one.
    #[cfg(unix)]
    #[test]
    fn codex_threads_under_one_app_server_pid_are_separate_sessions() {
        let (_t, mut c) = db();
        let app_server = std::process::id();
        let a = register(&mut c, args(Vendor::Codex, Some("A"), Some(app_server)), 1).unwrap();
        let b = register(&mut c, args(Vendor::Codex, Some("B"), Some(app_server)), 2).unwrap();
        assert_ne!(a.session, b.session);
        assert_eq!([&*a.label, &*b.label], ["codex-p", "codex-p-2"]);
        // A's row is untouched: B did not take it over.
        let kept = get(&c, &a.session).unwrap().unwrap();
        assert_eq!(kept.external_id.as_deref(), Some("A"));
        // Re-registering a thread refreshes its own session.
        let a2 = register(&mut c, args(Vendor::Codex, Some("A"), Some(app_server)), 3).unwrap();
        assert_eq!((a2.session, a2.label), (a.session.clone(), a.label));

        let who = |c: &Connection, ext| whoami(c, None, ext, &[app_server], 4).unwrap();
        assert_eq!(who(&c, Some("A")).unwrap().session, a.session);
        assert_eq!(who(&c, Some("B")).unwrap().session, b.session);
        // A thread that has not registered, or a caller with no thread id, is nobody: the
        // shared pid must not make it the most recent thread.
        assert!(who(&c, Some("C")).is_none());
        assert!(who(&c, None).is_none());

        // A caller with no thread id gets one session of its own per app-server, and keeps it.
        let anon = register(&mut c, args(Vendor::Codex, None, Some(app_server)), 5).unwrap();
        assert!(anon.session != a.session && anon.session != b.session);
        assert_eq!(who(&c, None).unwrap().session, anon.session);
        let again = register(&mut c, args(Vendor::Codex, None, Some(app_server)), 6).unwrap();
        assert_eq!(again.session, anon.session);
    }

    /// The same hijack Codex had, one vendor over: every session of one opencode server
    /// registers from under that server's pid.
    #[cfg(unix)]
    #[test]
    fn opencode_sessions_under_one_server_pid_are_separate_sessions() {
        let (_t, mut c) = db();
        let server = std::process::id();
        let oc = |c: &mut Connection, ext, t| {
            register(c, args(Vendor::Opencode, ext, Some(server)), t).unwrap()
        };
        let (a, b) = (oc(&mut c, Some("ses_a"), 1), oc(&mut c, Some("ses_b"), 2));
        assert_ne!(a.session, b.session, "B must not take A's session over");
        assert_eq!(
            get(&c, &a.session).unwrap().unwrap().external_id.as_deref(),
            Some("ses_a")
        );
        let who = |c: &Connection, ext| whoami(c, None, ext, &[server], 3).unwrap();
        assert_eq!(who(&c, Some("ses_a")).unwrap().session, a.session);
        assert!(who(&c, Some("ses_c")).is_none() && who(&c, None).is_none());
        // An opencode that names no session keeps the one session per server it always had.
        let anon = oc(&mut c, None, 4);
        assert!(anon.session != a.session && anon.session != b.session);
        assert_eq!(who(&c, None).unwrap().session, anon.session);
        assert_eq!(oc(&mut c, None, 5).session, anon.session);
        // The shared pid outlives every session, so it cannot keep one alive for ever.
        assert!(!is_alive(&a, PIDLESS_TTL_SECS + 2));
    }

    /// A Codex thread reopened, or `claude --resume`: the vendor id is the same, so the session is.
    #[test]
    fn a_conversation_that_comes_back_keeps_its_numbered_label() {
        // Seen live: codex-marrow-4 came back as codex-marrow-2 because a lower number was free.
        let (_t, mut c) = db();
        register(&mut c, args(Vendor::Codex, Some("first"), None), 1).unwrap();
        let a = register(&mut c, args(Vendor::Codex, Some("A"), None), 1).unwrap();
        let b = register(&mut c, args(Vendor::Codex, Some("B"), None), 1).unwrap();
        assert_eq!((&*a.label, &*b.label), ("codex-p-2", "codex-p-3"));
        remove(&c, &a.session).unwrap();
        remove(&c, &b.session).unwrap();
        let back = register(&mut c, args(Vendor::Codex, Some("B"), None), 2).unwrap();
        assert_eq!((&back.session, &*back.label), (&b.session, "codex-p-3"));
    }

    #[test]
    fn a_conversation_that_comes_back_is_the_same_session() {
        let (_t, mut c) = db();
        register(&mut c, args(Vendor::Codex, Some("other"), None), 1).unwrap();
        let a = register(&mut c, args(Vendor::Codex, Some("A"), None), 1).unwrap();
        assert_eq!(a.label, "codex-p-2");
        c.execute_batch(&format!(
            "INSERT INTO room_members (room, session, label) VALUES ('r_1', '{0}', 'codex-p-2');
             INSERT INTO cursors (session, until) VALUES ('{0}', 7);",
            a.session
        ))
        .unwrap();
        let member = |c: &Connection| -> Option<i64> {
            c.query_row(
                "SELECT closed FROM room_members WHERE room = 'r_1'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
        };

        // Gone: not addressable. Its membership is kept as it was: being away closes nothing.
        remove(&c, &a.session).unwrap();
        assert!(get(&c, &a.session).unwrap().is_none());
        assert_eq!(presence(&c, "/p", 2).unwrap().len(), 1);
        assert_eq!(member(&c), Some(0));

        // Back: the same id and label, still in its room, its read cursor intact.
        let back = register(&mut c, args(Vendor::Codex, Some("A"), None), 3).unwrap();
        assert_eq!((&back.session, &*back.label), (&a.session, "codex-p-2"));
        assert_eq!(member(&c), Some(0));
        let until: i64 = c
            .query_row(
                "SELECT until FROM cursors WHERE session = ?1",
                params![a.session],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(until, 7);
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM retired", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);

        // A session its vendor gave no id cannot be recognised again: it is forgotten.
        let anon = register(&mut c, args(Vendor::Other, None, None), 4).unwrap();
        c.execute(
            "INSERT INTO room_members (room, session, label) VALUES ('r_2', ?1, 'x')",
            params![anon.session],
        )
        .unwrap();
        remove(&c, &anon.session).unwrap();
        let rows: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM room_members WHERE room = 'r_2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// Its old row had expired but was not swept yet: registering finds it dead, retires it and
    /// brings it straight back. It must not be left both live and retired.
    #[test]
    fn a_session_back_before_the_sweep_is_not_left_retired() {
        let (_t, mut c) = db();
        let a = register(&mut c, args(Vendor::Codex, Some("A"), None), 0).unwrap();
        let late = PIDLESS_TTL_SECS + 1;
        let back = register(&mut c, args(Vendor::Codex, Some("A"), None), late).unwrap();
        assert_eq!((&back.session, &back.label), (&a.session, &a.label));
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM retired", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    /// The app-server pid never dies, so it cannot keep a Codex session alive on its own.
    #[cfg(unix)]
    #[test]
    fn a_live_app_server_pid_does_not_keep_a_codex_session_forever() {
        let (_t, mut c) = db();
        let me = std::process::id();
        let codex = register(&mut c, args(Vendor::Codex, Some("A"), Some(me)), 0).unwrap();
        let claude = register(&mut c, args(Vendor::ClaudeCode, Some("C"), Some(me)), 0).unwrap();
        assert!(is_alive(&codex, PIDLESS_TTL_SECS - 1));
        assert!(!is_alive(&codex, PIDLESS_TTL_SECS + 1));
        assert!(is_alive(&claude, PIDLESS_TTL_SECS + 1));
    }

    #[cfg(unix)]
    #[test]
    fn same_pid_new_external_id_keeps_identity() {
        let (_t, mut c) = db();
        let me = std::process::id();
        let a = register(&mut c, args(Vendor::ClaudeCode, Some("A"), Some(me)), 1).unwrap();
        let b = register(&mut c, args(Vendor::ClaudeCode, Some("A2"), Some(me)), 2).unwrap();
        assert_eq!(a.session, b.session);
        assert_eq!(b.external_id.as_deref(), Some("A2"));
    }

    #[cfg(unix)]
    #[test]
    fn whoami_order_and_dead_pid() {
        let (_t, mut c) = db();
        let me = std::process::id();
        let mut w = args(Vendor::ClaudeCode, Some("ext-claude"), Some(me));
        w.wake = WakeAddress::ClaudeSocket {
            path: "/tmp/c.sock".into(),
            token: None,
        };
        let claude = register(&mut c, w, 1).unwrap();
        let codex = register(&mut c, args(Vendor::Codex, Some("ext-codex"), None), 1).unwrap();
        // wake_path beats external_id
        let r = whoami(&c, Some("/tmp/c.sock"), Some("ext-codex"), &[], 2)
            .unwrap()
            .unwrap();
        assert_eq!(r.session, claude.session);
        // unknown wake_path falls through to external_id
        let r = whoami(&c, Some("/nope"), Some("ext-codex"), &[me], 2)
            .unwrap()
            .unwrap();
        assert_eq!(r.session, codex.session);
        // then ancestor pids, nearest first
        let r = whoami(&c, None, None, &[999_999_999, me], 2)
            .unwrap()
            .unwrap();
        assert_eq!(r.session, claude.session);
        assert!(whoami(&c, None, None, &[], 2).unwrap().is_none());

        // a dead agent pid never resolves and is swept from the registry
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let dead = register(&mut c, args(Vendor::Opencode, Some("oc"), Some(pid)), 1).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(whoami(&c, None, Some("oc"), &[], 2).unwrap().is_none());
        assert!(get(&c, &dead.session).unwrap().is_none());
    }

    #[test]
    fn pidless_sessions_expire() {
        let (_t, mut c) = db();
        register(&mut c, args(Vendor::Codex, Some("X"), None), 0).unwrap();
        assert_eq!(presence(&c, "/p", 10).unwrap().len(), 1);
        assert_eq!(sweep(&c, PIDLESS_TTL_SECS + 1).unwrap(), 1);
        assert_eq!(count(&c).unwrap(), 0);
    }
}
