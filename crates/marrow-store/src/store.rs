//! The memory store.
//!
//! SQLite is the source of truth: every read is served from the index rows, which carry the full
//! serialized document. The markdown files under `.marrow/memory` are a write-through export (and
//! the input to `reindex`, a recovery tool). Each logical write is one SQLite transaction; the
//! export and the audit-ledger append follow its commit.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use marrow_episodic::{EpisodicLog, Event, NewEvent};
use marrow_memdocs::{
    to_markdown, validate, CodeAnchor, Memory, MemoryKind, Ref, RefKind, Status, Violation,
    Visibility,
};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use ulid::Ulid;

use crate::associative::MAX_HOPS;
use crate::config::Config;
use crate::convert::{kind_str, status_str};
use crate::embed::{rrf, Embedder, HashEmbedder};
use crate::identity::Identity;
use crate::index::{self, IndexRow};
use crate::query::{estimate_tokens, Query};
use crate::staleness::{check_memory, StaleHit};
use crate::team::{Access, Viewer};
use crate::vecindex::{self, VecIndex, VecMeta};
use crate::{integrity, util};

/// Errors returned by store operations.
#[derive(Debug)]
pub enum Error {
    /// The memory failed schema validation; carries every violation.
    Invalid(Vec<Violation>),
    /// A uniqueness or lifecycle constraint was violated.
    Conflict(String),
    /// Signing is enabled but no key is available.
    Unsigned,
    /// The requested memory does not exist.
    NotFound(String),
    /// A document on disk could not be parsed.
    Parse(String),
    /// Filesystem error.
    Io(String),
    /// Index/database error.
    Db(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Invalid(vs) => {
                let joined = vs
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                write!(f, "invalid memory: {joined}")
            }
            Error::Conflict(m) => write!(f, "conflict: {m}"),
            Error::Unsigned => write!(f, "signing enabled but no MARROW_HMAC_KEY available"),
            Error::NotFound(id) => write!(f, "memory not found: {id}"),
            Error::Parse(m) => write!(f, "parse error: {m}"),
            Error::Io(m) => write!(f, "io error: {m}"),
            Error::Db(m) => write!(f, "index error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(e.to_string())
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

/// The embedding backend, built on first use rather than in [`Store::open`]: loading a local model
/// costs ~0.6 s and over a gigabyte, and most store calls (hooks, claims, reads) never embed.
enum EmbedSlot {
    Ready(Box<dyn Embedder>),
    /// No semantic backend configured, or not compiled into this binary.
    Off,
    /// Configured and compiled in, but it failed to start (the reason is kept for `doctor`).
    #[cfg_attr(not(feature = "embed-fastembed"), allow(dead_code))]
    Failed(String),
}

/// What a write does to a memory's stored vector.
enum VectorPlan {
    /// The embedded text and vector space are unchanged: keep the stored vector.
    Keep,
    /// A fresh vector and its source fingerprint.
    Put(Vec<f32>, String),
    /// Embedding was expected but failed: flag the row `needs_embedding`.
    Flag,
    /// No embedder: leave vectors alone.
    Skip,
}

/// One memory ready to commit: validated, signed, with its export path and vector plan.
pub(crate) struct Pending {
    memory: Memory,
    rel: String,
    vector: VectorPlan,
}

/// A Marrow memory store rooted at a project directory.
pub struct Store {
    root: PathBuf,
    conn: Connection,
    pub(crate) config: Config,
    key: Option<Vec<u8>>,
    embedder: OnceCell<EmbedSlot>,
    /// The most recent embedding failure, surfaced by [`Store::embedder_error`].
    embed_error: RefCell<Option<String>>,
    /// Every stored vector, loaded on first need (see [`crate::vecindex`]).
    vectors: RefCell<Option<VecIndex>>,
    episodic: RefCell<EpisodicLog>,
    pub(crate) distiller: Box<dyn crate::consolidate::Distiller>,
    /// Who this handle reads as; `None` is the local store owner. See [`Store::set_viewer`].
    viewer: RefCell<Option<Viewer>>,
    /// The tool or surface reads are attributed to in the read audit.
    via: RefCell<String>,
    /// This device's signing identity, loaded on first write.
    identity: OnceCell<Option<Identity>>,
}

/// Resolve the effective store root: if `start` has no `.marrow`, walk up to the nearest ancestor
/// that does, so launching from a subdirectory still opens the project's brain instead of a new
/// empty one. Falls back to `start` when no ancestor store exists.
fn resolve_root(start: &Path) -> PathBuf {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    if start.join(".marrow").is_dir() {
        return start;
    }
    let mut cur = start.as_path();
    while let Some(parent) = cur.parent() {
        if parent.join(".marrow").is_dir() {
            return parent.to_path_buf();
        }
        cur = parent;
    }
    start
}

/// Map a constraint failure (the unique active-decision index) to a domain conflict.
fn conflict_or_db(e: rusqlite::Error, memory: &Memory) -> Error {
    match &e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => {
            Error::Conflict(format!(
                "an active decision already owns topic '{}' in project '{}'; use mem_supersede to update it, or choose a more precise topic",
                memory.frontmatter.topic.as_deref().unwrap_or(""),
                memory.frontmatter.scope.project_id
            ))
        }
        _ => Error::Db(e.to_string()),
    }
}

/// Meta key: writes since the last consolidation pass.
const WRITES_KEY: &str = "writes_since_consolidation";

impl Store {
    /// Initialize a new store under `root/.marrow`, creating the layout and config.
    pub fn init(root: impl AsRef<Path>) -> Result<Store, Error> {
        let root = root.as_ref().to_path_buf();
        let marrow = root.join(".marrow");
        fs::create_dir_all(marrow.join("memory"))?;
        fs::create_dir_all(marrow.join(".index"))?;
        let config = Config::default();
        if !marrow.join(".marrow.toml").exists() {
            fs::write(marrow.join(".marrow.toml"), config.to_toml())?;
        }
        Self::open(root)
    }

    /// Open an existing store, creating or migrating the index schema if needed. Cheap: the
    /// embedding model is not loaded until something needs a vector.
    pub fn open(root: impl AsRef<Path>) -> Result<Store, Error> {
        let root = resolve_root(root.as_ref());
        let marrow = root.join(".marrow");
        let config = match fs::read_to_string(marrow.join(".marrow.toml")) {
            Ok(t) => Config::from_toml(&t).map_err(|e| Error::Parse(e.to_string()))?,
            Err(_) => Config::default(),
        };
        fs::create_dir_all(marrow.join(".index"))?;
        let conn = Connection::open(marrow.join(".index/sqlite.db"))?;
        // Another writer (a hook, a second session) may hold the lock; wait for it rather than
        // failing the open.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        index::configure(&conn)?;
        let before = index::init_schema(&conn)?;
        let key = if config.sign {
            std::env::var("MARROW_HMAC_KEY")
                .ok()
                .map(|s| s.into_bytes())
        } else {
            None
        };
        let distiller = crate::consolidate::build_distiller(&config);
        let episodic = EpisodicLog::open(&root).map_err(|e| Error::Io(e.to_string()))?;
        let store = Store {
            root,
            conn,
            config,
            key,
            embedder: OnceCell::new(),
            embed_error: RefCell::new(None),
            vectors: RefCell::new(None),
            episodic: RefCell::new(episodic),
            distiller,
            viewer: RefCell::new(None),
            via: RefCell::new("api".into()),
            identity: OnceCell::new(),
        };
        if before < 2 {
            // One fold of the ledger moves the state that used to be re-folded on every call
            // (live claims, the consolidation counter) into indexed tables.
            let history = store.history()?;
            store.import_claims(&history)?;
            store.import_write_counter(&history)?;
        }
        Ok(store)
    }

    /// Read as `viewer` from now on (`None` = the local store owner, who sees everything), with
    /// reads attributed to `via` in the audit. Every retrieval lane of this handle honours it.
    pub fn set_viewer(&self, viewer: Option<Viewer>, via: &str) {
        *self.viewer.borrow_mut() = viewer;
        *self.via.borrow_mut() = via.to_string();
    }

    /// The viewer this handle reads as (`None` = the local store owner).
    pub fn viewer(&self) -> Option<Viewer> {
        self.viewer.borrow().clone()
    }

    pub(crate) fn via(&self) -> String {
        self.via.borrow().clone()
    }

    /// Use this signing identity instead of the device's (tests, embedding).
    pub fn set_identity(&mut self, identity: Identity) {
        self.identity = OnceCell::from(Some(identity));
    }

    /// The device identity, created on first use. `None` if the key cannot be loaded or created:
    /// writes then go unsigned (and read as unverified) rather than failing.
    pub(crate) fn identity(&self) -> Option<&Identity> {
        self.identity
            .get_or_init(|| {
                #[cfg(test)]
                let home = std::env::temp_dir().join("marrow-store-unit-home");
                #[cfg(not(test))]
                let home = crate::identity::marrow_home();
                Identity::load_or_create_in(&home).ok()
            })
            .as_ref()
    }

    /// The principal acting through this handle: the viewer's, else this device's identity.
    pub fn principal(&self) -> String {
        if let Some(v) = self.viewer.borrow().as_ref() {
            return v.principal.clone();
        }
        self.identity()
            .map(|i| i.principal())
            .unwrap_or_else(|| "local".into())
    }

    /// `q` with this handle's viewer applied (it overrides any viewer the caller put in `q`).
    pub(crate) fn scoped(&self, q: &Query) -> Query {
        let mut q = q.clone();
        if let Some(v) = self.viewer.borrow().clone() {
            q.viewer = Some(v);
        }
        q
    }

    /// Append an event to the episodic / audit ledger.
    pub(crate) fn record(&self, ev: NewEvent) -> Result<(), Error> {
        self.episodic
            .borrow_mut()
            .append(ev)
            .map_err(|e| Error::Io(e.to_string()))?;
        Ok(())
    }

    /// Record an arbitrary agent-authored episodic event (e.g. an observation or correction).
    pub fn log_event(&self, kind: &str, actor: &str, summary: &str) -> Result<(), Error> {
        self.record(NewEvent::new(kind, actor, summary))
    }

    /// Record a retrieval: which memory ids were recalled for a query. This is what makes an
    /// answer traceable back to the knowledge that produced it, and it is also what teaches the
    /// brain which memories are worth reaching for — see [`Store::recall_counts`].
    pub fn log_retrieval(&self, actor: &str, query: &str, ids: &[String]) -> Result<(), Error> {
        let mut ev = NewEvent::new(
            "retrieve",
            actor,
            &format!(
                "recalled '{query}' → {} memor{}",
                ids.len(),
                if ids.len() == 1 { "y" } else { "ies" }
            ),
        );
        ev.data = serde_json::json!({ "query": query, "ids": ids });
        let tx = self.conn.unchecked_transaction()?;
        index::bump_recalls(&tx, ids)?;
        tx.commit()?;
        self.record(ev)
    }

    /// How many times each memory has been recalled. A memory that keeps proving useful is easier
    /// to recall again; one nobody ever reaches for stays where it is.
    pub fn recall_counts(&self) -> Result<HashMap<String, u32>, Error> {
        Ok(index::recall_counts(&self.conn)?.into_iter().collect())
    }

    /// Rebuild the recall counts from the episodic ledger. Every retrieval Marrow has ever served
    /// is already recorded there, so a store that predates the counts still knows its own history.
    pub fn rebuild_recall_counts(&self) -> Result<usize, Error> {
        let mut counts: HashMap<String, u32> = HashMap::new();
        for ev in self.history()? {
            if ev.kind != "retrieve" {
                continue;
            }
            for id in ev.data["ids"].as_array().into_iter().flatten() {
                if let Some(id) = id.as_str() {
                    *counts.entry(id.to_string()).or_default() += 1;
                }
            }
        }
        let flat: Vec<(String, u32)> = counts.into_iter().collect();
        let tx = self.conn.unchecked_transaction()?;
        index::reset_recalls(&tx, &flat)?;
        tx.commit()?;
        Ok(flat.len())
    }

    /// Append an event carrying a structured payload. Used by the coordination plane
    /// (claims, activity) so events round-trip through the same tamper-evident ledger.
    pub(crate) fn log_data(
        &self,
        kind: &str,
        actor: &str,
        summary: &str,
        data: serde_json::Value,
    ) -> Result<(), Error> {
        let mut ev = NewEvent::new(kind, actor, summary);
        ev.data = data;
        self.record(ev)
    }

    /// The SQLite connection, for sibling modules (coordination, consolidation).
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// The full episodic / audit history, oldest first.
    pub fn history(&self) -> Result<Vec<Event>, Error> {
        self.episodic
            .borrow()
            .read_all()
            .map_err(|e| Error::Io(e.to_string()))
    }

    /// The newest `limit` events, oldest first, without reading the whole ledger.
    pub fn tail(&self, limit: usize) -> Result<Vec<Event>, Error> {
        self.episodic
            .borrow()
            .tail(limit)
            .map_err(|e| Error::Io(e.to_string()))
    }

    /// `events` as this handle's viewer may see them. The store owner sees everything. Anyone else
    /// sees events about memories they may read and coordination (claims, progress), never recall
    /// queries, messages or session goals, and never the raw `data`.
    pub fn visible_events(&self, events: Vec<Event>) -> Result<Vec<Event>, Error> {
        if self.viewer().is_none_or(|v| v.is_owner_of_store) {
            return Ok(events);
        }
        let q = self.scoped(&Query::default());
        let now = util::now_rfc3339();
        let mut seen: HashMap<String, bool> = HashMap::new();
        let mut out = Vec::new();
        for mut e in events {
            let keep = match e.memory_id.as_deref() {
                Some(id) => match seen.get(id) {
                    Some(v) => *v,
                    None => {
                        let v = index::visible_one(&self.conn, id, &q, &now)?.is_some();
                        seen.insert(id.to_string(), v);
                        v
                    }
                },
                None => matches!(e.kind.as_str(), "claim" | "release" | "renew" | "progress"),
            };
            if keep && !matches!(e.kind.as_str(), "retrieve" | "message" | "session_started") {
                e.data = serde_json::Value::Null;
                out.push(e);
            }
        }
        Ok(out)
    }

    /// Verify the audit chain. `Ok(())` if intact, else the `seq` of the first broken entry.
    pub fn verify_log(&self) -> Result<(), u64> {
        self.episodic.borrow().verify()
    }

    /// Override the signing key (mainly for tests and embedding).
    pub fn set_key(&mut self, key: impl Into<Vec<u8>>) {
        self.key = Some(key.into());
    }

    /// Inject an embedder (used by tests and embedding integrations).
    pub fn set_embedder(&mut self, embedder: Box<dyn Embedder>) {
        self.embedder = OnceCell::from(EmbedSlot::Ready(embedder));
        *self.vectors.get_mut() = None;
    }

    /// Inject a distiller (used by tests and to plug in an LLM-backed consolidator).
    pub fn set_distiller(&mut self, distiller: Box<dyn crate::consolidate::Distiller>) {
        self.distiller = distiller;
    }

    /// The project root this store is anchored to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The configured embedding backend ("none"/"hash" = keyword search).
    pub fn embedding_provider(&self) -> &str {
        &self.config.embedding.provider
    }

    /// Whether semantic retrieval is usable in this process: an embedder was injected or built, or
    /// the configured backend is compiled in and has not failed. Answering does not load the model.
    pub fn semantic_active(&self) -> bool {
        match self.embedder.get() {
            Some(EmbedSlot::Ready(_)) => true,
            Some(_) => false,
            None => provider_compiled(&self.config.embedding.provider),
        }
    }

    /// Why semantic search is degraded, if it is: the backend failed to start, or the last embed
    /// failed. `None` when healthy (or simply not configured).
    pub fn embedder_error(&self) -> Option<String> {
        if let Some(EmbedSlot::Failed(reason)) = self.embedder.get() {
            return Some(reason.clone());
        }
        self.embed_error.borrow().clone()
    }

    /// The embedder, building it on first use.
    pub(crate) fn embedder(&self) -> Option<&dyn Embedder> {
        match self.embedder.get_or_init(|| build_embedder(&self.config)) {
            EmbedSlot::Ready(e) => Some(e.as_ref()),
            _ => None,
        }
    }

    fn memory_dir(&self) -> PathBuf {
        self.root.join(".marrow/memory")
    }

    /// Relative path (within `memory/`) for a memory: `<kind>/<id>.md`.
    fn rel_path(memory: &Memory) -> String {
        format!(
            "{}/{}.md",
            kind_str(memory.frontmatter.kind),
            memory.frontmatter.id
        )
    }

    /// Fill in id, timestamps, and project, then validate.
    fn stamp(&self, memory: &mut Memory) -> Result<(), Error> {
        let now = util::now_rfc3339();
        let fm = &mut memory.frontmatter;
        if fm.id.trim().is_empty() {
            fm.id = Ulid::new().to_string();
        }
        if fm.created_at.trim().is_empty() {
            fm.created_at = now.clone();
        }
        fm.updated_at = now;
        if fm.scope.project_id.trim().is_empty() {
            fm.scope.project_id = self.config.project_id.clone();
        }
        validate(memory).map_err(Error::Invalid)
    }

    /// Sign with this device's Ed25519 identity (and the shared HMAC when configured). The signer
    /// is set first because the signed bytes cover it.
    pub(crate) fn sign(&self, memory: &mut Memory) -> Result<(), Error> {
        sign_with(self.identity(), self.hmac_key()?, memory);
        Ok(())
    }

    /// The shared HMAC key when signing is configured; an error if it is configured without one.
    fn hmac_key(&self) -> Result<Option<&[u8]>, Error> {
        if !self.config.sign {
            return Ok(None);
        }
        self.key.as_deref().map(Some).ok_or(Error::Unsigned)
    }

    /// A new memory belongs to whoever writes it and starts private; an existing one keeps both.
    fn own(&self, memory: &mut Memory) -> Result<(), Error> {
        let fresh = index::path_of(&self.conn, &memory.frontmatter.id)?.is_none();
        let fm = &mut memory.frontmatter;
        if fm.owner.is_none() {
            fm.owner = Some(self.principal());
        }
        if fm.visibility.is_none() && fresh {
            fm.visibility = Some(Visibility::Private);
        }
        Ok(())
    }

    /// Decide what a write does to the memory's vector. Runs the model only when the embedded text
    /// (or the vector space) changed, so status flips and supersedes never re-embed.
    fn plan_vector(&self, memory: &Memory) -> VectorPlan {
        let embedder = match self.embedder.get_or_init(|| build_embedder(&self.config)) {
            EmbedSlot::Ready(e) => e,
            EmbedSlot::Failed(_) => return VectorPlan::Flag,
            EmbedSlot::Off => return VectorPlan::Skip,
        };
        let text = embed_text(memory);
        let src = vector_src(&embedder.space(), &text);
        if index::vector_src(&self.conn, &memory.frontmatter.id)
            .ok()
            .flatten()
            .is_some_and(|s| s == src)
        {
            return VectorPlan::Keep;
        }
        match embedder.embed_passages(std::slice::from_ref(&text)) {
            Ok(mut v) if v.len() == 1 => VectorPlan::Put(v.remove(0), src),
            Ok(_) => self.embed_failed("backend returned the wrong number of vectors".into()),
            Err(e) => self.embed_failed(e.to_string()),
        }
    }

    /// [`Store::plan_vector`] without running the model: keep a current vector, flag the rest.
    fn plan_cached_vector(&self, memory: &Memory) -> VectorPlan {
        let space = match self.embedder.get_or_init(|| build_embedder(&self.config)) {
            EmbedSlot::Ready(e) => e.space(),
            EmbedSlot::Failed(_) => return VectorPlan::Flag,
            EmbedSlot::Off => return VectorPlan::Skip,
        };
        let src = vector_src(&space, &embed_text(memory));
        match index::vector_src(&self.conn, &memory.frontmatter.id) {
            Ok(Some(s)) if s == src => VectorPlan::Keep,
            _ => VectorPlan::Flag,
        }
    }

    fn embed_failed(&self, reason: String) -> VectorPlan {
        *self.embed_error.borrow_mut() = Some(reason);
        VectorPlan::Flag
    }

    pub(crate) fn pending(&self, memory: &Memory) -> Pending {
        Pending {
            rel: Self::rel_path(memory),
            vector: self.plan_vector(memory),
            memory: memory.clone(),
        }
    }

    /// Commit memories in ONE transaction (rows, vectors, the write counter), then export their
    /// markdown and keep the in-process vector index in step. A failed commit changes nothing.
    pub(crate) fn commit(&self, items: Vec<Pending>) -> Result<(), Error> {
        let mut stale_files = Vec::new();
        {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            for p in &items {
                let id = &p.memory.frontmatter.id;
                if let Some(old) = index::path_of(&tx, id)? {
                    if old != p.rel {
                        stale_files.push(old);
                    }
                }
                index::upsert(&tx, &row_of(&p.memory, &p.rel))
                    .map_err(|e| conflict_or_db(e, &p.memory))?;
                match &p.vector {
                    VectorPlan::Keep => index::set_needs_embedding(&tx, id, false)?,
                    VectorPlan::Put(v, src) => {
                        index::upsert_vector(&tx, id, v, src)?;
                        index::set_needs_embedding(&tx, id, false)?;
                    }
                    VectorPlan::Flag => index::set_needs_embedding(&tx, id, true)?,
                    VectorPlan::Skip => {}
                }
            }
            let writes = index::meta_get(&tx, WRITES_KEY)?
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            index::meta_set(&tx, WRITES_KEY, &(writes + items.len()).to_string())?;
            tx.commit()?;
        }
        for p in &items {
            self.sync_vector(&p.memory.frontmatter.id)?;
        }
        // The rows are committed and are what every read serves; the markdown is their export.
        for p in &items {
            let abs = self.memory_dir().join(&p.rel);
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
            }
            atomic_write(&abs, &to_markdown(&p.memory)).map_err(|e| {
                Error::Io(format!(
                    "saved {} but its markdown export failed: {e}",
                    p.memory.frontmatter.id
                ))
            })?;
        }
        // A memory's file lives under its kind, so changing the kind moves the file. Drop the copy
        // at the old path, or the id would exist twice on disk and a later reindex could pick either.
        for old in stale_files {
            let _ = fs::remove_file(self.memory_dir().join(old));
        }
        Ok(())
    }

    /// Bulk-load memories in ONE transaction: the import path for transcripts and benchmarks. Each
    /// memory's id is derived from its first `provenance.sources` entry, so re-importing the same
    /// source is a no-op. New memories are team-visible and owned by this handle's principal unless
    /// set. No per-row ledger event (the caller logs one summary), no consolidation counter bump,
    /// no embedding: the rows are left for [`Store::embed_pending`] to embed in batches. Signing
    /// and the markdown export run on worker threads, the export alongside the transaction and
    /// without fsync. Returns how many were new.
    // ponytail: if the transaction fails after the export, the files are ahead of the rows until
    // the import is re-run (it converges); `commit` is the path with all-or-nothing exports.
    pub fn import(&self, memories: &mut [Memory]) -> Result<usize, Error> {
        let owner = self.principal();
        let mut seen = std::collections::HashSet::new();
        let mut fresh: Vec<&mut Memory> = Vec::new();
        for m in memories.iter_mut() {
            let source = m.frontmatter.provenance.sources.first().ok_or_else(|| {
                Error::Invalid(vec![Violation {
                    field: "provenance.sources".into(),
                    message: "an imported memory needs a source id".into(),
                }])
            })?;
            // A passage of a split turn carries `turn#pN` as a second source: same turn, own id.
            let key = m.frontmatter.provenance.sources.get(1).unwrap_or(source);
            let id = format!("imp_{}", hex::encode(&Sha256::digest(key)[..12]));
            if !seen.insert(id.clone()) || index::path_of(&self.conn, &id)?.is_some() {
                continue;
            }
            m.frontmatter.id = id;
            m.frontmatter.owner.get_or_insert_with(|| owner.clone());
            m.frontmatter.visibility.get_or_insert(Visibility::Team);
            self.stamp(m)?;
            fresh.push(m);
        }
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
        let per = fresh.len().div_ceil(threads).max(1);
        let (identity, hmac) = (self.identity(), self.hmac_key()?);
        let rows: Vec<IndexRow> = std::thread::scope(|s| {
            let jobs: Vec<_> = fresh
                .chunks_mut(per)
                .map(|chunk| {
                    s.spawn(move || {
                        chunk
                            .iter_mut()
                            .map(|m| {
                                sign_with(identity, hmac, m);
                                row_of(m, &Self::rel_path(m))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            jobs.into_iter()
                .flat_map(|j| j.join().expect("import signing thread panicked"))
                .collect()
        });
        let dir = self.memory_dir();
        let parents: std::collections::HashSet<_> = rows
            .iter()
            .filter_map(|r| dir.join(&r.path).parent().map(Path::to_path_buf))
            .collect();
        for parent in parents {
            fs::create_dir_all(parent)?;
        }
        std::thread::scope(|s| {
            let writers: Vec<_> = rows
                .chunks(per)
                .map(|chunk| {
                    let dir = &dir;
                    s.spawn(move || {
                        chunk
                            .iter()
                            .try_for_each(|r| fs::write(dir.join(&r.path), &r.doc))
                    })
                })
                .collect();
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let added = index::bulk_insert(&tx, &rows)?;
            tx.commit()?;
            for w in writers {
                w.join()
                    .map_err(|_| Error::Io("import export thread panicked".into()))??;
            }
            Ok(added)
        })
    }

    /// Validate, sign, persist in one transaction, export, and audit a memory. Returns its id.
    pub fn write(&self, memory: &mut Memory) -> Result<String, Error> {
        self.stamp(memory)?;
        self.own(memory)?;
        if let Some(existing_id) = self.enforce_unique_active_topic(memory, &[])? {
            memory.frontmatter.id = existing_id.clone();
            return Ok(existing_id);
        }
        self.sign(memory)?;
        self.commit(vec![self.pending(memory)])?;
        let fm = &memory.frontmatter;
        let summary = format!(
            "wrote {} '{}'",
            kind_str(fm.kind),
            fm.topic.as_deref().unwrap_or(&fm.id)
        );
        self.record(NewEvent::new("write", &fm.provenance.written_by, &summary).memory(&fm.id))?;
        Ok(memory.frontmatter.id.clone())
    }

    /// Write a memory anchored to a code symbol: seeds a structural fingerprint of the symbol
    /// so the memory can be staleness-checked, then writes it. Shared by the CLI, MCP, and web.
    pub fn write_anchored(
        &self,
        repo_root: &Path,
        file: &str,
        symbol: &str,
        memory: &mut Memory,
    ) -> Result<String, Error> {
        let core = marrow_core::seed_anchor(repo_root, file, symbol)
            .ok_or_else(|| Error::NotFound(format!("symbol {symbol} in {file}")))?;
        Self::attach_anchor(memory, core);
        self.write(memory)
    }

    /// Anchor every resolvable `file::symbol` reference named by a memory, then write it. Invalid
    /// passing mentions are ignored; exact code references that resolve become independent stale
    /// detectors instead of silently anchoring only the first symbol.
    pub fn write_auto_anchored(
        &self,
        repo_root: &Path,
        refs: &[(String, String)],
        memory: &mut Memory,
    ) -> Result<String, Error> {
        for (file, symbol) in refs {
            if let Some(core) = marrow_core::seed_anchor(repo_root, file, symbol) {
                Self::attach_anchor(memory, core);
            }
        }
        self.write(memory)
    }

    fn attach_anchor(memory: &mut Memory, core: marrow_core::Anchor) {
        let joined = format!("{}::{}", core.file_path, core.symbol);
        if !memory
            .frontmatter
            .refs
            .iter()
            .any(|reference| reference.kind == RefKind::Symbol && reference.value == joined)
        {
            memory.frontmatter.refs.push(Ref {
                kind: RefKind::Symbol,
                value: joined,
            });
        }
        if memory
            .frontmatter
            .code_anchors
            .iter()
            .any(|anchor| anchor.file_path == core.file_path && anchor.symbol == core.symbol)
        {
            return;
        }
        memory.frontmatter.code_anchors.push(CodeAnchor {
            file_path: core.file_path,
            symbol: core.symbol,
            snippet: core.snippet,
            fingerprint: core.fingerprint,
            norm: core.norm,
        });
    }

    /// Edit a memory in place, keeping its id and lineage: update topic, body, and/or tags, then
    /// re-index, re-embed (only if the text changed), and export. Returns false if there is no such
    /// memory.
    pub fn update(
        &self,
        id: &str,
        topic: Option<String>,
        body: Option<String>,
        tags: Option<Vec<String>>,
    ) -> Result<bool, Error> {
        let Some(mut memory) = self.read_visible(id)? else {
            return Ok(false);
        };
        if let Some(t) = topic {
            memory.frontmatter.topic = (!t.trim().is_empty()).then_some(t);
        }
        if let Some(b) = body {
            memory.body = b;
        }
        if let Some(tg) = tags {
            memory.frontmatter.tags = tg;
        }
        memory.frontmatter.updated_at = util::now_rfc3339();
        validate(&memory).map_err(Error::Invalid)?;
        // An edit may rename a decision onto a topic another active decision owns. An identical
        // body under that topic is not a conflict for an edit; it just stays a separate memory.
        let _ = self.enforce_unique_active_topic(&memory, &[id])?;
        self.sign(&mut memory)?;
        self.commit(vec![self.pending(&memory)])?;
        let summary = format!(
            "edited '{}'",
            memory.frontmatter.topic.as_deref().unwrap_or(id)
        );
        self.record(NewEvent::new("edit", "web", &summary).memory(id))?;
        Ok(true)
    }

    /// Delete a memory outright: remove its row, embedding, recall count, and markdown file.
    /// Returns false if there is no such memory.
    pub fn delete(&self, id: &str) -> Result<bool, Error> {
        if self.read_visible(id)?.is_none() {
            return Ok(false);
        }
        let Some(rel) = index::path_of(&self.conn, id)? else {
            return Ok(false);
        };
        let tx = self.conn.unchecked_transaction()?;
        index::delete(&tx, id)?;
        tx.commit()?;
        self.sync_vector(id)?;
        let _ = fs::remove_file(self.memory_dir().join(rel));
        self.record(NewEvent::new("delete", "web", &format!("deleted {id}")).memory(id))?;
        Ok(true)
    }

    /// Active decisions are versioned nodes: at most one per (topic, project), compared
    /// case-insensitively (the partial unique index enforces the same rule inside SQLite). Facts and
    /// entities may share a topic as a deliberate cluster, but an exact repeated write of any kind
    /// is idempotent rather than growing the store.
    ///
    /// Returns the existing id for an exact retry. `ignore` lists ids that are not competitors (the
    /// memory being superseded or edited).
    pub(crate) fn enforce_unique_active_topic(
        &self,
        memory: &Memory,
        ignore: &[&str],
    ) -> Result<Option<String>, Error> {
        let fm = &memory.frontmatter;
        if fm.status != Status::Active {
            return Ok(None);
        }
        let Some(topic) = fm.topic.as_deref().filter(|t| !t.trim().is_empty()) else {
            return Ok(None);
        };
        let mut skip = ignore.to_vec();
        skip.push(&fm.id);
        let Some((existing, body)) = index::topic_owner(
            &self.conn,
            &fm.scope.project_id,
            kind_str(fm.kind),
            topic,
            &skip,
            match fm.visibility() {
                Visibility::Team => ("team", ""),
                Visibility::Private => ("private", fm.owner.as_deref().unwrap_or("")),
            },
        )?
        else {
            return Ok(None);
        };
        let normalize = |body: &str| body.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalize(&body) == normalize(&memory.body) {
            return Ok(Some(existing));
        }
        if fm.kind != MemoryKind::Decision {
            return Ok(None);
        }
        Err(Error::Conflict(format!(
            "active decision {existing} already owns topic '{topic}' in project '{}'; use mem_supersede(id=\"{existing}\", ...) to update it, or choose a more precise topic",
            fm.scope.project_id
        )))
    }

    /// Read a memory by id, if present. Served entirely from the index row: the row carries the full
    /// serialized document, so the exported markdown file is never read. The row is the source of
    /// truth for reads, so an out-of-band edit to a markdown file on disk is invisible to `read`
    /// until a `reindex` rebuilds the rows from disk.
    ///
    /// A memory the viewer may not see reads exactly like a missing one. A read of someone else's
    /// memory is recorded in the read audit.
    pub fn read(&self, id: &str) -> Result<Option<Memory>, Error> {
        let memory = self.read_visible(id)?;
        if let Some(m) = &memory {
            self.note_reads([(id, m.frontmatter.owner.as_deref().unwrap_or(""))])?;
        }
        Ok(memory)
    }

    /// [`Store::read`] without the audit record, for reads the store makes on its own behalf.
    pub(crate) fn read_visible(&self, id: &str) -> Result<Option<Memory>, Error> {
        let q = self.scoped(&Query::default());
        match index::visible_one(&self.conn, id, &q, &util::now_rfc3339())? {
            Some(row) => Ok(Some(self.hydrate(&row)?)),
            None => Ok(None),
        }
    }

    /// Read regardless of viewer, for store maintenance (consolidation, re-embedding).
    pub(crate) fn read_any(&self, id: &str) -> Result<Option<Memory>, Error> {
        let Some(row) = index::query_one(&self.conn, id)? else {
            return Ok(None);
        };
        Ok(Some(self.hydrate(&row)?))
    }

    /// The memories recorded at the same moment as `id` and visible under `q`, in insertion order:
    /// for an imported turn, all of its passages. Lets a passage hit be widened to its whole turn.
    pub fn same_moment(&self, id: &str, q: &Query) -> Result<Vec<Memory>, Error> {
        let scoped = self.scoped(&Self::search_scope(q));
        let rows = index::same_moment(&self.conn, id, &scoped, &util::now_rfc3339())?;
        rows.iter().map(|r| self.hydrate(r)).collect()
    }

    /// Reconstruct a [`Memory`] from an index row by parsing its `doc` column, with no disk access.
    /// Rows with an empty `doc` fall back to the exported markdown file (see `IndexRow::doc`).
    fn hydrate(&self, row: &IndexRow) -> Result<Memory, Error> {
        let text = if row.doc.is_empty() {
            fs::read_to_string(self.memory_dir().join(&row.path))?
        } else {
            row.doc.clone()
        };
        marrow_memdocs::parse(&text).map_err(|e| Error::Parse(e.to_string()))
    }

    /// Lightweight listing of all indexed memories (most recent first).
    pub fn list(&self) -> Result<Vec<IndexRow>, Error> {
        Ok(index::query(
            &self.conn,
            &self.scoped(&Query::default()),
            &util::now_rfc3339(),
        )?)
    }

    /// A cheap fingerprint of the store's current state: enough to tell whether anything changed,
    /// without reading a single memory body. The dashboard polls this, so it must stay trivial.
    pub fn revision(&self) -> Result<String, Error> {
        let (where_sql, binds) = self.active_filter();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT COUNT(*), COALESCE(MAX(updated_at), '') FROM memories m {where_sql}"
        ))?;
        let (count, latest): (i64, String) = stmt
            .query_row(rusqlite::params_from_iter(binds.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        Ok(format!("{count}:{latest}"))
    }

    /// The project's feature areas with their memory counts, busiest first — the table of contents
    /// for this brain. An agent reads this before writing so it files into an area that already
    /// exists instead of inventing a near-duplicate ("auth" vs "authentication"). Memories with no
    /// area are reported under an empty name; they stay fully searchable, they're just unfiled.
    pub fn areas(&self) -> Result<Vec<(String, usize)>, Error> {
        let (where_sql, binds) = self.active_filter();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT area, COUNT(*) FROM memories m {where_sql} GROUP BY area"
        ))?;
        let mut areas: Vec<(String, usize)> = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })?
            .collect::<Result<_, _>>()?;
        areas.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(areas)
    }

    /// `WHERE` for the active memories this viewer may see (counts must not reveal hidden ones).
    fn active_filter(&self) -> (String, Vec<String>) {
        let q = self.scoped(&Query {
            status: Some(Status::Active),
            ..Query::default()
        });
        index::filters(&q, &util::now_rfc3339())
    }

    /// Structured query, loading full memories under an optional token budget.
    pub fn query(&self, q: &Query) -> Result<Vec<Memory>, Error> {
        let rows = index::query(&self.conn, &self.scoped(q), &util::now_rfc3339())?;
        self.load_budgeted(rows, q.max_tokens, None)
    }

    /// Run `f` over the in-process vector index, loading it (one query) on first use and reloading
    /// it when another connection has committed since.
    pub(crate) fn with_vectors<R>(&self, f: impl FnOnce(&VecIndex) -> R) -> Result<R, Error> {
        let dv = vecindex::data_version(&self.conn)?;
        let mut slot = self.vectors.borrow_mut();
        let fresh = slot.as_ref().is_some_and(|ix| ix.data_version == dv);
        if !fresh {
            *slot = Some(VecIndex::load(&self.conn)?);
        }
        match slot.as_ref() {
            Some(ix) => Ok(f(ix)),
            None => Err(Error::Db("vector index unavailable".into())),
        }
    }

    /// Bring one memory's entry in the loaded vector index up to date after this store wrote it.
    fn sync_vector(&self, id: &str) -> Result<(), Error> {
        let mut slot = self.vectors.borrow_mut();
        let Some(ix) = slot.as_mut() else {
            return Ok(()); // not loaded yet: the first load will read the committed state
        };
        match vecindex::load_one(&self.conn, id)? {
            Some((meta, Some(v))) => ix.upsert(id, meta, v),
            Some((meta, None)) => {
                ix.set_meta(id, meta);
                ix.remove(id);
            }
            None => ix.remove(id),
        }
        Ok(())
    }

    /// The stored embedding vector (unit length) for every active memory, so meaning can be
    /// compared across stores (e.g. cross-project links in the hive). Empty when the store has no
    /// embeddings.
    pub fn vectors(&self) -> Result<Vec<(String, Vec<f32>)>, Error> {
        let access = self.access(&Query::default())?;
        self.with_vectors(|ix| {
            ix.iter()
                .filter(|(id, m, _)| m.status == "active" && access.sees(id, m))
                .map(|(id, _, v)| (id.to_string(), v.to_vec()))
                .collect()
        })
    }

    /// Keyword-lane retrieval candidates for `text`, capped at `limit`: the FTS/BM25 hits, topic-tier
    /// reranked, exactly as [`Store::search`]'s keyword lane produces them — but returned raw, before
    /// any semantic fusion, as a primitive for the backend port.
    pub(crate) fn keyword_candidates(
        &self,
        text: &str,
        limit: usize,
    ) -> Result<Vec<IndexRow>, Error> {
        self.keyword_candidates_in(text, &Query::default(), limit)
    }

    fn keyword_candidates_in(
        &self,
        text: &str,
        scope: &Query,
        limit: usize,
    ) -> Result<Vec<IndexRow>, Error> {
        let now = util::now_rfc3339();
        let scope = self.scoped(scope);
        let candidates = index::search(&self.conn, text, &scope, &now, index::KEYWORD_POOL)?;
        let mut ranked = crate::rank::rerank(candidates, text);
        ranked.truncate(limit);
        Ok(ranked)
    }

    /// The `top_k` memories nearest `seed` by cosine that pass the structured `filter`, as
    /// `(id, score)`. The filter is applied BEFORE the top-k (post-filtering a global top-k would
    /// drop matching-but-lower-cosine rows). Empty when the store has no embeddings.
    pub(crate) fn vector_candidates(
        &self,
        seed: &[f32],
        top_k: usize,
        filter: &Query,
    ) -> Result<Vec<(String, f32)>, Error> {
        let now = util::now_rfc3339();
        let filter = self.scoped(filter);
        let access = Access::resolve(self, &filter, &now)?;
        self.with_vectors(|ix| {
            ix.top_k(seed, top_k, |id, m| {
                m.matches(&filter, &now) && access.sees(id, m)
            })
        })
    }

    /// The vector-lane permission filter for this handle's viewer (or `q`'s).
    pub(crate) fn access(&self, q: &Query) -> Result<Access, Error> {
        Access::resolve(self, &self.scoped(q), &util::now_rfc3339())
    }

    /// Assemble the bounded recall corpus: the keyword and vector candidates for the query, plus the
    /// edge-neighbourhood reachable from them within [`MAX_HOPS`], and their vectors. Every row it
    /// pulls is a bounded index lookup, so the work is `O(candidates + their neighbourhood)`, never
    /// `O(store)`. Every lane honours `scope` (project, kind, status, confidence, validity), so a
    /// neighbour can never come from outside the query's scope.
    pub(crate) fn bounded_corpus(
        &self,
        seeds: &[Memory],
        text: &str,
        scope: &Query,
        candidates: usize,
    ) -> Result<BoundedCorpus, Error> {
        let half = candidates.div_ceil(2);
        let scope = &self.scoped(scope);
        let mut neigh = Neighborhood::new(self, scope.clone())?;
        let mut selected: std::collections::BTreeMap<String, IndexRow> =
            std::collections::BTreeMap::new();

        // Base lane 1 — keyword (FTS/BM25), scoped.
        neigh.stats.keyword_candidate_calls += 1;
        for row in self.keyword_candidates_in(text, scope, half)? {
            selected.entry(row.id.clone()).or_insert(row);
        }
        // Base lane 2 — vector top-k, scoped. Skipped (and the model never loaded) when the store
        // holds no vectors.
        if self.with_vectors(|ix| ix.len())? > 0 {
            if let Some(embedder) = self.embedder() {
                if let Ok(qvec) = embedder.embed_query(text) {
                    for (id, _) in self.vector_candidates(&qvec, half, scope)? {
                        if let std::collections::btree_map::Entry::Vacant(entry) =
                            selected.entry(id)
                        {
                            if let Some(row) = neigh.row(entry.key())? {
                                entry.insert(row);
                            }
                        }
                    }
                }
            }
        }
        // Seeds are the retrieval result proper; anchor them even if the lanes above capped them out.
        for seed in seeds {
            if let Some(row) = neigh.row(&seed.frontmatter.id)? {
                selected.entry(seed.frontmatter.id.clone()).or_insert(row);
            }
        }
        neigh.stats.base_candidates = selected.len();

        // Expand the edge-neighbourhood outward. `MAX_HOPS` rings is exactly how far activation can
        // travel, so this holds every node the spread can reach — no more.
        let mut frontier: Vec<String> = selected.keys().cloned().collect();
        for _ in 0..MAX_HOPS {
            let mut next: Vec<String> = Vec::new();
            for id in &frontier {
                neigh.stats.neighbor_expansions += 1;
                neigh.expand(id, &mut selected, &mut next)?;
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }

        neigh.stats.corpus_nodes = selected.len();
        let vectors: HashMap<String, Vec<f32>> = self.with_vectors(|ix| {
            selected
                .keys()
                .filter_map(|id| ix.get(id).map(|v| (id.clone(), v.to_vec())))
                .collect()
        })?;
        let rows: Vec<IndexRow> = selected.into_values().collect();
        Ok(BoundedCorpus {
            rows,
            vectors,
            hub_tags: neigh.hub_tags,
            stats: neigh.stats,
        })
    }

    /// Semantic neighbours: for each active memory, up to `top_k` others whose embedding cosine is
    /// at least `min_sim`. Each pair appears once. Empty when the store has no embeddings.
    pub fn related(&self, top_k: usize, min_sim: f32) -> Result<Vec<(String, String, f32)>, Error> {
        // ponytail: all-pairs brute force, O(N² · dim) — ~0.1 s at 1k memories. Precompute per-node
        // neighbours on write if the dashboard ever needs this at 10k+.
        let access = self.access(&Query::default())?;
        self.with_vectors(|ix| {
            let mut edges = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for (id, meta, v) in ix.iter() {
                if meta.status != "active" || !access.sees(id, meta) {
                    continue;
                }
                for (target, sim) in ix.top_k(v, top_k + 1, |t, m| {
                    t != id && m.status == "active" && access.sees(t, m)
                }) {
                    if sim < min_sim {
                        continue;
                    }
                    let (lo, hi) = if id < target.as_str() {
                        (id.to_string(), target)
                    } else {
                        (target, id.to_string())
                    };
                    if seen.insert((lo.clone(), hi.clone())) {
                        edges.push((lo, hi, sim));
                    }
                }
            }
            edges
        })
    }

    /// The `[enrich]` settings (LLM-assisted storing).
    pub fn enrich_config(&self) -> &crate::config::EnrichConfig {
        &self.config.enrich
    }

    /// Configured response-rendering mode (full bodies vs terse budgeted lines).
    pub fn retrieval_mode(&self) -> crate::config::ResponseMode {
        self.config.retrieval.response_mode
    }

    /// The scope a text search runs in: the caller's hard filters, with `topic`/`tag` removed (they
    /// are hints, see [`Store::search`]) and status defaulting to active, so superseded and
    /// deprecated memories never answer a question unless the caller asks for that status.
    pub(crate) fn search_scope(q: &Query) -> Query {
        Query {
            topic: None,
            tag: None,
            status: Some(q.status.unwrap_or(Status::Active)),
            ..q.clone()
        }
    }

    /// Hybrid search: keyword (FTS5/BM25) fused with semantic (vector cosine) via weighted
    /// RRF. `hybrid_weight` of 0 (or no embedder) is exactly keyword search.
    ///
    /// `topic` and `tag` are HINTS here, never filters, for the same reason `area` is only a
    /// boost: a caller searching by text is guessing, and a wrong guess must cost it ranking,
    /// never visibility. Answering "I know nothing" while holding the answer is the one failure
    /// a memory store cannot afford — the caller acts on the silence. Scope stays hard:
    /// `project_id`, `kind`, `status` and confidence still exclude, because those are contracts
    /// about what may be seen rather than opinions about what is relevant. Status defaults to
    /// active. Callers who want exact matching have [`Store::query`].
    ///
    /// `limit` is applied to the fused, reranked list — never to a lane before ranking.
    pub fn search(&self, text: &str, q: &Query) -> Result<Vec<Memory>, Error> {
        // Fold the hints into the query text so they widen retrieval and feed the topic-tier
        // reranker, then drop them from the structured filter so they cannot exclude anything.
        let hints: Vec<&str> = [q.topic.as_deref(), q.tag.as_deref()]
            .into_iter()
            .flatten()
            .filter(|h| !h.is_empty())
            .collect();
        let seek = if hints.is_empty() {
            text.to_string()
        } else {
            format!("{text} {}", hints.join(" "))
        };
        let scoped = self.scoped(&Self::search_scope(q));

        // Keyword lane: a bm25-ordered pool, topic-tier reranked so a strong topic match outranks a
        // merely body-dense one.
        let keyword_rows = self.keyword_candidates_in(&seek, &scoped, index::KEYWORD_POOL)?;
        let keyword: Vec<String> = keyword_rows.iter().map(|r| r.id.clone()).collect();

        let w = q
            .hybrid_weight
            .unwrap_or(self.config.embedding.default_weight);
        let semantic = if w > 0.0 {
            self.semantic_ranking(&seek, &scoped)?
        } else {
            Vec::new()
        };

        let mut fused = rrf(&keyword, &semantic, w);
        // Under a token budget the limit applies to what fits: an oversized hit is skipped, not
        // counted, so the pool stays whole until packing.
        if let (Some(limit), None) = (q.limit, q.max_tokens) {
            fused.truncate(limit);
        }
        let mut by_id: HashMap<String, IndexRow> = keyword_rows
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        let mut rows = Vec::with_capacity(fused.len());
        let now = util::now_rfc3339();
        for id in fused {
            match by_id.remove(&id) {
                Some(row) => rows.push(row),
                None => rows.extend(index::visible_one(&self.conn, &id, &scoped, &now)?),
            }
        }
        if q.context > 0 {
            rows = self.with_context(rows, &scoped, q.context)?;
        }
        self.load_budgeted(rows, q.max_tokens, q.limit)
    }

    /// Each row followed by up to `n` rows from just before it and `n` from just after it (see
    /// [`Query::context`]), every row once, at its first place.
    // ponytail: two indexed lookups per hit; batch them if a pool ever grows past a few hundred.
    fn with_context(
        &self,
        rows: Vec<IndexRow>,
        scope: &Query,
        n: usize,
    ) -> Result<Vec<IndexRow>, Error> {
        let now = util::now_rfc3339();
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(rows.len() * 3);
        for hit in rows {
            let before = index::adjacent(&self.conn, &hit.id, scope, &now, true, n)?;
            let after = index::adjacent(&self.conn, &hit.id, scope, &now, false, n)?;
            for row in std::iter::once(hit).chain(before).chain(after) {
                if seen.insert(row.id.clone()) {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }

    /// The query's semantic lane: up to `SEMANTIC_TOP_K` memories nearest the query embedding inside
    /// the scope, keeping only those at or above the similarity floor (a semantic-only match below
    /// it is noise, and every distractor costs the agent context). The model is not loaded when the
    /// store holds no vectors.
    fn semantic_ranking(&self, text: &str, scope: &Query) -> Result<Vec<String>, Error> {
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
        let qvec = embedder
            .embed_query(text)
            .map_err(|e| Error::Db(e.to_string()))?;
        Ok(self
            .vector_candidates(&qvec, SEMANTIC_TOP_K, scope)?
            .into_iter()
            .filter(|(_, score)| *score > 0.0 && *score >= floor)
            .map(|(id, _)| id)
            .collect())
    }

    /// Load `rows` in order, packing them greedily into `max_tokens`: a row that does not fit is
    /// skipped and later, smaller rows still fill the budget. The first row is always returned.
    /// At most `limit` rows.
    fn load_budgeted(
        &self,
        rows: Vec<IndexRow>,
        max_tokens: Option<usize>,
        limit: Option<usize>,
    ) -> Result<Vec<Memory>, Error> {
        let mut out = Vec::new();
        let mut used = 0usize;
        for row in rows {
            if limit.is_some_and(|n| out.len() >= n) {
                break;
            }
            let cost = estimate_tokens(&row.body) + estimate_tokens(&row.topic);
            if max_tokens.is_some_and(|budget| !out.is_empty() && used + cost > budget) {
                continue;
            }
            let memory = self.hydrate(&row)?;
            used += cost;
            out.push(memory);
        }
        self.note_reads(out.iter().map(|m| {
            (
                m.frontmatter.id.as_str(),
                m.frontmatter.owner.as_deref().unwrap_or(""),
            )
        }))?;
        Ok(out)
    }

    /// Mark `old_id` superseded (with a forward pointer) and write `new` in its place, atomically:
    /// both rows change in one transaction, so a crash can never leave two active versions or none.
    pub fn supersede(&self, old_id: &str, new: &mut Memory) -> Result<String, Error> {
        let mut old = self
            .read_visible(old_id)?
            .filter(|m| m.frontmatter.visibility() == Visibility::Team || self.may_manage(m))
            .ok_or_else(|| Error::NotFound(old_id.to_string()))?;
        // A revision of shared knowledge stays shared (hiding it would silently take the decision
        // away from the team), so it is held to the same secret scan as a promotion.
        if new.frontmatter.visibility.is_none() {
            new.frontmatter.visibility = old.frontmatter.visibility;
        }
        if new.frontmatter.visibility() == Visibility::Team {
            let found: Vec<&str> = crate::team::scan_secrets(&new.body)
                .into_iter()
                .filter(|f| f.blocking)
                .map(|f| f.kind)
                .collect();
            if !found.is_empty() {
                return Err(Error::Conflict(format!(
                    "this revision of a team memory looks like it contains secrets ({}); remove them",
                    found.join(", ")
                )));
            }
        }
        // A revision stays in the same part of the brain unless it explicitly says otherwise, so a
        // superseding memory inherits the old one's area rather than silently becoming unfiled.
        if new.frontmatter.area.is_none() {
            new.frontmatter.area = old.frontmatter.area.clone();
        }
        if !new.frontmatter.supersedes.iter().any(|s| s == old_id) {
            new.frontmatter.supersedes.push(old_id.to_string());
        }
        self.stamp(new)?;
        self.own(new)?;
        // An exact restatement of a memory that already exists becomes the successor itself.
        let retry = self.enforce_unique_active_topic(new, &[old_id])?;
        let new_id = retry.clone().unwrap_or_else(|| new.frontmatter.id.clone());
        new.frontmatter.id = new_id.clone();

        old.frontmatter.status = Status::Superseded;
        old.frontmatter.superseded_by = Some(new_id.clone());
        old.frontmatter.updated_at = util::now_rfc3339();
        self.sign(&mut old)?;
        let mut batch = vec![self.pending(&old)];
        if retry.is_none() {
            self.sign(new)?;
            batch.push(self.pending(new));
        }
        self.commit(batch)?;

        let actor = new.frontmatter.provenance.written_by.clone();
        for m in [&old, &*new] {
            let summary = format!(
                "wrote {} '{}'",
                kind_str(m.frontmatter.kind),
                m.frontmatter.topic.as_deref().unwrap_or(&m.frontmatter.id)
            );
            self.record(NewEvent::new("write", &actor, &summary).memory(&m.frontmatter.id))?;
        }
        self.record(
            NewEvent::new(
                "supersede",
                &actor,
                &format!("superseded {old_id} with {new_id}"),
            )
            .memory(&new_id),
        )?;
        Ok(new_id)
    }

    /// Commit already-modified memories in one transaction (used by consolidation).
    pub(crate) fn rewrite_batch(&self, memories: &mut [Memory]) -> Result<(), Error> {
        let now = util::now_rfc3339();
        let mut batch = Vec::with_capacity(memories.len());
        for m in memories.iter_mut() {
            m.frontmatter.updated_at = now.clone();
            validate(m).map_err(Error::Invalid)?;
            self.sign(m)?;
            batch.push(self.pending(m));
        }
        self.commit(batch)
    }

    /// Every code anchor across all memories that no longer matches the live repo.
    pub fn list_stale(&self, repo_root: &Path) -> Result<Vec<StaleHit>, Error> {
        let mut hits = Vec::new();
        let active = index::query(
            &self.conn,
            &self.scoped(&Query {
                status: Some(Status::Active),
                ..Query::default()
            }),
            &util::now_rfc3339(),
        )?;
        for row in active {
            hits.extend(check_memory(repo_root, &self.hydrate(&row)?));
        }
        Ok(hits)
    }

    /// Verify a memory's HMAC. `None` if no signing key is configured.
    pub fn verify(&self, memory: &Memory) -> Option<bool> {
        self.key.as_ref().map(|k| integrity::verify(memory, k))
    }

    /// Rebuild the index rows from the markdown files on disk (a recovery tool: SQLite is the source
    /// of truth for reads). Vectors whose text did not change are reused; the rest are flagged for
    /// [`Store::embed_pending`], which embeds them in batches. Returns the count indexed.
    pub fn reindex(&self) -> Result<usize, Error> {
        let mut memories = Vec::new();
        for path in markdown_files(&self.memory_dir()) {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(memory) = marrow_memdocs::parse(&text) else {
                continue;
            };
            let rel = path
                .strip_prefix(self.memory_dir())
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            memories.push((memory, rel));
        }
        {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            index::clear(&tx)?;
            for (memory, rel) in &memories {
                index::upsert(&tx, &row_of(memory, rel)).map_err(|e| conflict_or_db(e, memory))?;
            }
            index::prune_vectors(&tx)?;
            tx.commit()?;
        }
        let plans: Vec<(String, VectorPlan)> = memories
            .iter()
            .map(|(m, _)| (m.frontmatter.id.clone(), self.plan_cached_vector(m)))
            .collect();
        self.apply_vector_plans(plans)?;
        // `clear` wiped the counts with the rest of the derived index; the ledger still has them.
        self.rebuild_recall_counts()?;
        Ok(memories.len())
    }

    fn apply_vector_plans(&self, plans: Vec<(String, VectorPlan)>) -> Result<(), Error> {
        let tx = self.conn.unchecked_transaction()?;
        for (id, plan) in &plans {
            match plan {
                VectorPlan::Put(v, src) => {
                    index::upsert_vector(&tx, id, v, src)?;
                    index::set_needs_embedding(&tx, id, false)?;
                }
                VectorPlan::Keep => index::set_needs_embedding(&tx, id, false)?,
                VectorPlan::Flag => index::set_needs_embedding(&tx, id, true)?,
                VectorPlan::Skip => {}
            }
        }
        tx.commit()?;
        *self.vectors.borrow_mut() = None;
        Ok(())
    }

    /// Recompute and store embeddings for every memory, whatever their state. Returns the count
    /// embedded.
    pub fn reembed(&self) -> Result<usize, Error> {
        self.embed_where("1 = 1")
    }

    /// Embed only the memories that need it: never embedded, flagged after a failed embed, or
    /// embedded in a different vector space (a model change). Returns the count embedded.
    pub fn embed_pending(&self) -> Result<usize, Error> {
        let Some(space) = self.embedder().map(|e| e.space()) else {
            return Ok(0);
        };
        let space = space.replace('\'', "''");
        self.embed_where(&format!(
            "m.needs_embedding = 1 OR e.id IS NULL OR e.src NOT LIKE '{space}#%'"
        ))
    }

    /// How many memories lack a current embedding (flagged after a failed embed, or never embedded
    /// while a backend is configured). The doctor's "semantic coverage" number.
    pub fn needs_embedding_count(&self) -> Result<usize, Error> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM memories m LEFT JOIN embeddings e ON e.id = m.id
             WHERE m.needs_embedding = 1 OR e.id IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    fn embed_where(&self, predicate: &str) -> Result<usize, Error> {
        let Some(embedder) = self.embedder() else {
            return Ok(0);
        };
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT m.id FROM memories m LEFT JOIN embeddings e ON e.id = m.id WHERE {predicate}"
            ))?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let space = embedder.space();
        let mut done = 0;
        for chunk in ids.chunks(EMBED_BATCH) {
            let mut texts = Vec::with_capacity(chunk.len());
            let mut keep = Vec::with_capacity(chunk.len());
            for id in chunk {
                if let Some(m) = self.read_any(id)? {
                    texts.push(embed_text(&m));
                    keep.push(id.clone());
                }
            }
            let plans: Vec<(String, VectorPlan)> = match embedder.embed_passages(&texts) {
                Ok(vecs) if vecs.len() == texts.len() => {
                    done += vecs.len();
                    keep.into_iter()
                        .zip(vecs)
                        .zip(&texts)
                        .map(|((id, v), t)| (id, VectorPlan::Put(v, vector_src(&space, t))))
                        .collect()
                }
                Ok(_) | Err(_) => {
                    *self.embed_error.borrow_mut() =
                        Some("embedding backend failed during re-embed".into());
                    keep.into_iter().map(|id| (id, VectorPlan::Flag)).collect()
                }
            };
            self.apply_vector_plans(plans)?;
        }
        Ok(done)
    }
}

/// Whether a configured provider is compiled into this binary.
fn provider_compiled(provider: &str) -> bool {
    match provider {
        "hash" => true,
        "fastembed" => cfg!(feature = "embed-fastembed"),
        "http" => cfg!(feature = "embed-http"),
        _ => false,
    }
}

/// The flattened, indexable row for a memory exported at `rel`.
fn row_of(memory: &Memory, rel: &str) -> IndexRow {
    let fm = &memory.frontmatter;
    let tags = if fm.tags.is_empty() {
        String::new()
    } else {
        format!(",{},", fm.tags.join(","))
    };
    let expires_at = fm
        .decay
        .as_ref()
        .and_then(|d| d.expires_at.clone())
        .unwrap_or_default();
    IndexRow {
        id: fm.id.clone(),
        kind: kind_str(fm.kind).into(),
        status: status_str(fm.status).into(),
        topic: fm.topic.clone().unwrap_or_default(),
        area: fm.area.clone().unwrap_or_default(),
        project_id: fm.scope.project_id.clone(),
        written_by: fm.provenance.written_by.clone(),
        model: fm.provenance.model.clone().unwrap_or_default(),
        confidence: fm.confidence,
        created_at: fm.created_at.clone(),
        updated_at: fm.updated_at.clone(),
        expires_at,
        valid_to: fm.valid_to.clone().unwrap_or_default(),
        // Indexed in the sortable form `Query::as_of` and the context lookups compare against.
        valid_from: {
            let from = fm.valid_from.as_deref().unwrap_or(&fm.created_at);
            util::normalize_rfc3339(from).unwrap_or_else(|| from.to_string())
        },
        tags,
        path: rel.to_string(),
        body: memory.body.clone(),
        questions: fm.questions.join("\n"),
        aliases: fm.aliases.join("\n"),
        doc: to_markdown(memory),
        owner: fm.owner.clone().unwrap_or_default(),
        visibility: match fm.visibility() {
            Visibility::Private => "private".into(),
            Visibility::Team => "team".into(),
        },
        grants: fm
            .grants
            .iter()
            .map(|g| {
                (
                    g.principal.clone(),
                    g.expires_at.clone().unwrap_or_default(),
                )
            })
            .collect(),
    }
}

/// See [`Store::sign`]: Ed25519 by `identity`, plus the HMAC when `hmac` is set.
fn sign_with(identity: Option<&Identity>, hmac: Option<&[u8]>, memory: &mut Memory) {
    if let Some(id) = identity {
        memory.frontmatter.signer = Some(id.public_key_hex());
    }
    if let Some(key) = hmac {
        memory.frontmatter.hmac = Some(integrity::sign(memory, key));
    }
    if let Some(id) = identity {
        memory.frontmatter.signature = Some(id.sign_memory(memory));
    }
}

/// Memories embedded per model call (and per transaction) by `embed_pending` / `reembed`.
const EMBED_BATCH: usize = 256;

/// Upper bound on semantic candidates fed into fusion, so a `w=1` search never returns the
/// whole store.
const SEMANTIC_TOP_K: usize = 64;

/// Default size of the bounded recall candidate set (keyword lane + vector lane, split evenly).
/// Comfortably above `k * fan-out` for realistic `k`, so the neighbourhood the spread walks is fully
/// captured, yet a fixed constant — the work never grows with the store.
pub(crate) const RECALL_CANDIDATES: usize = 128;

/// Cap on how many same-topic rows one node contributes to the bounded corpus. Every realistic
/// topic cluster fits well under this, so edges are captured exactly; it exists only so a single
/// pathological super-topic cannot, by itself, pull an unbounded crowd into the corpus.
const NEIGHBOR_TOPIC_CAP: usize = 256;

/// Instrumentation for the bounded recall corpus build: proof, in a test, that the work is
/// `O(candidates + neighbourhood)` and independent of store size — never a full scan. Read only by
/// the bounds test; production recall ignores it.
#[allow(dead_code)]
#[derive(Debug, Default, Clone)]
pub(crate) struct BoundedStats {
    /// Rows in the base candidate set before edge expansion.
    pub base_candidates: usize,
    /// Total rows in the assembled corpus (base + neighbourhood).
    pub corpus_nodes: usize,
    /// Nodes expanded (one `expand` call each), bounded by the spread's fan-out.
    pub neighbor_expansions: usize,
    /// Distinct topic stars queried (memoised — one query per topic, not per node).
    pub topic_queries: usize,
    /// Distinct tag stars queried (memoised — one query per tag, not per node).
    pub tag_queries: usize,
    /// Vector-set accesses per recall. Always 1: the in-process index serves every lookup.
    pub full_vector_loads: usize,
    /// `keyword_candidates` (FTS) invocations issued while assembling the corpus.
    pub keyword_candidate_calls: usize,
}

/// The bounded recall corpus: the candidate rows, their embeddings, the global hub tags whose edges
/// must be suppressed, and how it was built.
pub(crate) struct BoundedCorpus {
    pub rows: Vec<IndexRow>,
    pub vectors: HashMap<String, Vec<f32>>,
    /// Tags that are global hubs (more than the recall fan-out of members in scope). Passed to
    /// [`EdgeCorpus`] so a hub tag whose members only partially enter the bounded corpus does not
    /// present as a small, non-hub tag and emit edges the full scan suppresses.
    ///
    /// [`EdgeCorpus`]: crate::edge::EdgeCorpus
    pub hub_tags: std::collections::HashSet<String>,
    /// Build instrumentation, read only by the bounds test.
    #[allow(dead_code)]
    pub stats: BoundedStats,
}

/// Per-recall neighbourhood loader. Every topic/tag star is memoised the first time it is asked
/// for and global hub tags are recorded as they are discovered, so a dense store costs one index
/// query per DISTINCT topic/tag — not one per node. Every lookup is restricted to `scope`.
struct Neighborhood<'a> {
    store: &'a Store,
    now: String,
    scope: Query,
    topic_star: HashMap<String, Vec<IndexRow>>,
    /// `None` marks a global hub tag: its star is never pulled and its edges are suppressed.
    tag_star: HashMap<String, Option<Vec<IndexRow>>>,
    hub_tags: std::collections::HashSet<String>,
    stats: BoundedStats,
    /// The viewer filter for the vector lanes; the SQL lanes carry it in `scope`.
    access: Access,
}

impl<'a> Neighborhood<'a> {
    fn new(store: &'a Store, scope: Query) -> Result<Self, Error> {
        let now = util::now_rfc3339();
        let access = Access::resolve(store, &scope, &now)?;
        Ok(Self {
            store,
            now,
            access,
            scope,
            topic_star: HashMap::new(),
            tag_star: HashMap::new(),
            hub_tags: std::collections::HashSet::new(),
            stats: BoundedStats {
                full_vector_loads: 1,
                ..BoundedStats::default()
            },
        })
    }

    fn in_scope(&self, row: &IndexRow) -> bool {
        let meta = VecMeta::of(row);
        meta.matches(&self.scope, &self.now) && self.access.sees(&row.id, &meta)
    }

    /// One row by id, only if the viewer may see it.
    fn row(&self, id: &str) -> Result<Option<IndexRow>, Error> {
        Ok(index::visible_one(
            &self.store.conn,
            id,
            &self.scope,
            &self.now,
        )?)
    }

    /// Add `id`'s edge-neighbourhood — full topic star, non-hub tag stars, ref targets, top-k semantic
    /// neighbours — into `selected`, pushing any newly-seen ids onto `next`. These are exactly the
    /// rows `EdgeCorpus::edges_from` draws `id`'s edges from, so the assembled corpus reproduces the
    /// full-scan edges for `id`.
    fn expand(
        &mut self,
        id: &str,
        selected: &mut std::collections::BTreeMap<String, IndexRow>,
        next: &mut Vec<String>,
    ) -> Result<(), Error> {
        let Some(node) = self.row(id)? else {
            return Ok(());
        };
        if node.status != "active" {
            return Ok(());
        }

        if !node.topic.is_empty() {
            self.ensure_topic(&node.topic)?;
            if let Some(members) = self.topic_star.get(&node.topic) {
                add_rows(members, selected, next);
            }
        }

        for tag in crate::edge::tags_of(&node.tags) {
            self.ensure_tag(tag)?;
            if let Some(Some(members)) = self.tag_star.get(tag) {
                add_rows(members, selected, next);
            }
        }

        for value in crate::edge::wiki_refs(&node.body)
            .into_iter()
            .chain(crate::edge::wiki_refs(&node.topic))
        {
            if let Some(row) = self.resolve_ref(&value)? {
                add_rows(std::slice::from_ref(&row), selected, next);
            }
        }

        for target in self.semantic_neighbors(id)? {
            if let std::collections::btree_map::Entry::Vacant(entry) = selected.entry(target) {
                if let Some(row) = self.row(entry.key())? {
                    next.push(entry.key().clone());
                    entry.insert(row);
                }
            }
        }
        Ok(())
    }

    /// The scope with an extra exact filter, for star queries.
    fn scoped(&self, topic: Option<&str>, tag: Option<&str>, limit: usize) -> Query {
        Query {
            topic: topic.map(String::from),
            tag: tag.map(String::from),
            status: Some(Status::Active),
            limit: Some(limit),
            max_tokens: None,
            ..self.scope.clone()
        }
    }

    /// Memoise `topic`'s full active-member star (capped so one super-topic can't pull an unbounded
    /// crowd into the corpus).
    fn ensure_topic(&mut self, topic: &str) -> Result<(), Error> {
        if self.topic_star.contains_key(topic) {
            return Ok(());
        }
        self.stats.topic_queries += 1;
        let q = self.scoped(Some(topic), None, NEIGHBOR_TOPIC_CAP);
        let rows = index::query(&self.store.conn, &q, &self.now)?;
        self.topic_star.insert(topic.to_string(), rows);
        Ok(())
    }

    /// Memoise `tag`'s member star, or record it as a hub (`None`) when it exceeds the recall
    /// fan-out — the same gate `edges_from` applies, but on membership across the whole scope.
    fn ensure_tag(&mut self, tag: &str) -> Result<(), Error> {
        if self.tag_star.contains_key(tag) {
            return Ok(());
        }
        self.stats.tag_queries += 1;
        // One past the fan-out is enough to tell a normal tag from a hub tag.
        let q = self.scoped(None, Some(tag), crate::edge::RECALL_TAG_FANOUT + 1);
        let members = index::query(&self.store.conn, &q, &self.now)?;
        let entry = if members.len() > crate::edge::RECALL_TAG_FANOUT {
            self.hub_tags.insert(tag.to_string());
            None
        } else {
            Some(members)
        };
        self.tag_star.insert(tag.to_string(), entry);
        Ok(())
    }

    /// Resolve a `[[…]]` reference the way `EdgeCorpus::resolve_ref` does: an exact id first, then
    /// the first active memory carrying that topic. A target outside the scope does not resolve.
    fn resolve_ref(&self, value: &str) -> Result<Option<IndexRow>, Error> {
        if let Some(row) = self.row(value)? {
            return Ok(self.in_scope(&row).then_some(row));
        }
        let q = self.scoped(Some(value), None, 1);
        Ok(index::query(&self.store.conn, &q, &self.now)?
            .into_iter()
            .next())
    }

    /// `id`'s top-k in-scope semantic neighbour ids (cosine `>= SEMANTIC_MIN_SIM`, id tiebreak,
    /// `RECALL_SEMANTIC_TOP_K`), selected the way `EdgeCorpus` does, so pulling them guarantees the
    /// corpus reconstructs `id`'s true semantic edges.
    fn semantic_neighbors(&self, id: &str) -> Result<Vec<String>, Error> {
        let scope = Query {
            status: Some(Status::Active),
            ..self.scope.clone()
        };
        let now = &self.now;
        let access = &self.access;
        self.store.with_vectors(|ix| {
            let Some(source) = ix.get(id) else {
                return Vec::new();
            };
            ix.top_k(source, crate::edge::RECALL_SEMANTIC_TOP_K, |vid, m| {
                vid != id && m.matches(&scope, now) && access.sees(vid, m)
            })
            .into_iter()
            .filter(|(_, sim)| *sim >= crate::edge::SEMANTIC_MIN_SIM)
            .map(|(id, _)| id)
            .collect()
        })
    }
}

/// Insert any not-yet-seen `rows` into `selected`, recording their ids on `next` for the next hop.
fn add_rows(
    rows: &[IndexRow],
    selected: &mut std::collections::BTreeMap<String, IndexRow>,
    next: &mut Vec<String>,
) {
    for row in rows {
        if let std::collections::btree_map::Entry::Vacant(entry) = selected.entry(row.id.clone()) {
            next.push(entry.key().clone());
            entry.insert(row.clone());
        }
    }
}

/// The text embedded for a memory: its retrieval keys (topic, aliases, questions) and body. The
/// keys widen what a query can match; the body itself is stored and returned verbatim.
fn embed_text(memory: &Memory) -> String {
    let fm = &memory.frontmatter;
    let mut parts: Vec<String> = Vec::new();
    if let Some(topic) = fm.topic.as_deref().filter(|t| !t.is_empty()) {
        parts.push(topic.to_string());
    }
    if !fm.aliases.is_empty() {
        parts.push(fm.aliases.join(", "));
    }
    parts.extend(fm.questions.iter().cloned());
    parts.push(memory.body.clone());
    parts.join("\n")
}

/// Fingerprint of an embedded text in a vector space: `<space>#<sha256 prefix>`.
fn vector_src(space: &str, text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    format!("{space}#{}", hex::encode(&digest[..16]))
}

/// Construct the embedder named by config, if its backend is compiled in.
fn build_embedder(config: &Config) -> EmbedSlot {
    match config.embedding.provider.as_str() {
        "hash" => EmbedSlot::Ready(Box::new(HashEmbedder::new(config.embedding.dim))),
        #[cfg(feature = "embed-http")]
        "http" => EmbedSlot::Ready(Box::new(crate::embed_http::HttpEmbedder::from_config(
            &config.embedding,
        ))),
        #[cfg(feature = "embed-fastembed")]
        "fastembed" => match crate::embed_fastembed::FastEmbedder::from_config(&config.embedding) {
            Ok(e) => EmbedSlot::Ready(Box::new(e)),
            Err(reason) => EmbedSlot::Failed(reason),
        },
        _ => EmbedSlot::Off,
    }
}

/// Write `text` to `path` crash-safely: temp file in the same dir, fsync, rename over the target.
/// A reader never sees a torn file. The directory is not fsynced: this file is an export of a row
/// SQLite already committed, so losing only the rename to an OS crash costs nothing a re-export
/// (or the row itself) cannot restore, and skipping it halves the cost of a write on macOS.
fn atomic_write(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("memory")
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Recursively collect `*.md` files under `dir`.
fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "md") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use marrow_memdocs::{Decay, Frontmatter, MemoryKind, Provenance, Scope, Status};

    /// A memory exercising every frontmatter field that must round-trip through the index row.
    fn rich_memory() -> Memory {
        Memory {
            frontmatter: Frontmatter {
                id: String::new(),
                kind: MemoryKind::Decision,
                status: Status::Active,
                topic: Some("auth strategy".into()),
                area: Some("auth".into()),
                scope: Scope {
                    project_id: "demo".into(),
                },
                refs: vec![Ref {
                    kind: RefKind::Url,
                    value: "https://example.com/rfc".into(),
                }],
                code_anchors: vec![CodeAnchor {
                    file_path: "src/auth.rs".into(),
                    symbol: "login".into(),
                    snippet: "fn login() {}".into(),
                    fingerprint: "abc123".into(),
                    norm: "fn login".into(),
                }],
                confidence: 0.75,
                decay: Some(Decay {
                    expires_at: Some("2027-01-01T00:00:00Z".into()),
                }),
                provenance: Provenance {
                    written_by: "claude-code".into(),
                    model: Some("claude-opus-4-8".into()),
                    session_id: Some("sess-42".into()),
                    sources: vec!["chat".into(), "rfc".into()],
                },
                supersedes: vec!["01OLD".into()],
                tags: vec!["security".into(), "jwt".into()],
                created_at: String::new(),
                updated_at: String::new(),
                hmac: None,
                ..Default::default()
            },
            body: "We use JWT for sessions.\n\nRotated every 24h.\n".into(),
        }
    }

    #[test]
    fn read_serves_from_row_not_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let mut m = rich_memory();
        let id = store.write(&mut m).unwrap();

        // Delete every exported markdown file, proving the read cannot touch disk.
        fs::remove_dir_all(store.memory_dir()).unwrap();
        assert!(markdown_files(&store.memory_dir()).is_empty());

        let got = store.read(&id).unwrap().expect("row hydration");
        assert_eq!(got, m);
    }

    #[test]
    fn write_exports_markdown_matching_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let mut m = rich_memory();
        let id = store.write(&mut m).unwrap();

        // The write-through export exists on disk...
        let files = markdown_files(&store.memory_dir());
        assert_eq!(files.len(), 1, "exactly one exported markdown file");

        // ...and re-parsing it yields exactly the row-hydrated memory.
        let from_disk = marrow_memdocs::parse(&fs::read_to_string(&files[0]).unwrap()).unwrap();
        let from_row = store.read(&id).unwrap().expect("row hydration");
        assert_eq!(from_disk, from_row);
        assert_eq!(from_disk, m);
    }

    #[test]
    fn signed_memory_still_verifies_after_row_hydration() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::init(dir.path()).unwrap();
        store.config.sign = true;
        store.set_key(b"secret-key".to_vec());

        let mut m = rich_memory();
        let id = store.write(&mut m).unwrap();

        // Reads served from the row must reconstruct a Memory whose HMAC still verifies — the whole
        // point of preserving exact fidelity so downstream signing stays valid.
        let got = store.read(&id).unwrap().expect("row hydration");
        assert_eq!(got, m);
        assert_eq!(store.verify(&got), Some(true));
    }
}
