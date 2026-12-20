//! Cross-machine relay for shared projects (a project with `.marrow/remote.toml`).
//!
//! While a shared project has live local sessions, marrowd keeps ONE outbound SSE stream to the
//! gateway (`GET /v1/relay/stream`), resuming from a persisted cursor. Each remote message is
//! injected through the normal [`Daemon::send`] path as if a participant named
//! `<principal>/<label>` had sent it, so the loop guard, delivery states and native wake all apply
//! unchanged (remote agents count toward the room's budget like local ones). Local sends in a
//! shared project are POSTed to the gateway by one outbound worker. No sessions, no traffic: the
//! stream closes when the project's last local session goes, and reconnects back off
//! exponentially with jitter. Nothing here runs on the accept loop.
//!
//! Integrity: outbound envelopes are signed with this install's Ed25519 key (the same
//! `$MARROW_HOME/keys/ed25519.key` the memory store signs with). A received envelope counts as
//! verified only when its signature checks out against the key pinned for that sender principal
//! on this gateway (trust on first use); anything else is delivered with an `[unverified sender]`
//! prefix so the agent can discount it.

use crate::protocol::*;
use crate::registry;
use crate::server::{now, Daemon};
use marrow_store::identity::{verify_bytes, Identity};
use marrow_store::sharing::secure_gateway;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// Session ids of remote participants. Never registered by a local agent (`s_` + ulid).
pub const PSEUDO_PREFIX: &str = "s_rm_";
const MAX_LINE: u64 = 512 * 1024;
const MAX_BODY: usize = 60 * 1024;
/// Over two heartbeats: a silent gateway is a dead connection.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BACKOFF_SECS: u64 = 60;
const OUTBOX: usize = 256;
const UNVERIFIED: &str = "[unverified sender] ";
/// New rooms one remote principal may open here per hour (each starts a fresh guard budget).
const MAX_REMOTE_ROOMS_PER_HOUR: u32 = 10;

/// `<project>/.marrow/remote.toml` (written by `marrow share`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Remote {
    pub url: String,
    pub space: String,
    #[serde(default)]
    pub token: Option<String>,
}

impl Remote {
    fn base(&self) -> &str {
        self.url.trim_end_matches('/')
    }
    /// Cursor / key-pin namespace: one per gateway space.
    fn gateway(&self) -> String {
        format!("{}|{}", self.base(), self.space)
    }
}

/// The project's gateway, if it is shared and the URL is safe (HTTPS, or plain HTTP on loopback).
pub fn remote_for(project: &str) -> Option<Remote> {
    let text = std::fs::read_to_string(Path::new(project).join(".marrow/remote.toml")).ok()?;
    let r: Remote = toml::from_str(&text).ok()?;
    secure_gateway(&r.url).then_some(r)
}

/// The relay envelope. Signed fields first; the gateway adds `from_principal`, `id`, `ts`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Wire {
    pub space: String,
    pub room: String,
    #[serde(default)]
    pub topic: Option<String>,
    pub from_label: String,
    #[serde(default)]
    pub to: Vec<String>,
    pub body: String,
    #[serde(default)]
    pub expects_reply: bool,
    #[serde(default)]
    pub close: bool,
    /// Globally unique message id (ulid): dedupe, echo suppression and reply threading.
    pub uid: String,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub sent_at: i64,
    /// Sent by a person (dashboard/CLI) on the sender's machine. Signed; honoured only from a
    /// verified sender, where it resets the loop guard like a local human message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub human: bool,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub sig: Option<String>,
    #[serde(default)]
    pub from_principal: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub ts: i64,
}

impl Wire {
    fn signed_bytes(&self) -> Vec<u8> {
        let mut fields = serde_json::json!([
            "marrow-relay/1",
            self.space,
            self.room,
            self.topic,
            self.from_label,
            self.to,
            self.body,
            self.expects_reply,
            self.close,
            self.uid,
            self.reply_to,
            self.sent_at
        ]);
        // Appended only when set, so envelopes from daemons that predate the flag still verify.
        if self.human {
            if let Some(a) = fields.as_array_mut() {
                a.push("human".into());
            }
        }
        serde_json::to_vec(&fields).unwrap_or_default()
    }

    pub fn sign(&mut self, id: &Identity) {
        self.key = Some(id.public_key_hex());
        self.sig = Some(id.sign_bytes(&self.signed_bytes()));
    }

    /// The hex public key, when the signature is valid for it.
    pub fn signer(&self) -> Option<String> {
        let key = self.key.as_deref()?;
        verify_bytes(&self.signed_bytes(), self.sig.as_deref()?, key).then(|| key.to_string())
    }
}

struct Outbound {
    remote: Remote,
    project: String,
    wire: Wire,
}

/// Relay bookkeeping owned by the daemon.
#[derive(Default)]
pub struct State {
    /// Shared projects with a running inbound stream → its status (for `Stats`).
    pullers: Mutex<HashMap<String, String>>,
    outbox: Mutex<Option<SyncSender<Outbound>>>,
    key: OnceLock<Option<Identity>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    pub fn status(&self) -> serde_json::Value {
        serde_json::json!(*lock(&self.pullers))
    }
}

/// This install's identity: the same `$MARROW_HOME/keys/ed25519.key` the memory store signs with.
fn signing_key() -> Option<Identity> {
    Identity::load_or_create_in(&crate::paths::marrow_home()).ok()
}

/// Remote names become part of a label: keep them short and free of address syntax.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
        .take(40)
        .collect()
}

fn valid_room(r: &str) -> bool {
    r.starts_with("r_") && r.len() <= 64 && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn jitter_ms(max: u64) -> u64 {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    n % max.max(1)
}

fn db(e: rusqlite::Error) -> String {
    format!("database: {e}")
}

impl Daemon {
    /// Outbound worker + inbound streams for shared projects that already have live sessions
    /// (the daemon restarted under running agents).
    pub(crate) fn relay_start(self: &Arc<Self>) {
        let (tx, rx) = sync_channel::<Outbound>(OUTBOX);
        let d = Arc::clone(self);
        if std::thread::Builder::new()
            .name("marrowd-relay-out".into())
            .spawn(move || d.outbound(rx))
            .is_ok()
        {
            *lock(&self.relay.outbox) = Some(tx);
        }
        let projects: Vec<String> = {
            let c = self.conn();
            let st = c.prepare(
                "SELECT DISTINCT project FROM sessions WHERE session NOT LIKE 's\\_rm\\_%' ESCAPE '\\'",
            );
            st.and_then(|mut st| {
                st.query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .unwrap_or_default()
        };
        for p in projects {
            self.relay_ensure(&p);
        }
    }

    /// Start the inbound stream for `project` if it is shared and none is running.
    pub(crate) fn relay_ensure(&self, project: &str) {
        if remote_for(project).is_none() {
            return;
        }
        let Some(me) = self.me.upgrade() else {
            return;
        };
        let mut p = lock(&self.relay.pullers);
        if p.contains_key(project) {
            return;
        }
        p.insert(project.into(), "connecting".into());
        let proj = project.to_string();
        let spawned = std::thread::Builder::new()
            .name("marrowd-relay-in".into())
            .spawn(move || me.puller(proj));
        if spawned.is_err() {
            p.remove(project);
        }
    }

    fn local_sessions(&self, project: &str) -> bool {
        registry::presence(&self.conn(), project, now())
            .map(|v| v.iter().any(|s| !s.session.starts_with(PSEUDO_PREFIX)))
            .unwrap_or(false)
    }

    fn set_status(&self, project: &str, s: String) {
        if let Some(v) = lock(&self.relay.pullers).get_mut(project) {
            *v = s;
        }
    }

    fn puller(self: Arc<Self>, project: String) {
        let mut backoff = 1u64;
        loop {
            let remote = {
                // Decide to stop under the pullers lock, so a concurrent `relay_ensure` either
                // sees us running or starts a fresh puller after we are gone.
                let mut p = lock(&self.relay.pullers);
                match remote_for(&project) {
                    Some(r) if self.local_sessions(&project) => r,
                    _ => {
                        p.remove(&project);
                        return;
                    }
                }
            };
            let wait = match self.pull(&project, &remote) {
                Ok(()) => 1,
                Err(e) => {
                    self.set_status(&project, format!("retrying in {backoff}s: {e}"));
                    let w = backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF_SECS);
                    w
                }
            };
            std::thread::sleep(Duration::from_millis(wait * 1000 + jitter_ms(wait * 500)));
        }
    }

    fn cursor(&self, gateway: &str) -> Option<i64> {
        self.conn()
            .query_row(
                "SELECT cursor FROM relay_cursors WHERE gateway = ?1",
                params![gateway],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    fn save_cursor(&self, gateway: &str, cursor: i64) {
        let _ = self.conn().execute(
            "INSERT INTO relay_cursors (gateway, cursor) VALUES (?1, ?2)
             ON CONFLICT(gateway) DO UPDATE SET cursor = MAX(cursor, ?2)",
            params![gateway, cursor],
        );
    }

    /// One SSE connection. `Ok` when it ended because the project has no local sessions left;
    /// `Err` on any failure (the caller backs off).
    fn pull(&self, project: &str, remote: &Remote) -> Result<(), String> {
        let gateway = remote.gateway();
        let mut url = format!("{}/v1/relay/stream?space={}", remote.base(), remote.space);
        if let Some(c) = self.cursor(&gateway) {
            url.push_str(&format!("&after={c}"));
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(READ_TIMEOUT)
            .build();
        let mut req = agent.get(&url).set("Accept", "text/event-stream");
        if let Some(t) = &remote.token {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        let resp = req.call().map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("gateway answered HTTP {code}"),
            e => e.to_string(),
        })?;
        self.set_status(project, "connected".into());
        let mut r = BufReader::new(resp.into_reader());
        let (mut event, mut data) = (String::new(), String::new());
        let mut me: Option<String> = None;
        loop {
            let mut line = String::new();
            let n = (&mut r)
                .take(MAX_LINE)
                .read_line(&mut line)
                .map_err(|e| format!("stream: {e}"))?;
            if n == 0 {
                return Err("stream closed by gateway".into());
            }
            if !line.ends_with('\n') {
                return Err("stream line too long".into());
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() || line.starts_with(':') {
                if !data.is_empty() {
                    self.on_event(project, remote, &gateway, &event, &data, &mut me);
                }
                event.clear();
                data.clear();
                if !self.local_sessions(project) {
                    return Ok(());
                }
            } else if let Some(v) = line.strip_prefix("event:") {
                event = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data.push_str(v.trim_start());
            }
        }
    }

    fn on_event(
        &self,
        project: &str,
        remote: &Remote,
        gateway: &str,
        event: &str,
        data: &str,
        me: &mut Option<String>,
    ) {
        if event == "hello" {
            let v: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
            *me = v["principal"].as_str().map(clean);
            if let (Some(c), None) = (v["cursor"].as_i64(), self.cursor(gateway)) {
                self.save_cursor(gateway, c);
            }
            return;
        }
        let Ok(w) = serde_json::from_str::<Wire>(data) else {
            return;
        };
        if let Err(e) = self.relay_in(project, remote, &w, me.as_deref()) {
            self.set_status(project, format!("connected; dropped #{}: {e}", w.id));
        }
        // Advance even past a bad envelope so one poison message can't wedge the stream.
        self.save_cursor(gateway, w.id);
    }

    /// Inject one remote envelope into the local store as a message from `<principal>/<label>`.
    pub(crate) fn relay_in(
        &self,
        project: &str,
        remote: &Remote,
        w: &Wire,
        me: Option<&str>,
    ) -> Result<(), String> {
        let t = now();
        let seen = self
            .conn()
            .query_row(
                "SELECT 1 FROM relay_msgs WHERE uid = ?1",
                params![w.uid],
                |_| Ok(()),
            )
            .optional()
            .map_err(db)?;
        if seen.is_some() {
            return Ok(()); // our own message coming back, or a replay
        }
        let (principal, label) = (clean(&w.from_principal), clean(&w.from_label));
        if w.space != remote.space
            || principal.is_empty()
            || label.is_empty()
            || w.uid.is_empty()
            || w.uid.len() > 64
            || !valid_room(&w.room)
            || w.body.trim().is_empty()
        {
            return Err("malformed envelope".into());
        }
        let verified = self.check_key(&remote.gateway(), &principal, w)?;
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(
            format!("{}\0{principal}\0{label}", remote.gateway()).as_bytes(),
        ));
        let pseudo = format!("{PSEUDO_PREFIX}{}", &digest[..16]);
        let (to, in_reply_to) = {
            let mut c = self.conn();
            let tx = c.transaction().map_err(db)?;
            let hook_only = serde_json::to_string(&WakeAddress::HookOnly).unwrap_or_default();
            tx.execute(
                "INSERT INTO sessions (session, vendor, label, project, agent_pid, external_id, wake,
                    wake_path, registered_at, last_seen)
                 VALUES (?1, 'other', ?2, ?3, NULL, NULL, ?4, NULL, ?5, ?5)
                 ON CONFLICT(session) DO UPDATE SET last_seen = ?5, project = ?3, label = ?2",
                params![pseudo, format!("{principal}/{label}"), project, hook_only, t],
            )
            .map_err(db)?;
            // Caps per remote principal, whatever labels it sends under: a teammate's agents may
            // not open rooms (each a fresh guard budget) or wake us without bound.
            let who = format!("{}\0{principal}", remote.gateway());
            tx.execute("DELETE FROM relay_rate WHERE ts < ?1", params![t - 3600])
                .map_err(db)?;
            let recent = |kind: &str, since: i64| -> Result<u32, String> {
                tx.query_row(
                    "SELECT COUNT(*) FROM relay_rate WHERE principal = ?1 AND kind = ?2 AND ts >= ?3",
                    params![who, kind, since],
                    |r| r.get(0),
                )
                .map_err(db)
            };
            let new_room = tx
                .query_row(
                    "SELECT 1 FROM rooms WHERE room = ?1",
                    params![w.room],
                    |_| Ok(()),
                )
                .optional()
                .map_err(db)?
                .is_none();
            if new_room && recent("room", t - 3600)? >= MAX_REMOTE_ROOMS_PER_HOUR {
                return Err("too many new rooms from this principal; try again later".into());
            }
            let flooding = recent("msg", t - self.limits.rate_window_secs)? >= self.limits.rate_max;
            tx.execute(
                "INSERT INTO relay_rate (principal, kind, ts) VALUES (?1, 'msg', ?2)",
                params![who, t],
            )
            .map_err(db)?;
            if new_room {
                tx.execute(
                    "INSERT INTO relay_rate (principal, kind, ts) VALUES (?1, 'room', ?2)",
                    params![who, t],
                )
                .map_err(db)?;
            }
            let topic = w.topic.as_deref().map(crate::wake::one_line);
            tx.execute(
                "INSERT INTO rooms (room, project, topic, members_key, created_at, last_ts)
                 VALUES (?1, ?2, ?3, NULL, ?4, ?4) ON CONFLICT(room) DO NOTHING",
                params![w.room, project, topic, t],
            )
            .map_err(db)?;
            let owner: String = tx
                .query_row(
                    "SELECT project FROM rooms WHERE room = ?1",
                    params![w.room],
                    |r| r.get(0),
                )
                .map_err(db)?;
            if owner != project {
                return Err("room belongs to another project".into());
            }
            let to: Vec<String> = if flooding {
                vec!["human".into()] // over the principal's rate: record, wake no one
            } else if w.to.iter().any(|x| x.eq_ignore_ascii_case("all")) {
                vec!["all".into()]
            } else if w.to.is_empty() {
                vec![] // the whole room
            } else {
                // Only `<my principal>/<label>` addresses a session here; a bare label is a
                // session on the sender's machine.
                let mut v = Vec::new();
                for x in &w.to {
                    let Some((p, l)) = x.split_once('/') else {
                        continue;
                    };
                    if Some(p) != me {
                        continue;
                    }
                    if let Some(s) = registry::by_label(&tx, project, l, t).map_err(db)? {
                        if !s.session.starts_with(PSEUDO_PREFIX) {
                            v.push(s.session);
                        }
                    }
                }
                if v.is_empty() {
                    vec!["human".into()] // for someone elsewhere: record in the room, wake no one
                } else {
                    v
                }
            };
            let in_reply_to: Option<i64> = match &w.reply_to {
                Some(u) => tx
                    .query_row(
                        "SELECT msg_id FROM relay_msgs WHERE uid = ?1",
                        params![u],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db)?,
                None => None,
            };
            tx.commit().map_err(db)?;
            (to, in_reply_to)
        };
        let body = crate::server::preview(&w.body, MAX_BODY);
        let body = if verified {
            body
        } else {
            format!("{UNVERIFIED}{body}")
        };
        // `w.human` (a person wrote it on the other machine) is display only, shown through the
        // sender label: it never resets the loop guard here, signed or not. Another machine's
        // "person" is just a claim; only someone at this machine may reopen a room.
        let (receipt, jobs) = self.send(SendRequest {
            from: pseudo,
            project: project.into(),
            to,
            room: Some(w.room.clone()),
            topic: None,
            body,
            in_reply_to,
            expects_reply: w.expects_reply,
            priority: Priority::Now,
            close: w.close,
        })?;
        self.conn()
            .execute(
                "INSERT OR IGNORE INTO relay_msgs (uid, msg_id, project) VALUES (?1, ?2, ?3)",
                params![w.uid, receipt.msg_id, project],
            )
            .map_err(db)?;
        self.enqueue(jobs);
        Ok(())
    }

    /// Verified = valid signature by the key pinned for this principal on this gateway. The first
    /// key seen is pinned (and that first message is still marked unverified).
    // ponytail: one pinned key per principal; a second device under the same token shows as
    // unverified until its pin is set by hand (relay_keys table).
    fn check_key(&self, gateway: &str, principal: &str, w: &Wire) -> Result<bool, String> {
        let Some(key) = w.signer() else {
            return Ok(false);
        };
        let c = self.conn();
        let pinned: Option<String> = c
            .query_row(
                "SELECT key FROM relay_keys WHERE gateway = ?1 AND principal = ?2",
                params![gateway, principal],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)?;
        match pinned {
            Some(p) => Ok(p == key),
            None => {
                c.execute(
                    "INSERT INTO relay_keys (gateway, principal, key) VALUES (?1, ?2, ?3)",
                    params![gateway, principal, key],
                )
                .map_err(db)?;
                Ok(false)
            }
        }
    }

    /// After a local send in a shared project: sign it and queue it for the gateway.
    pub(crate) fn relay_out(&self, r: &SendRequest, receipt: &SendReceipt) {
        if r.from.starts_with(PSEUDO_PREFIX) {
            return;
        }
        let Some(remote) = remote_for(&r.project) else {
            return;
        };
        self.relay_ensure(&r.project);
        let uid = ulid::Ulid::new().to_string();
        let built = (|| -> rusqlite::Result<Wire> {
            let c = self.conn();
            let from_label = if r.from == "human" {
                "human".to_string()
            } else {
                registry::get(&c, &r.from)?
                    .map(|s| s.label)
                    .unwrap_or_default()
            };
            let mut to = Vec::new();
            for x in &r.to {
                let x = x.trim();
                if x.starts_with("s_") {
                    if let Some(s) = registry::get(&c, x)? {
                        to.push(s.label);
                    }
                } else if !x.starts_with("room:") {
                    to.push(x.to_string());
                }
            }
            let topic: Option<String> = c
                .query_row(
                    "SELECT topic FROM rooms WHERE room = ?1",
                    params![receipt.room],
                    |x| x.get(0),
                )
                .optional()?
                .flatten();
            let reply_to: Option<String> = match r.in_reply_to {
                Some(id) => c
                    .query_row(
                        "SELECT uid FROM relay_msgs WHERE msg_id = ?1",
                        params![id],
                        |x| x.get(0),
                    )
                    .optional()?,
                None => None,
            };
            c.execute(
                "INSERT INTO relay_msgs (uid, msg_id, project) VALUES (?1, ?2, ?3)",
                params![uid, receipt.msg_id, r.project],
            )?;
            Ok(Wire {
                space: remote.space.clone(),
                room: receipt.room.clone(),
                topic,
                from_label,
                to,
                body: r.body.clone(),
                expects_reply: r.expects_reply,
                close: r.close,
                uid: uid.clone(),
                reply_to,
                sent_at: now(),
                human: r.from == "human",
                ..Wire::default()
            })
        })();
        let Ok(mut wire) = built else {
            return;
        };
        if let Some(k) = self.relay.key.get_or_init(signing_key) {
            wire.sign(k);
        }
        let job = Outbound {
            remote,
            project: r.project.clone(),
            wire,
        };
        let queued = lock(&self.relay.outbox)
            .as_ref()
            .is_some_and(|q| q.try_send(job).is_ok());
        if !queued {
            self.relay_failed(&r.project, &receipt.room, "relay queue full");
        }
    }

    fn relay_failed(&self, project: &str, room: &str, why: &str) {
        let mut c = self.conn();
        let Ok(tx) = c.transaction() else {
            return;
        };
        let body = format!("Not relayed to other machines: {why}");
        if crate::server::system_message(&tx, room, project, &body, now()).is_ok() {
            let _ = tx.commit();
        }
    }

    /// POST queued envelopes, 3 attempts each; a failure leaves a notice in the room.
    // ponytail: in-memory outbox; a daemon crash mid-retry loses those sends. Persist the queue
    // if gateways turn out to be flaky in practice.
    fn outbound(self: Arc<Self>, rx: Receiver<Outbound>) {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build();
        for job in rx {
            let mut err = String::new();
            for attempt in 0..3u32 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(500 << attempt));
                }
                let mut req = agent.post(&format!("{}/v1/relay/send", job.remote.base()));
                if let Some(t) = &job.remote.token {
                    req = req.set("Authorization", &format!("Bearer {t}"));
                }
                match req.send_json(&job.wire) {
                    Ok(_) => {
                        err.clear();
                        break;
                    }
                    Err(ureq::Error::Status(code, _)) => {
                        err = format!("gateway answered HTTP {code}");
                        if code < 500 && code != 429 {
                            break;
                        }
                    }
                    Err(e) => err = e.to_string(),
                }
            }
            if !err.is_empty() {
                self.relay_failed(&job.project, &job.wire.room, &err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_verify_and_tampering_fails() {
        let home = tempfile::tempdir().unwrap();
        let key = Identity::load_or_create_in(home.path()).unwrap();
        let mut w = Wire {
            space: "team".into(),
            room: "r_1".into(),
            from_label: "claude-1".into(),
            body: "hello".into(),
            uid: "u1".into(),
            ..Wire::default()
        };
        assert!(w.signer().is_none(), "unsigned");
        w.sign(&key);
        assert_eq!(w.signer(), w.key.clone());
        // Server-stamped fields are outside the signature.
        w.from_principal = "alice".into();
        w.id = 9;
        assert!(w.signer().is_some());
        w.human = true;
        assert!(w.signer().is_none(), "the human flag is signed");
        w.human = false;
        w.body = "hello!".into();
        assert!(w.signer().is_none(), "tampered body");
    }

    #[test]
    fn a_remote_human_never_resets_the_loop_guard_and_principals_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let lim = crate::guard::Limits {
            rate_max: 3,
            ..Default::default()
        };
        let d = Daemon::open(&dir.path().join("d.db"), lim, None).unwrap();
        let reg = |ext: &str| match d.handle(Request::Register {
            vendor: Vendor::ClaudeCode,
            project: "/p".into(),
            label: None,
            agent_pid: None,
            external_id: Some(ext.into()),
            wake: WakeAddress::ClaudeSocket {
                path: format!("/tmp/{ext}.sock"),
                token: None,
            },
        }) {
            Response::Session(s) => s.session,
            r => panic!("{r:?}"),
        };
        let (a, b) = (reg("a"), reg("b"));
        let send = |from: &str, room: Option<&str>, body: &str, close: bool| {
            d.send(SendRequest {
                from: from.into(),
                project: "/p".into(),
                to: if room.is_some() {
                    vec![]
                } else {
                    vec![b.clone()]
                },
                room: room.map(Into::into),
                topic: None,
                body: body.into(),
                in_reply_to: None,
                expects_reply: true,
                priority: Priority::Now,
                close,
            })
            .unwrap()
        };
        let say = |from: &str, room: Option<&str>, body: &str| send(from, room, body, false);
        let room = say(&a, None, "one alpha").0.room;
        assert_eq!(say(&b, Some(&room), "two beta").1.len(), 1);
        // Both agents close the room: from then on they do not wake each other there.
        send(&a, Some(&room), "three gamma, closing", true);
        send(&b, Some(&room), "closing too", true);
        assert!(say(&a, Some(&room), "four delta").1.is_empty(), "closed");

        let remote = Remote {
            url: "http://127.0.0.1:1".into(),
            space: "team".into(),
            token: None,
        };
        let key = Identity::load_or_create_in(dir.path()).unwrap();
        let wire = |room: &str, label: &str, uid: &str, body: &str| {
            let mut w = Wire {
                space: "team".into(),
                room: room.into(),
                from_label: label.into(),
                from_principal: "bob".into(),
                body: body.into(),
                expects_reply: true,
                uid: uid.into(),
                human: true,
                ..Wire::default()
            };
            w.sign(&key);
            w
        };
        // Pinned on first sight, verified on the second: a signed "person" still resets nothing.
        d.relay_in(
            "/p",
            &remote,
            &wire(&room, "human", "u1", "carry on"),
            Some("alice"),
        )
        .unwrap();
        d.relay_in(
            "/p",
            &remote,
            &wire(&room, "human", "u2", "carry on, both"),
            Some("alice"),
        )
        .unwrap();
        assert!(
            say(&a, Some(&room), "five epsilon").1.is_empty(),
            "still closed"
        );
        // A local person does.
        assert_eq!(say("human", Some(&room), "carry on").1.len(), 2);

        // The rate is per principal, whatever label it uses: past it, recorded and nobody woken.
        let wakes = |uid: &str, label: &str| -> u32 {
            d.relay_in(
                "/p",
                &remote,
                &wire(&room, label, uid, &format!("q {uid}?")),
                Some("alice"),
            )
            .unwrap();
            d.conn()
                .query_row(
                    "SELECT COUNT(*) FROM deliveries WHERE woke_at IS NOT NULL
                     AND msg_id = (SELECT MAX(id) FROM messages)",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert!(
            wakes("u3", "codex-1") > 0,
            "third message this minute still wakes"
        );
        assert_eq!(
            wakes("u4", "codex-2"),
            0,
            "fourth, under a new label, does not"
        );

        // New rooms per principal are capped per hour.
        let fresh = |i: u32| {
            d.relay_in(
                "/p",
                &remote,
                &wire(&format!("r_new{i}"), "codex-1", &format!("n{i}"), "hi"),
                Some("alice"),
            )
        };
        for i in 0..MAX_REMOTE_ROOMS_PER_HOUR {
            fresh(i).unwrap();
        }
        assert!(fresh(99).unwrap_err().contains("too many new rooms"));
    }

    #[test]
    fn gateway_rules_and_room_ids() {
        assert!(secure_gateway("https://g.example"));
        assert!(secure_gateway("http://127.0.0.1:8787"));
        assert!(!secure_gateway("http://example.com"));
        assert!(!secure_gateway("http://127.0.0.1.evil.com"));
        assert!(valid_room("r_01HZX"));
        assert!(!valid_room("r_../x"));
        assert_eq!(clean("al ice/\n:x"), "alicex");
    }
}
