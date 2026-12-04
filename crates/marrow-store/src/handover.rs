//! Handover: answering for an absent owner from what they published, and the departure policy
//! (what happens to a leaver's memories, decided in advance and visible to everyone).

use std::path::Path;

use marrow_episodic::NewEvent;
use marrow_memdocs::{Decay, Memory};
use serde_json::json;

use crate::index::{self, IndexRow};
use crate::query::Query;
use crate::store::{Error, Store};
use crate::team::Viewer;
use crate::util;

/// Words that carry no topic: a question sharing only these with a memory is not about it.
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "all", "an", "and", "any", "are", "as", "at", "be", "before", "but",
    "by", "can", "could", "did", "do", "does", "for", "from", "had", "has", "have", "how", "i",
    "if", "in", "into", "is", "it", "its", "me", "my", "not", "of", "on", "or", "our", "should",
    "so", "that", "the", "their", "them", "then", "there", "these", "they", "this", "to", "us",
    "was", "we", "were", "what", "when", "where", "which", "who", "why", "will", "with", "would",
    "you", "your",
];

/// The topical words of a question, space-joined (empty when it has none).
fn content_terms(question: &str) -> String {
    question
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2 && !STOPWORDS.contains(&w.to_ascii_lowercase().as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

impl Store {
    /// Up to `limit` active memories owned by `owner` that answer `question`, drawn ONLY from what
    /// `owner` made visible to the caller (team-visible, or granted). The caller is this handle's
    /// principal read as a plain member, so even the store owner never sees `owner`'s private
    /// memories here. Every memory returned is recorded in `owner`'s read audit.
    pub fn published_by(
        &self,
        owner: &str,
        question: &str,
        limit: usize,
    ) -> Result<Vec<Memory>, Error> {
        let (prev, via) = (self.viewer(), self.via());
        let caller = self.principal();
        self.set_viewer(Some(Viewer::member(caller.clone())), "mem_ask_owner");
        let out = self.published_inner(owner, &caller, question, limit);
        self.set_viewer(prev, &via);
        out
    }

    fn published_inner(
        &self,
        owner: &str,
        caller: &str,
        question: &str,
        limit: usize,
    ) -> Result<Vec<Memory>, Error> {
        let now = util::now_rfc3339();
        // Asking about yourself never surfaces your own private memories either.
        let qualifies = |r: &IndexRow| {
            r.owner == owner
                && r.status == "active"
                && (r.visibility != "private" || owner != caller)
                && (r.expires_at.is_empty() || r.expires_at.as_str() > now.as_str())
                && (r.valid_to.is_empty() || r.valid_to.as_str() > now.as_str())
        };
        let terms = content_terms(question);
        let keyword: Vec<String> = if terms.is_empty() {
            Vec::new()
        } else {
            self.keyword_candidates(&terms, index::KEYWORD_POOL)?
                .into_iter()
                .filter(|r| qualifies(r))
                .map(|r| r.id)
                .collect()
        };
        let semantic = self.semantic_ids(question)?;
        let scope = self.scoped(&Query::default());
        let mut out = Vec::new();
        for id in crate::embed::rrf(&keyword, &semantic, self.config.embedding.default_weight) {
            if out.len() >= limit {
                break;
            }
            let Some(row) = index::visible_one(self.conn(), &id, &scope, &now)? else {
                continue;
            };
            if !qualifies(&row) {
                continue;
            }
            if let Some(m) = self.read_visible(&id)? {
                out.push(m);
            }
        }
        self.note_reads(out.iter().map(|m| (m.frontmatter.id.as_str(), owner)))?;
        Ok(out)
    }

    /// The semantic lane for `published_by`: viewer-filtered nearest memories above the floor.
    fn semantic_ids(&self, question: &str) -> Result<Vec<String>, Error> {
        if self.with_vectors(|ix| ix.len())? == 0 {
            return Ok(Vec::new());
        }
        let Some(embedder) = self.embedder() else {
            return Ok(Vec::new());
        };
        let floor = self
            .config
            .embedding
            .min_similarity
            .map(|f| f as f32)
            .unwrap_or_else(|| embedder.min_similarity());
        let Ok(qvec) = embedder.embed_query(question) else {
            return Ok(Vec::new());
        };
        Ok(self
            .vector_candidates(&qvec, 50, &Query::default())?
            .into_iter()
            .filter(|(_, s)| *s > 0.0 && *s >= floor)
            .map(|(id, _)| id)
            .collect())
    }

    /// What `policy` does to `principal`'s memories. Dry run unless `apply`. Team memories are
    /// transferred to the successor (or kept); private memories stay private, optionally with an
    /// expiry. A departure never changes a memory's visibility, and never signs as the successor:
    /// a memory is re-signed only when this device is its original signer (the signer is unchanged),
    /// otherwise its original signature is kept as it is. Each transfer is recorded in the ledger
    /// as a `transfer` event signed by this device. Only the store owner may run it.
    pub fn departure(
        &self,
        principal: &str,
        policy: &DeparturePolicy,
        apply: bool,
    ) -> Result<DeparturePlan, Error> {
        if self.viewer().is_some_and(|v| !v.is_owner_of_store) {
            return Err(Error::Conflict(
                "only the store owner can apply a departure".into(),
            ));
        }
        let principal = principal.trim();
        if principal.is_empty() {
            return Err(Error::Conflict("departure needs a principal".into()));
        }
        let rows: Vec<IndexRow> = self
            .list()?
            .into_iter()
            .filter(|r| r.owner == principal)
            .collect();
        let mut plan = DeparturePlan::default();
        if let TeamPolicy::Transfer(to) = &policy.team_memories {
            if to == principal {
                return Err(Error::Conflict(format!(
                    "the successor cannot be {principal} themselves"
                )));
            }
            plan.transfer_to = Some(to.clone());
            plan.team = ids(&rows, |r| r.visibility != "private");
        }
        if let PrivatePolicy::Expire(days) = policy.private_memories {
            plan.expire_days = Some(days);
            plan.private = ids(&rows, |r| r.visibility == "private" && r.status == "active");
        }
        plan.kept_team =
            rows.iter().filter(|r| r.visibility != "private").count() - plan.team.len();
        plan.kept_private =
            rows.iter().filter(|r| r.visibility == "private").count() - plan.private.len();
        if !apply {
            return Ok(plan);
        }

        let expires = plan
            .expire_days
            .map(|d| util::rfc3339_after(i64::from(d) * 86_400));
        let mut changed = Vec::new();
        for id in plan.team.iter().chain(&plan.private) {
            let Some(mut m) = self.read_any(id)? else {
                continue;
            };
            let original_signer = m.frontmatter.signer.clone();
            if let (Some(to), true) = (&plan.transfer_to, plan.team.contains(id)) {
                m.frontmatter.owner = Some(to.clone());
            } else if let Some(at) = &expires {
                m.frontmatter.decay = Some(Decay {
                    expires_at: Some(at.clone()),
                });
            }
            let mut resigned = m.clone();
            self.sign(&mut resigned)?;
            if resigned.frontmatter.signer == original_signer {
                m = resigned;
            }
            changed.push(self.pending(&m));
        }
        self.commit(changed)?;

        let actor = self.principal();
        let identity = self.identity();
        for id in &plan.team {
            let to = plan.transfer_to.as_deref().unwrap_or_default();
            let statement = format!("marrow-transfer-v1\0{id}\0{principal}\0{to}");
            let mut ev = NewEvent::new(
                "transfer",
                &actor,
                &format!("transferred {id} from {principal} to {to} (departure)"),
            )
            .memory(id);
            ev.data = json!({
                "from": principal,
                "to": to,
                "signer": identity.map(|i| i.public_key_hex()),
                "sig": identity.map(|i| i.sign_bytes(statement.as_bytes())),
            });
            self.record(ev)?;
        }
        if !plan.private.is_empty() {
            let mut ev = NewEvent::new(
                "departure_expire",
                &actor,
                &format!(
                    "{} private memories of {principal} expire in {} days; they stay private",
                    plan.private.len(),
                    plan.expire_days.unwrap_or_default()
                ),
            );
            ev.data = json!({"principal": principal, "ids": plan.private, "expires_at": expires});
            self.record(ev)?;
        }
        Ok(plan)
    }
}

fn ids(rows: &[IndexRow], keep: impl Fn(&IndexRow) -> bool) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .filter(|r| keep(r))
        .map(|r| r.id.clone())
        .collect();
    v.sort();
    v
}

/// What happens to a leaver's team-visible memories.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TeamPolicy {
    /// They stay where they are, owned by the leaver (the default).
    #[default]
    Keep,
    /// Ownership moves to this principal.
    Transfer(String),
}

/// What happens to a leaver's private memories. They are never exposed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PrivatePolicy {
    /// Untouched and still private (the default).
    #[default]
    StayPrivate,
    /// Still private, and expired after this many days.
    Expire(u32),
}

/// `.marrow/policy.toml` `[departure]`: decided in advance, readable by everyone.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeparturePolicy {
    pub team_memories: TeamPolicy,
    pub private_memories: PrivatePolicy,
}

/// The policy file's path for a store root (`Store::root`).
pub fn policy_path(root: &Path) -> std::path::PathBuf {
    root.join(".marrow/policy.toml")
}

impl DeparturePolicy {
    /// The departure policy of the store at `root` (`Store::root`); the defaults when there is no
    /// policy file.
    pub fn load(root: &Path) -> Result<DeparturePolicy, Error> {
        match std::fs::read_to_string(policy_path(root)) {
            Ok(text) => Self::parse(&text).map_err(Error::Parse),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn parse(text: &str) -> Result<DeparturePolicy, String> {
        let doc: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let Some(dep) = doc.get("departure").and_then(|d| d.as_table()) else {
            return Ok(Self::default());
        };
        let field = |k: &str| dep.get(k).and_then(|v| v.as_str()).map(str::trim);
        let team_memories = match field("team_memories") {
            None | Some("keep") => TeamPolicy::Keep,
            Some(v) => match v.strip_prefix("transfer:").map(str::trim) {
                Some(p) if !p.is_empty() => TeamPolicy::Transfer(p.to_string()),
                _ => {
                    return Err(format!(
                    "departure.team_memories = \"{v}\": use \"keep\" or \"transfer:<principal>\""
                ))
                }
            },
        };
        let private_memories = match field("private_memories") {
            None | Some("stay-private") => PrivatePolicy::StayPrivate,
            Some(v) => match v.strip_prefix("expire:").and_then(|d| d.trim().parse().ok()) {
                Some(days) if days > 0 => PrivatePolicy::Expire(days),
                _ => {
                    return Err(format!(
                        "departure.private_memories = \"{v}\": use \"stay-private\" or \"expire:<days>\""
                    ))
                }
            },
        };
        Ok(DeparturePolicy {
            team_memories,
            private_memories,
        })
    }

    /// The policy as the TOML a person would write.
    pub fn to_toml(&self) -> String {
        let team = match &self.team_memories {
            TeamPolicy::Keep => "keep".to_string(),
            TeamPolicy::Transfer(p) => format!("transfer:{p}"),
        };
        let private = match self.private_memories {
            PrivatePolicy::StayPrivate => "stay-private".to_string(),
            PrivatePolicy::Expire(d) => format!("expire:{d}"),
        };
        format!("[departure]\nteam_memories = \"{team}\"\nprivate_memories = \"{private}\"\n")
    }
}

/// What a departure does (or did, when applied).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeparturePlan {
    pub transfer_to: Option<String>,
    /// Team memories whose ownership moves to `transfer_to`.
    pub team: Vec<String>,
    pub expire_days: Option<u32>,
    /// Private memories that get an expiry (they stay private).
    pub private: Vec<String>,
    /// Memories the policy leaves untouched.
    pub kept_team: usize,
    pub kept_private: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_parses_defaults_and_rejects_nonsense() {
        assert_eq!(
            DeparturePolicy::parse("").unwrap(),
            DeparturePolicy::default()
        );
        let p = DeparturePolicy::parse(
            "[departure]\nteam_memories = \"transfer:bob\"\nprivate_memories = \"expire:30\"\n",
        )
        .unwrap();
        assert_eq!(p.team_memories, TeamPolicy::Transfer("bob".into()));
        assert_eq!(p.private_memories, PrivatePolicy::Expire(30));
        assert_eq!(DeparturePolicy::parse(&p.to_toml()).unwrap(), p);
        for bad in [
            "[departure]\nteam_memories = \"transfer:\"",
            "[departure]\nteam_memories = \"publish\"",
            "[departure]\nprivate_memories = \"expose\"",
            "[departure]\nprivate_memories = \"expire:0\"",
        ] {
            assert!(DeparturePolicy::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn content_terms_drop_filler_words() {
        assert_eq!(content_terms("How do we deploy the API?"), "deploy API");
        assert_eq!(content_terms("what is it?"), "");
    }
}
