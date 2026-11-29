//! The team brain: who may see a memory, owner-approved promotion to the team, grants, and the
//! read audit the owner can inspect.
//!
//! Visibility is enforced INSIDE every retrieval lane (see [`crate::index::visibility_clause`] and
//! [`Access`]), never by filtering results afterwards: a post-filter would still leak a hidden
//! memory's existence through neighbour `via`/`hops`, area counts or a conflict message.

use std::collections::HashSet;

use marrow_episodic::NewEvent;
use marrow_memdocs::{Grant, Memory, Visibility};
use rusqlite::params;

use crate::query::Query;
use crate::store::{Error, Store};
use crate::util;
use crate::vecindex::VecMeta;

/// Who is reading. The store owner (the local user, or the server's admin token) sees everything;
/// anyone else sees team memories, their own, and what was granted to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    pub principal: String,
    pub is_owner_of_store: bool,
}

impl Viewer {
    pub fn owner(principal: impl Into<String>) -> Self {
        Viewer {
            principal: principal.into(),
            is_owner_of_store: true,
        }
    }

    pub fn member(principal: impl Into<String>) -> Self {
        Viewer {
            principal: principal.into(),
            is_owner_of_store: false,
        }
    }
}

/// The in-process half of the permission filter, for lanes that never touch SQL (the vector
/// buffer): the viewer plus the ids granted to them, resolved once per call.
pub(crate) struct Access {
    principal: Option<String>,
    granted: HashSet<String>,
}

impl Access {
    pub fn resolve(store: &Store, q: &Query, now: &str) -> Result<Access, Error> {
        let Some(v) = q.viewer.as_ref().filter(|v| !v.is_owner_of_store) else {
            return Ok(Access {
                principal: None,
                granted: HashSet::new(),
            });
        };
        let mut stmt = store.conn().prepare(
            "SELECT m.id FROM memories m JOIN grants g ON g.principal = ?1 AND g.owner = m.owner
               AND (g.expires_at = '' OR g.expires_at > ?2)
               AND ((g.kind = 'id' AND g.target = m.id)
                 OR (g.kind = 'topic' AND m.topic <> '' AND g.target = lower(m.topic))
                 OR (g.kind = 'area' AND m.area <> '' AND g.target = lower(m.area)))",
        )?;
        let granted = stmt
            .query_map(params![v.principal, now], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(Access {
            principal: Some(v.principal.clone()),
            granted,
        })
    }

    /// The same predicate as the SQL clause, over a vector entry's metadata.
    pub fn sees(&self, id: &str, m: &VecMeta) -> bool {
        let Some(p) = &self.principal else {
            return true;
        };
        m.visibility != "private"
            || (!m.owner.is_empty() && &m.owner == p)
            || self.granted.contains(id)
    }
}

/// What a grant applies to: one memory, or every memory of the granter's in a topic or area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantTarget {
    Id(String),
    Topic(String),
    Area(String),
}

/// A memory nominated for the team, waiting for its owner.
#[derive(Debug, Clone)]
pub struct Nomination {
    pub id: String,
    pub topic: String,
    pub reason: String,
    pub nominated_by: String,
    pub ts: String,
    /// What the secret/PII scan found in it right now.
    pub findings: Vec<Finding>,
}

/// One recorded read of a memory by someone other than its owner.
#[derive(Debug, Clone)]
pub struct ReadRecord {
    pub viewer: String,
    pub memory_id: String,
    pub topic: String,
    pub via: String,
    pub ts: String,
}

/// A secret or personal datum found in a memory. Blocking findings stop promotion without
/// `--force`; the rest (emails, phone numbers) are shown to the owner only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub kind: &'static str,
    pub blocking: bool,
}

/// How long the read audit keeps a record.
pub const READS_RETENTION_DAYS: i64 = 180;

impl Store {
    /// Whether the current viewer may approve, grant or revoke on `m`: its owner, or the store owner.
    pub(crate) fn may_manage(&self, m: &Memory) -> bool {
        self.viewer().is_none_or(|v| v.is_owner_of_store)
            || m.frontmatter.owner.as_deref() == Some(self.principal().as_str())
    }

    /// The visible memory `id` that the current viewer manages. Any other case reads as missing, so
    /// the error never confirms that a hidden memory exists.
    fn managed(&self, id: &str) -> Result<Memory, Error> {
        match self.read_visible(id)? {
            Some(m) if self.may_manage(&m) => Ok(m),
            _ => Err(Error::NotFound(id.to_string())),
        }
    }

    /// Nominate one of your private memories for the team. Agents can only do this; a human approves
    /// with [`Store::approve_share`]. Returns what the secret/PII scan found, so the agent can say so.
    pub fn nominate(&self, id: &str, reason: &str, by: &str) -> Result<Vec<Finding>, Error> {
        let m = self.managed(id)?;
        if m.frontmatter.visibility() == Visibility::Team {
            return Err(Error::Conflict(format!("{id} is already team-visible")));
        }
        self.conn().execute(
            "INSERT OR REPLACE INTO share_queue (id, reason, nominated_by, ts) VALUES (?1, ?2, ?3, ?4)",
            params![id, reason, by, util::now_rfc3339()],
        )?;
        self.log_event_for(
            "share_nominated",
            by,
            &format!("nominated {id} for the team"),
            id,
        )?;
        Ok(scan_memory(&m))
    }

    /// Pending nominations the current viewer may decide on, oldest first, each with its scan.
    pub fn share_queue(&self) -> Result<Vec<Nomination>, Error> {
        let mut stmt = self.conn().prepare(
            "SELECT q.id, q.reason, q.nominated_by, q.ts FROM share_queue q ORDER BY q.ts",
        )?;
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        let mut out = Vec::new();
        for (id, reason, nominated_by, ts) in rows {
            let Ok(m) = self.managed(&id) else { continue };
            out.push(Nomination {
                topic: m.frontmatter.topic.clone().unwrap_or_default(),
                findings: scan_memory(&m),
                id,
                reason,
                nominated_by,
                ts,
            });
        }
        Ok(out)
    }

    /// Make a memory team-visible. Refused while it carries a secret, unless `force`. Returns what
    /// the scan found (non-blocking PII included) so the caller can show it.
    pub fn approve_share(&self, id: &str, force: bool) -> Result<Vec<Finding>, Error> {
        let mut m = self.managed(id)?;
        let findings = scan_memory(&m);
        let blocking: Vec<&str> = findings
            .iter()
            .filter(|f| f.blocking)
            .map(|f| f.kind)
            .collect();
        if !blocking.is_empty() && !force {
            return Err(Error::Conflict(format!(
                "{id} looks like it contains secrets ({}); remove them, or approve with --force",
                blocking.join(", ")
            )));
        }
        m.frontmatter.visibility = Some(Visibility::Team);
        m.frontmatter.updated_at = util::now_rfc3339();
        self.enforce_unique_active_topic(&m, &[id])?;
        self.sign(&mut m)?;
        self.commit(vec![self.pending(&m)])?;
        self.conn()
            .execute("DELETE FROM share_queue WHERE id = ?1", [id])?;
        let actor = self.principal();
        self.log_event_for(
            "share_approved",
            &actor,
            &format!("shared {id} with the team"),
            id,
        )?;
        Ok(findings)
    }

    /// Drop a nomination. False when there was none the viewer may decide on.
    pub fn reject_share(&self, id: &str) -> Result<bool, Error> {
        if self.managed(id).is_err() {
            return Ok(false);
        }
        let n = self
            .conn()
            .execute("DELETE FROM share_queue WHERE id = ?1", [id])?;
        Ok(n > 0)
    }

    /// Let `principal` read a memory, or every memory of yours in a topic or area, until
    /// `expires_at` (RFC3339) if given. An expired grant simply stops matching.
    pub fn grant(
        &self,
        principal: &str,
        target: &GrantTarget,
        expires_at: Option<String>,
    ) -> Result<(), Error> {
        let principal = principal.trim();
        if principal.is_empty() {
            return Err(Error::Conflict("grant needs a principal".into()));
        }
        match target {
            GrantTarget::Id(id) => {
                let mut m = self.managed(id)?;
                m.frontmatter.grants.retain(|g| g.principal != principal);
                m.frontmatter.grants.push(Grant {
                    principal: principal.to_string(),
                    expires_at: expires_at.clone(),
                });
                self.rewrite(m)?;
            }
            GrantTarget::Topic(t) | GrantTarget::Area(t) => {
                self.conn().execute(
                    "INSERT OR REPLACE INTO grants (principal, kind, target, owner, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        principal,
                        rule_kind(target),
                        t.trim().to_ascii_lowercase(),
                        self.principal(),
                        expires_at.clone().unwrap_or_default()
                    ],
                )?;
            }
        }
        let actor = self.principal();
        self.log_event(
            "grant",
            &actor,
            &format!("granted {principal} read on {}", describe(target)),
        )
    }

    /// Withdraw a grant. False when there was nothing to withdraw.
    pub fn revoke(&self, principal: &str, target: &GrantTarget) -> Result<bool, Error> {
        let removed = match target {
            GrantTarget::Id(id) => {
                let mut m = self.managed(id)?;
                let before = m.frontmatter.grants.len();
                m.frontmatter.grants.retain(|g| g.principal != principal);
                let removed = m.frontmatter.grants.len() != before;
                if removed {
                    self.rewrite(m)?;
                }
                removed
            }
            GrantTarget::Topic(t) | GrantTarget::Area(t) => {
                let store_owner = self.viewer().is_none_or(|v| v.is_owner_of_store);
                self.conn().execute(
                    "DELETE FROM grants WHERE principal = ?1 AND kind = ?2 AND target = ?3
                       AND (?4 OR owner = ?5)",
                    params![
                        principal,
                        rule_kind(target),
                        t.trim().to_ascii_lowercase(),
                        store_owner,
                        self.principal()
                    ],
                )? > 0
            }
        };
        if removed {
            let actor = self.principal();
            self.log_event(
                "revoke",
                &actor,
                &format!("revoked {principal} on {}", describe(target)),
            )?;
        }
        Ok(removed)
    }

    fn rewrite(&self, mut m: Memory) -> Result<(), Error> {
        m.frontmatter.updated_at = util::now_rfc3339();
        self.sign(&mut m)?;
        self.commit(vec![self.pending(&m)])
    }

    /// Record that the current viewer read these `(id, owner)` memories, for every one it does not
    /// own. Memories with no owner predate ownership: there is nobody to show the record to.
    pub(crate) fn note_reads<'a>(
        &self,
        rows: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<(), Error> {
        let owned: Vec<(&str, &str)> = rows.into_iter().filter(|(_, o)| !o.is_empty()).collect();
        if owned.is_empty() {
            return Ok(());
        }
        let me = self.principal();
        let foreign: Vec<&str> = owned
            .into_iter()
            .filter(|(_, o)| *o != me)
            .map(|(id, _)| id)
            .collect();
        if foreign.is_empty() {
            return Ok(());
        }
        let now = util::now_rfc3339();
        let cutoff = util::rfc3339_after(-READS_RETENTION_DAYS * 86_400);
        let via = self.via();
        let tx = self.conn().unchecked_transaction()?;
        tx.execute("DELETE FROM reads WHERE ts < ?1", [&cutoff])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO reads (viewer, memory_id, via, ts) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for id in foreign {
                stmt.execute(params![me, id, via, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Reads of the current viewer's memories by other people, newest first. The store owner sees
    /// every recorded read.
    pub fn reads(&self, limit: usize) -> Result<Vec<ReadRecord>, Error> {
        let store_owner = self.viewer().is_none_or(|v| v.is_owner_of_store);
        let mut stmt = self.conn().prepare(
            "SELECT r.viewer, r.memory_id, COALESCE(m.topic, ''), r.via, r.ts
             FROM reads r LEFT JOIN memories m ON m.id = r.memory_id
             WHERE ?1 OR m.owner = ?2
             ORDER BY r.ts DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![store_owner, self.principal(), limit as i64], |r| {
            Ok(ReadRecord {
                viewer: r.get(0)?,
                memory_id: r.get(1)?,
                topic: r.get(2)?,
                via: r.get(3)?,
                ts: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn log_event_for(&self, kind: &str, actor: &str, summary: &str, id: &str) -> Result<(), Error> {
        self.record(NewEvent::new(kind, actor, summary).memory(id))
    }
}

/// Whether a result should be flagged `unverified`: its Ed25519 signature is missing, invalid, or
/// (for a device principal) not by its owner. Memories with neither owner nor signature predate
/// signing and are not flagged. Shown, never hidden: the reader decides how far to trust it.
pub fn unverified(m: &Memory) -> bool {
    let fm = &m.frontmatter;
    (fm.owner.is_some() || fm.signature.is_some()) && !signature_ok(m)
}

/// A valid Ed25519 signature by the embedded signer; when the owner is a device principal
/// (`ed25519:…`), the signer must be that device.
pub fn signature_ok(m: &Memory) -> bool {
    let fm = &m.frontmatter;
    let (Some(sig), Some(signer)) = (&fm.signature, &fm.signer) else {
        return false;
    };
    if let Some(owner) = fm.owner.as_deref().filter(|o| o.starts_with("ed25519:")) {
        if crate::identity::principal_of(signer) != owner {
            return false;
        }
    }
    crate::identity::verify_memory(m, sig, signer)
}

fn rule_kind(t: &GrantTarget) -> &'static str {
    match t {
        GrantTarget::Id(_) => "id",
        GrantTarget::Topic(_) => "topic",
        GrantTarget::Area(_) => "area",
    }
}

fn describe(t: &GrantTarget) -> String {
    match t {
        GrantTarget::Id(v) => format!("memory {v}"),
        GrantTarget::Topic(v) => format!("topic '{v}'"),
        GrantTarget::Area(v) => format!("area '{v}'"),
    }
}

/// Everything in a memory that would become visible to the team.
fn scan_memory(m: &Memory) -> Vec<Finding> {
    let fm = &m.frontmatter;
    let mut text = m.body.clone();
    for part in fm
        .topic
        .iter()
        .chain(fm.area.iter())
        .chain(&fm.tags)
        .chain(&fm.questions)
        .chain(&fm.aliases)
        .chain(&fm.provenance.sources)
        .chain(fm.refs.iter().map(|r| &r.value))
    {
        text.push('\n');
        text.push_str(part);
    }
    scan_secrets(&text)
}

/// Scan text for credentials (blocking) and personal data (flagged). Heuristic by design: it
/// catches the well-known token shapes, not arbitrary high-entropy strings.
pub fn scan_secrets(text: &str) -> Vec<Finding> {
    let mut kinds: Vec<Finding> = Vec::new();
    let mut hit = |kind: &'static str, blocking: bool| {
        if !kinds.iter().any(|f| f.kind == kind) {
            kinds.push(Finding { kind, blocking });
        }
    };
    let lower = text.to_ascii_lowercase();
    if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
        hit("private_key", true);
    }
    let token_chars = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let upper_alnum = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
    for p in ["AKIA", "ASIA", "ABIA", "ACCA"] {
        if prefixed(text, p, 16, 16, upper_alnum) {
            hit("aws_key", true);
        }
    }
    if lower.contains("aws_secret_access_key") {
        hit("aws_key", true);
    }
    if prefixed(text, "AIza", 35, 35, token_chars)
        || lower.contains("\"private_key_id\"")
        || lower.contains("\"type\": \"service_account\"")
    {
        hit("gcp_key", true);
    }
    if lower.contains("accountkey=") || lower.contains("sharedaccesskey=") {
        hit("azure_key", true);
    }
    for p in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        if prefixed(text, p, 30, 255, token_chars) {
            hit("github_token", true);
        }
    }
    if prefixed(text, "github_pat_", 20, 255, token_chars) {
        hit("github_token", true);
    }
    for p in ["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-", "xapp-"] {
        if prefixed(text, p, 10, 255, token_chars) {
            hit("slack_token", true);
        }
    }
    if lower.contains("hooks.slack.com/services/") {
        hit("slack_token", true);
    }
    for p in ["sk_live_", "rk_live_", "sk_test_", "rk_test_", "whsec_"] {
        if prefixed(text, p, 16, 255, token_chars) {
            hit("stripe_key", true);
        }
    }
    if prefixed(text, "sk-ant-", 20, 255, token_chars) {
        hit("anthropic_key", true);
    }
    if openai_key(text) {
        hit("openai_key", true);
    }
    if jwt(text) {
        hit("jwt", true);
    }
    if url_password(text) {
        hit("password_in_url", true);
    }
    if env_secret(text) {
        hit("env_secret", true);
    }
    if email(text) {
        hit("email", false);
    }
    if phone(text) {
        hit("phone", false);
    }
    kinds
}

/// `prefix` at a word start, followed by `min..=max` chars accepted by `ok` (then a non-`ok` char).
fn prefixed(text: &str, prefix: &str, min: usize, max: usize, ok: impl Fn(char) -> bool) -> bool {
    text.match_indices(prefix).any(|(i, _)| {
        let starts_word = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let n = text[i + prefix.len()..]
            .chars()
            .take_while(|c| ok(*c))
            .count();
        starts_word && (min..=max).contains(&n)
    })
}

/// `sk-…` / `sk-proj-…` with 20+ token chars, but not an Anthropic `sk-ant-` key.
fn openai_key(text: &str) -> bool {
    text.match_indices("sk-").any(|(i, _)| {
        let rest = &text[i + 3..];
        let starts_word = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let n = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .count();
        starts_word && !rest.starts_with("ant-") && n >= 20
    })
}

/// Three base64url segments, the first a JSON header (`eyJ…`).
fn jwt(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .any(|tok| {
            let parts: Vec<&str> = tok.split('.').collect();
            parts.len() == 3 && parts[0].starts_with("eyJ") && parts.iter().all(|p| p.len() >= 10)
        })
}

/// `scheme://user:password@host`.
fn url_password(text: &str) -> bool {
    text.match_indices("://").any(|(i, _)| {
        let auth: String = text[i + 3..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '/')
            .collect();
        auth.split_once('@')
            .and_then(|(cred, _)| cred.split_once(':'))
            .is_some_and(|(user, pass)| !user.is_empty() && !pass.is_empty())
    })
}

/// A `.env`-style line assigning a real-looking value to a secret-named variable.
fn env_secret(text: &str) -> bool {
    const NAMES: &[&str] = &[
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "TOKEN",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
    ];
    text.lines().any(|line| {
        let line = line.trim().trim_start_matches("export ");
        let Some((name, value)) = line.split_once('=') else {
            return false;
        };
        let name = name.trim();
        let value = value.trim().trim_matches(['"', '\'']);
        let is_var = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        let placeholder =
            value.starts_with(['<', '$', '{']) || value.chars().all(|c| c == 'x' || c == '*');
        is_var
            && NAMES.iter().any(|n| name.contains(n))
            && value.len() >= 8
            && !value.contains(' ')
            && !placeholder
    })
}

fn email(text: &str) -> bool {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
    })
    .any(|tok| {
        let Some((local, domain)) = tok.split_once('@') else {
            return false;
        };
        let domain = domain.trim_end_matches('.');
        !local.is_empty()
            && !local.contains(':')
            && domain.contains('.')
            && !domain.starts_with('.')
            && domain
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    })
}

/// `+` followed by 10–15 digits (spaces, dashes, dots, parentheses allowed), or `ddd-ddd-dddd`.
fn phone(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let digits_from = |start: usize| {
        let mut n = 0;
        for c in &chars[start..] {
            match c {
                '0'..='9' => n += 1,
                ' ' | '-' | '.' | '(' | ')' => {}
                _ => break,
            }
        }
        n
    };
    for (i, c) in chars.iter().enumerate() {
        if *c == '+' && (10..=15).contains(&digits_from(i + 1)) {
            return true;
        }
    }
    text.split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .any(|tok| {
            let groups: Vec<&str> = tok.split('-').collect();
            groups.len() == 3
                && groups[0].len() == 3
                && groups[1].len() == 3
                && groups[2].len() == 4
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(&'static str, bool)> {
        scan_secrets(text)
            .into_iter()
            .map(|f| (f.kind, f.blocking))
            .collect()
    }

    #[test]
    fn scanner_blocks_credentials_and_flags_pii() {
        let cases = [
            ("-----BEGIN RSA PRIVATE KEY-----\nabc", "private_key"),
            ("key AKIAIOSFODNN7EXAMPLE here", "aws_key"),
            ("aws_secret_access_key = abc", "aws_key"),
            ("AIzaSyA1234567890abcdefghijklmnopqrstuv", "gcp_key"),
            ("DefaultEndpointsProtocol=https;AccountKey=abc==", "azure_key"),
            ("token ghp_abcdefghijklmnopqrstuvwxyz0123456789", "github_token"),
            ("xoxb-1234567890-abcdefghij", "slack_token"),
            ("sk_live_abcdefghijklmnop1234", "stripe_key"),
            ("sk-ant-api03-abcdefghijklmnopqrstuvwxyz", "anthropic_key"),
            ("sk-proj-abcdefghijklmnopqrstuvwxyz", "openai_key"),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                "jwt",
            ),
            ("postgres://admin:hunter22@db.internal/app", "password_in_url"),
            ("DATABASE_PASSWORD=correcthorse99", "env_secret"),
        ];
        for (text, want) in cases {
            assert!(
                kinds(text).contains(&(want, true)),
                "{want} not found in {text:?}: {:?}",
                kinds(text)
            );
        }
        assert_eq!(kinds("mail ana@example.com"), vec![("email", false)]);
        assert_eq!(kinds("call +1 (415) 555-0100"), vec![("phone", false)]);
        assert_eq!(kinds("call 415-555-0100"), vec![("phone", false)]);
    }

    #[test]
    fn scanner_ignores_ordinary_engineering_text() {
        for text in [
            "We use JWT for sessions, rotated every 24h; see https://example.com/rfc.",
            "API_KEY=<your key here> in .env.example",
            "Deploy at 2026-11-29T10:00:00Z, ulid 01JD3K9Q8ZJ6Y1T2V3W4X5Y6Z7, v0.8.0",
            "the task-runner keeps state in sk-tree; ghp_ prefix means a PAT",
            "ssh://git@github.com/org/repo.git",
        ] {
            assert!(
                kinds(text).is_empty(),
                "false positive on {text:?}: {:?}",
                kinds(text)
            );
        }
    }
}
