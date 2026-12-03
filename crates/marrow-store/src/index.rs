//! SQLite + FTS5 index: the store's source of truth for reads.
//!
//! Every read (`read`, `query`, `search`, recall) is served from these rows; each row carries the full
//! serialized document (`doc`). The markdown files under `.marrow/memory` are a write-through export
//! for humans and git, and `Store::reindex` can rebuild the rows from them as a recovery tool.
//!
//! Durability: WAL journal, `synchronous=NORMAL`, and one transaction per logical write (the store
//! opens them). The full-text index is FTS5 *external content* keyed by the integer `rid`, kept in
//! sync by triggers, so a write touches one FTS row by key instead of scanning the index.

use rusqlite::{params, Connection, OptionalExtension};

use crate::query::Query;

/// Layout version stored in `PRAGMA user_version`. Bump with a migration step in [`init_schema`].
pub const SCHEMA_VERSION: i64 = 4;

/// Candidate pool fed to the topic-tier reranker. The SQL limit sits on this pool, never on the
/// caller's `limit`, so a strong topic match at bm25 rank 9 can still surface in a top-5.
pub const KEYWORD_POOL: usize = 200;

/// A flattened, indexable view of a memory.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexRow {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub topic: String,
    pub area: String,
    pub project_id: String,
    /// Which agent wrote this, e.g. `claude-code` or `codex`.
    pub written_by: String,
    /// Which model wrote it, e.g. `claude-opus-4-8` ("" when the agent didn't say).
    pub model: String,
    pub confidence: f64,
    pub created_at: String,
    pub updated_at: String,
    pub expires_at: String,
    /// RFC3339 end of validity ("" = open-ended). Default recall hides rows past it.
    pub valid_to: String,
    /// RFC3339 start of validity: `valid_from`, else `created_at`. `Query::as_of` filters on it.
    pub valid_from: String,
    pub tags: String,
    pub path: String,
    pub body: String,
    /// `questions`, newline-joined (full-text indexed).
    pub questions: String,
    /// `aliases`, newline-joined (full-text indexed).
    pub aliases: String,
    /// The full serialized memory document (frontmatter + body). This is the source of truth for
    /// read/hydration: reconstructing a [`Memory`] means parsing this, not re-reading the exported
    /// markdown file. Empty only for rows written by a version that predated this column; hydration
    /// falls back to disk for those.
    ///
    /// [`Memory`]: marrow_memdocs::Memory
    pub doc: String,
    /// The owning principal ("" for memories written before ownership existed).
    pub owner: String,
    /// `private` or `team` (legacy rows are `team`).
    pub visibility: String,
    /// The memory's own grants as `(principal, expires_at)`, mirrored into the `grants` table.
    pub grants: Vec<(String, String)>,
}

/// Apply the connection pragmas every store connection needs.
pub fn configure(conn: &Connection) -> rusqlite::Result<()> {
    // WAL survives a crash mid-write and lets readers proceed while one process writes; NORMAL is
    // durable across application crashes (only an OS crash can lose the last commits).
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    // A 64 MB page-cache ceiling (default 2 MB) keeps a bulk import's transaction from spilling
    // pages to the WAL mid-write; it is a cap, not an allocation. Memory-mapped reads let a
    // short-lived process (every CLI call) read a large store from the OS cache without a syscall
    // per page.
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-65536;
         PRAGMA mmap_size=1073741824;",
    )
}

const MEMORIES_DDL: &str = "CREATE TABLE IF NOT EXISTS memories (
    rid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    topic TEXT NOT NULL DEFAULT '',
    area TEXT NOT NULL DEFAULT '',
    project_id TEXT NOT NULL DEFAULT '',
    written_by TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 1.0,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    expires_at TEXT NOT NULL DEFAULT '',
    valid_to TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL DEFAULT '',
    questions TEXT NOT NULL DEFAULT '',
    aliases TEXT NOT NULL DEFAULT '',
    doc TEXT NOT NULL DEFAULT '',
    needs_embedding INTEGER NOT NULL DEFAULT 0,
    owner TEXT NOT NULL DEFAULT '',
    visibility TEXT NOT NULL DEFAULT 'team',
    valid_from TEXT NOT NULL DEFAULT ''
);";

const DERIVED_DDL: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
    topic, body, tags, questions, aliases,
    content = 'memories', content_rowid = 'rid',
    tokenize = 'porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
    INSERT INTO memories_fts(rowid, topic, body, tags, questions, aliases)
    VALUES (new.rid, new.topic, new.body, new.tags, new.questions, new.aliases);
END;
CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, topic, body, tags, questions, aliases)
    VALUES ('delete', old.rid, old.topic, old.body, old.tags, old.questions, old.aliases);
END;
CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, topic, body, tags, questions, aliases)
    VALUES ('delete', old.rid, old.topic, old.body, old.tags, old.questions, old.aliases);
    INSERT INTO memories_fts(rowid, topic, body, tags, questions, aliases)
    VALUES (new.rid, new.topic, new.body, new.tags, new.questions, new.aliases);
END;
CREATE TABLE IF NOT EXISTS embeddings (
    id TEXT PRIMARY KEY,
    dim INTEGER NOT NULL,
    vec BLOB NOT NULL,
    src TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS recalls (
    id TEXT PRIMARY KEY,
    n INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS claims (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    project_id TEXT NOT NULL DEFAULT '',
    expires_unix INTEGER NOT NULL,
    released INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_claims_live ON claims(released, expires_unix);
CREATE INDEX IF NOT EXISTS idx_memories_status_updated ON memories(status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_memories_project_status_kind_topic
    ON memories(project_id, status, kind, topic);
CREATE INDEX IF NOT EXISTS idx_memories_status_area ON memories(status, area);
CREATE INDEX IF NOT EXISTS idx_memories_valid_from ON memories(valid_from, rid);
CREATE TABLE IF NOT EXISTS grants (
    principal TEXT NOT NULL,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    owner TEXT NOT NULL DEFAULT '',
    expires_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (principal, kind, target, owner)
);
CREATE INDEX IF NOT EXISTS idx_grants_target ON grants(kind, target);
CREATE TABLE IF NOT EXISTS share_queue (
    id TEXT PRIMARY KEY,
    reason TEXT NOT NULL DEFAULT '',
    nominated_by TEXT NOT NULL DEFAULT '',
    ts TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS reads (
    viewer TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    via TEXT NOT NULL DEFAULT '',
    ts TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_reads_ts ON reads(ts);";

/// The one-active-decision-per-topic rule, case-insensitive, enforced by the database itself. It holds
/// per visibility domain: once among team memories, and once per owner among private ones, so a
/// private decision can never collide with (and so reveal) a memory its writer cannot see.
const UNIQUE_DECISION_DDL: &str = "CREATE UNIQUE INDEX IF NOT EXISTS uq_active_team_decision_topic
    ON memories(project_id, topic COLLATE NOCASE)
    WHERE status = 'active' AND kind = 'decision' AND topic != '' AND visibility = 'team';
CREATE UNIQUE INDEX IF NOT EXISTS uq_active_private_decision_topic
    ON memories(project_id, owner, topic COLLATE NOCASE)
    WHERE status = 'active' AND kind = 'decision' AND topic != '' AND visibility = 'private'";

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE name = ?1",
        [name],
        |_| Ok(()),
    )
    .optional()
    .map(|r| r.is_some())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for name in names {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Create the schema, or migrate an older store in place. Idempotent; returns the version the
/// database was at before (0 for a fresh or pre-versioning store).
pub fn init_schema(conn: &Connection) -> rusqlite::Result<i64> {
    let version = |c: &Connection| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    let current = version(conn)?;
    if current >= SCHEMA_VERSION {
        // A no-op once the index exists; see the note at the end of this function.
        let _ = conn.execute_batch(UNIQUE_DECISION_DDL);
        return Ok(current);
    }
    // Take the write lock before re-reading the version, so two processes opening an old store at
    // once migrate it exactly once.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let before = version(&tx)?;
    if before >= SCHEMA_VERSION {
        return Ok(before);
    }
    if before < 2 && has_table(&tx, "memories")? {
        // v0/v1: `id TEXT PRIMARY KEY` with an implicit rowid that VACUUM may renumber, and an FTS
        // table keyed by an UNINDEXED id column (every delete scanned the whole index). Rebuild the
        // table with a stable integer key and the new columns, then rebuild the FTS from it.
        for col in ["area", "written_by", "model", "doc"] {
            if !has_column(&tx, "memories", col)? {
                tx.execute_batch(&format!(
                    "ALTER TABLE memories ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"
                ))?;
            }
        }
        tx.execute_batch(
            "DROP TABLE IF EXISTS memories_fts;
             ALTER TABLE memories RENAME TO memories_v1;",
        )?;
        tx.execute_batch(MEMORIES_DDL)?;
        tx.execute_batch(
            "INSERT INTO memories (id, kind, status, topic, area, project_id, written_by, model,
                confidence, created_at, updated_at, expires_at, tags, path, body, doc)
             SELECT id, kind, status, topic, area, project_id, written_by, model,
                confidence, created_at, updated_at, expires_at, tags, path, body, doc
             FROM memories_v1;
             DROP TABLE memories_v1;",
        )?;
    } else {
        tx.execute_batch(MEMORIES_DDL)?;
    }
    // v2 -> v3: ownership and visibility. Existing rows were visible to every reader, so they are
    // `team`; the old global unique index gives way to the per-domain pair.
    for (col, default) in [
        ("owner", "''"),
        ("visibility", "'team'"),
        ("valid_from", "''"),
    ] {
        if !has_column(&tx, "memories", col)? {
            tx.execute_batch(&format!(
                "ALTER TABLE memories ADD COLUMN {col} TEXT NOT NULL DEFAULT {default}"
            ))?;
        }
    }
    tx.execute_batch("DROP INDEX IF EXISTS uq_active_decision_topic")?;
    if has_table(&tx, "embeddings")? && !has_column(&tx, "embeddings", "src")? {
        tx.execute_batch("ALTER TABLE embeddings ADD COLUMN src TEXT NOT NULL DEFAULT ''")?;
    }
    tx.execute_batch(DERIVED_DDL)?;
    tx.execute_batch(
        "INSERT INTO memories_fts(memories_fts) VALUES ('rebuild');
         DELETE FROM recalls WHERE id NOT IN (SELECT id FROM memories);
         UPDATE memories SET valid_from = created_at WHERE valid_from = '';",
    )?;
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    tx.commit()?;
    // ponytail: an older store may already hold two active decisions whose topics differ only in
    // case; then the index cannot be built and the store-level check alone guards new writes until
    // one of them is superseded (the build is retried on every open).
    let _ = conn.execute_batch(UNIQUE_DECISION_DDL);
    Ok(before)
}

/// A value from the `meta` key/value table.
pub fn meta_get(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
}

/// Set a value in the `meta` key/value table.
pub fn meta_set(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Count one retrieval against each memory that came back.
pub fn bump_recalls(conn: &Connection, ids: &[String]) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "INSERT INTO recalls (id, n) VALUES (?1, 1)
         ON CONFLICT(id) DO UPDATE SET n = n + 1",
    )?;
    for id in ids {
        stmt.execute([id])?;
    }
    Ok(())
}

/// How many times each memory has been recalled. Memories never recalled are absent.
pub fn recall_counts(conn: &Connection) -> rusqlite::Result<Vec<(String, u32)>> {
    let mut stmt = conn.prepare("SELECT id, n FROM recalls WHERE n > 0")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u32)))?;
    rows.collect()
}

/// Replace every recall count, used when rebuilding them from the ledger. Counts for memories that
/// no longer exist are dropped, so the table never outgrows the store.
pub fn reset_recalls(conn: &Connection, counts: &[(String, u32)]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM recalls", [])?;
    let mut stmt = conn.prepare(
        "INSERT OR REPLACE INTO recalls (id, n)
         SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM memories WHERE id = ?1)",
    )?;
    for (id, n) in counts {
        stmt.execute(params![id, *n as i64])?;
    }
    Ok(())
}

/// Store (or replace) a memory's embedding as a little-endian f32 blob. `src` fingerprints the
/// embedded text and vector space, so an unchanged memory is never re-embedded.
pub fn upsert_vector(conn: &Connection, id: &str, vec: &[f32], src: &str) -> rusqlite::Result<()> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for x in vec {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    conn.execute(
        "INSERT OR REPLACE INTO embeddings (id, dim, vec, src) VALUES (?1, ?2, ?3, ?4)",
        params![id, vec.len() as i64, bytes, src],
    )?;
    Ok(())
}

/// The `src` fingerprint of a memory's stored embedding, if it has one.
pub fn vector_src(conn: &Connection, id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT src FROM embeddings WHERE id = ?1", [id], |r| {
        r.get(0)
    })
    .optional()
}

/// Flag (or clear) a memory as lacking a current embedding.
pub fn set_needs_embedding(conn: &Connection, id: &str, needs: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE memories SET needs_embedding = ?2 WHERE id = ?1",
        params![id, needs as i64],
    )?;
    Ok(())
}

/// Decode a little-endian f32 blob; `None` when it is not `dim` floats long.
pub fn decode_vec(dim: usize, blob: &[u8]) -> Option<Vec<f32>> {
    if blob.len() != dim * 4 {
        return None;
    }
    let (chunks, _) = blob.as_chunks::<4>();
    Some(chunks.iter().map(|c| f32::from_le_bytes(*c)).collect())
}

/// Insert or update a row; the FTS index follows through triggers. Upsert (not `REPLACE`) keeps the
/// row's `rid`, so the FTS entry is updated in place.
pub fn upsert(conn: &Connection, row: &IndexRow) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO memories
         (id, kind, status, topic, project_id, confidence, created_at, updated_at, expires_at,
          tags, path, body, area, written_by, model, doc, valid_to, questions, aliases,
          owner, visibility, valid_from)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)
         ON CONFLICT(id) DO UPDATE SET
          kind=excluded.kind, status=excluded.status, topic=excluded.topic,
          project_id=excluded.project_id, confidence=excluded.confidence,
          created_at=excluded.created_at, updated_at=excluded.updated_at,
          expires_at=excluded.expires_at, tags=excluded.tags, path=excluded.path,
          body=excluded.body, area=excluded.area, written_by=excluded.written_by,
          model=excluded.model, doc=excluded.doc, valid_to=excluded.valid_to,
          questions=excluded.questions, aliases=excluded.aliases,
          owner=excluded.owner, visibility=excluded.visibility, valid_from=excluded.valid_from",
    )?
    .execute(params![
        row.id,
        row.kind,
        row.status,
        row.topic,
        row.project_id,
        row.confidence,
        row.created_at,
        row.updated_at,
        row.expires_at,
        row.tags,
        row.path,
        row.body,
        row.area,
        row.written_by,
        row.model,
        row.doc,
        row.valid_to,
        row.questions,
        row.aliases,
        row.owner,
        if row.visibility.is_empty() {
            "team"
        } else {
            row.visibility.as_str()
        },
        row.valid_from,
    ])?;
    conn.prepare_cached("DELETE FROM grants WHERE kind = 'id' AND target = ?1")?
        .execute(params![row.id])?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO grants (principal, kind, target, owner, expires_at)
         VALUES (?1, 'id', ?2, ?3, ?4)",
    )?;
    for (principal, expires_at) in &row.grants {
        stmt.execute(params![principal, row.id, row.owner, expires_at])?;
    }
    Ok(())
}

/// Insert the rows whose id is not indexed yet, returning how many. Run inside a transaction: the
/// per-row FTS trigger is suspended and the new rows are full-text indexed in one statement, since
/// FTS5 flushes its pending terms at every statement savepoint (~6x slower per row).
pub fn bulk_insert(conn: &Connection, rows: &[IndexRow]) -> rusqlite::Result<usize> {
    let trigger: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'memories_ai'",
        [],
        |r| r.get(0),
    )?;
    conn.execute_batch("DROP TRIGGER memories_ai")?;
    let before: i64 = conn.query_row("SELECT COALESCE(MAX(rid), 0) FROM memories", [], |r| {
        r.get(0)
    })?;
    let mut added = 0;
    for row in rows {
        if path_of(conn, &row.id)?.is_none() {
            upsert(conn, row)?;
            added += 1;
        }
    }
    conn.execute(
        "INSERT INTO memories_fts(rowid, topic, body, tags, questions, aliases)
         SELECT rid, topic, body, tags, questions, aliases FROM memories WHERE rid > ?1",
        [before],
    )?;
    conn.execute_batch(&trigger)?;
    Ok(added)
}

/// Remove a memory's row, embedding, and recall count.
pub fn delete(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
    conn.execute("DELETE FROM embeddings WHERE id = ?1", params![id])?;
    conn.execute("DELETE FROM recalls WHERE id = ?1", params![id])?;
    conn.execute(
        "DELETE FROM grants WHERE kind = 'id' AND target = ?1",
        params![id],
    )?;
    conn.execute("DELETE FROM share_queue WHERE id = ?1", params![id])?;
    Ok(())
}

/// File path recorded for a memory id.
pub fn path_of(conn: &Connection, id: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT path FROM memories WHERE id = ?1")?
        .query_row(params![id], |r| r.get(0))
        .optional()
}

/// Remove every row (used before a full reindex). Embeddings are kept: their `src` fingerprint lets
/// the rebuild reuse every vector whose text did not change, and orphans are pruned afterwards.
pub fn clear(conn: &Connection) -> rusqlite::Result<()> {
    // Recall counts are derived too — the ledger holds the retrievals they are counted from — so
    // they are wiped with the rest and rebuilt, rather than being allowed to drift forever.
    // Per-memory grants are mirrored from the documents and come back with them; topic/area grants
    // are store-level rules and survive.
    conn.execute_batch(
        "DELETE FROM memories; DELETE FROM recalls; DELETE FROM grants WHERE kind = 'id';",
    )
}

/// Drop embeddings whose memory no longer exists.
pub fn prune_vectors(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM embeddings WHERE id NOT IN (SELECT id FROM memories)",
        [],
    )?;
    Ok(())
}

/// The active memory (other than `exclude_id`) of `kind` that already owns `topic` in a project,
/// compared case-insensitively, inside one visibility domain `(visibility, owner)`: the team's
/// memories, or one owner's private ones (the domains the unique indexes enforce). Returns
/// `(id, body)`.
pub fn topic_owner(
    conn: &Connection,
    project_id: &str,
    kind: &str,
    topic: &str,
    exclude: &[&str],
    domain: (&str, &str),
) -> rusqlite::Result<Option<(String, String)>> {
    let (visibility, owner) = domain;
    let mut stmt = conn.prepare(
        "SELECT id, body FROM memories
         WHERE project_id = ?1 AND kind = ?2 AND status = 'active' AND topic = ?3 COLLATE NOCASE
           AND visibility = ?4 AND (?4 = 'team' OR owner = ?5)
         ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map(params![project_id, kind, topic, visibility, owner], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let row = row?;
        if !exclude.contains(&row.0.as_str()) {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Ids of active memories whose `expires_at` or `valid_to` lies before `now`.
pub fn expired_ids(conn: &Connection, now: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM memories WHERE status = 'active'
         AND ((expires_at != '' AND expires_at < ?1) OR (valid_to != '' AND valid_to < ?1))",
    )?;
    let rows = stmt.query_map([now], |r| r.get(0))?;
    rows.collect()
}

/// The permission predicate for a viewer who does not own the store: team memories, their own, and
/// those granted to them by a live (unexpired) grant from the memory's owner. `None` for the store
/// owner, who sees everything. Memory columns are qualified `m.`; every caller aliases `memories m`.
pub(crate) fn visibility_clause(q: &Query, now: &str) -> Option<(String, Vec<String>)> {
    let v = q.viewer.as_ref().filter(|v| !v.is_owner_of_store)?;
    Some((
        "(m.visibility = 'team' OR (m.owner <> '' AND m.owner = ?) OR EXISTS (
            SELECT 1 FROM grants g WHERE g.principal = ? AND g.owner = m.owner
              AND (g.expires_at = '' OR g.expires_at > ?)
              AND ((g.kind = 'id' AND g.target = m.id)
                OR (g.kind = 'topic' AND m.topic <> '' AND g.target = lower(m.topic))
                OR (g.kind = 'area' AND m.area <> '' AND g.target = lower(m.area)))))"
            .into(),
        vec![v.principal.clone(), v.principal.clone(), now.to_string()],
    ))
}

/// Build the shared WHERE clause and bound parameters from a [`Query`].
pub(crate) fn filters(q: &Query, now: &str) -> (String, Vec<String>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    if let Some(k) = q.kind {
        clauses.push("kind = ?".into());
        binds.push(crate::convert::kind_str(k).into());
    }
    if let Some(s) = q.status {
        clauses.push("status = ?".into());
        binds.push(crate::convert::status_str(s).into());
    }
    if let Some(t) = &q.topic {
        clauses.push("topic = ?".into());
        binds.push(t.clone());
    }
    if let Some(p) = &q.project_id {
        clauses.push("project_id = ?".into());
        binds.push(p.clone());
    }
    if let Some(c) = q.min_confidence {
        clauses.push("confidence >= ?".into());
        binds.push(c.to_string());
    }
    if let Some(t) = &q.tag {
        clauses.push("tags LIKE ?".into());
        binds.push(format!("%,{t},%"));
    }
    if q.exclude_expired {
        clauses.push(
            "(expires_at = '' OR expires_at >= ?) AND (valid_to = '' OR valid_to >= ?)".into(),
        );
        binds.push(now.to_string());
        binds.push(now.to_string());
    }
    if let Some(t) = &q.as_of {
        clauses.push("valid_from <= ?".into());
        binds.push(t.clone());
    }
    if let Some((clause, more)) = visibility_clause(q, now) {
        clauses.push(clause);
        binds.extend(more);
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    (where_sql, binds)
}

const COLS: &str = "id,kind,status,topic,project_id,confidence,created_at,updated_at,expires_at,tags,path,body,area,written_by,model,doc,valid_to,questions,aliases,owner,visibility,valid_from";

fn row_from(r: &rusqlite::Row) -> rusqlite::Result<IndexRow> {
    Ok(IndexRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        status: r.get(2)?,
        topic: r.get(3)?,
        project_id: r.get(4)?,
        confidence: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        expires_at: r.get(8)?,
        tags: r.get(9)?,
        path: r.get(10)?,
        body: r.get(11)?,
        area: r.get(12)?,
        written_by: r.get(13)?,
        model: r.get(14)?,
        doc: r.get(15)?,
        valid_to: r.get(16)?,
        questions: r.get(17)?,
        aliases: r.get(18)?,
        owner: r.get(19)?,
        visibility: r.get(20)?,
        valid_from: r.get(21)?,
        grants: Vec::new(),
    })
}

/// Fetch one indexed row by id (used to load rows in a fused result order).
pub fn query_one(conn: &Connection, id: &str) -> rusqlite::Result<Option<IndexRow>> {
    let sql = format!("SELECT {COLS} FROM memories WHERE id = ?1");
    conn.query_row(&sql, [id], row_from).optional()
}

/// One row by id, only if `q.viewer` may see it. A row the viewer may not see is reported exactly
/// like a missing one.
pub fn visible_one(
    conn: &Connection,
    id: &str,
    q: &Query,
    now: &str,
) -> rusqlite::Result<Option<IndexRow>> {
    let Some((clause, mut binds)) = visibility_clause(q, now) else {
        return query_one(conn, id);
    };
    binds.insert(0, id.to_string());
    let sql = format!("SELECT {COLS} FROM memories m WHERE m.id = ? AND {clause}");
    conn.query_row(&sql, rusqlite::params_from_iter(binds.iter()), row_from)
        .optional()
}

/// Up to `n` rows passing `q`'s filters just before (`before`) or after memory `id` in
/// `valid_from` order (ties by insertion order), nearest first.
pub fn adjacent(
    conn: &Connection,
    id: &str,
    q: &Query,
    now: &str,
    before: bool,
    n: usize,
) -> rusqlite::Result<Vec<IndexRow>> {
    let (where_sql, mut binds) = filters(q, now);
    let (cmp, order) = if before { ("<", "DESC") } else { (">", "ASC") };
    let join = if where_sql.is_empty() { "WHERE" } else { "AND" };
    binds.push(id.to_string());
    let sql = format!(
        "SELECT {COLS} FROM memories m {where_sql} {join} (m.valid_from, m.rid) {cmp} \
         (SELECT valid_from, rid FROM memories WHERE id = ?) \
         ORDER BY m.valid_from {order}, m.rid {order} LIMIT {n}"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), row_from)?;
    rows.collect()
}

/// Every memory visible under `q` with exactly the same `valid_from` as `id`, in insertion order:
/// the passages of one imported turn (and the notes that cite it) share their turn's time.
pub fn same_moment(
    conn: &Connection,
    id: &str,
    q: &Query,
    now: &str,
) -> rusqlite::Result<Vec<IndexRow>> {
    let (where_sql, mut binds) = filters(q, now);
    let join = if where_sql.is_empty() { "WHERE" } else { "AND" };
    binds.push(id.to_string());
    let sql = format!(
        "SELECT {COLS} FROM memories m {where_sql} {join} m.valid_from = \
         (SELECT valid_from FROM memories WHERE id = ?) ORDER BY m.rid"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), row_from)?;
    rows.collect()
}

/// Structured query.
pub fn query(conn: &Connection, q: &Query, now: &str) -> rusqlite::Result<Vec<IndexRow>> {
    let (where_sql, binds) = filters(q, now);
    let limit = q.limit.map(|n| format!("LIMIT {n}")).unwrap_or_default();
    let sql = format!("SELECT {COLS} FROM memories m {where_sql} ORDER BY updated_at DESC {limit}");
    let mut stmt = conn.prepare(&sql)?;
    let params = rusqlite::params_from_iter(binds.iter());
    let rows = stmt.query_map(params, row_from)?;
    rows.collect()
}

/// Turn raw user text into a safe FTS5 MATCH expression: each word becomes a quoted phrase and the
/// phrases are OR-ed. This stops punctuation from being read as FTS5 operators (`.`/`:` → syntax
/// errors) and stops a single missing token from collapsing a multi-word query to zero results
/// (bare FTS5 ANDs terms). Returns an empty string when the query has no searchable words.
fn fts5_query(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Full-text search via FTS5, bm25-ordered, with the structured filters applied. Returns at most
/// `pool` candidates; `q.limit` is deliberately ignored here — the caller truncates after reranking.
pub fn search(
    conn: &Connection,
    text: &str,
    q: &Query,
    now: &str,
    pool: usize,
) -> rusqlite::Result<Vec<IndexRow>> {
    // Sanitize the user's text into a safe FTS5 expression. An all-punctuation query has no terms
    // to match, so it returns nothing rather than erroring.
    let match_expr = fts5_query(text);
    if match_expr.is_empty() {
        return Ok(Vec::new());
    }
    let (where_sql, mut binds) = filters(q, now);
    // The derived table `f` exposes only `rid` and `score`, so the filter predicates' bare column
    // names — including `topic`/`tags`, which ALSO exist on the FTS table — resolve unambiguously to
    // `m`. The MATCH bind is first in SQL text, so it goes at index 0.
    binds.insert(0, match_expr);
    let cols: String = COLS
        .split(',')
        .map(|c| format!("m.{c}"))
        .collect::<Vec<_>>()
        .join(",");
    // Two phases: rank and filter on the row keys alone, then load the full rows of the top `pool`.
    // A common word matches most of a large store; carrying every match's whole row (with its
    // document) through the sort would copy the store.
    let sql = format!(
        "SELECT {cols} FROM memories m JOIN ( \
           SELECT m.rid AS hit, f.score AS score FROM memories m \
           JOIN (SELECT rowid AS frid, bm25(memories_fts) AS score FROM memories_fts \
                 WHERE memories_fts MATCH ?) f ON f.frid = m.rid \
           {where_sql} ORDER BY f.score LIMIT {pool} \
         ) top ON top.hit = m.rid ORDER BY top.score"
    );
    let mut stmt = conn.prepare(&sql)?;
    let params = rusqlite::params_from_iter(binds.iter());
    let rows = stmt.query_map(params, row_from)?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts5_query_quotes_ors_and_drops_punctuation() {
        assert_eq!(
            fts5_query("legend autocount symbol"),
            "\"legend\" OR \"autocount\" OR \"symbol\""
        );
        // Punctuation that FTS5 would treat as operators is dropped, not passed through.
        assert_eq!(fts5_query("E201:"), "\"E201\"");
        assert_eq!(fts5_query("trailing dot."), "\"trailing\" OR \"dot\"");
        assert_eq!(
            fts5_query("first_login_at"),
            "\"first\" OR \"login\" OR \"at\""
        );
        // No searchable words -> empty (caller returns no rows instead of erroring).
        assert_eq!(fts5_query("…"), "");
        assert_eq!(fts5_query("   "), "");
    }

    fn r(id: &str, topic: &str, body: &str, updated: &str) -> IndexRow {
        IndexRow {
            id: id.into(),
            kind: "fact".into(),
            status: "active".into(),
            topic: topic.into(),
            confidence: 1.0,
            created_at: updated.into(),
            updated_at: updated.into(),
            body: body.into(),
            ..IndexRow::default()
        }
    }

    fn mem_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    fn hits(conn: &Connection, text: &str) -> Vec<String> {
        search(conn, text, &Query::default(), "2031-01-01T00:00:00Z", 50)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    }

    #[test]
    fn search_ranks_by_bm25_not_recency() {
        let conn = mem_conn();
        // "old" is densely about deployment; "new" merely mentions it once and is newer.
        upsert(
            &conn,
            &r(
                "old",
                "deployment rollout",
                "deploy deploy deployment rollout steps",
                "2020-01-01T00:00:00Z",
            ),
        )
        .unwrap();
        upsert(
            &conn,
            &r(
                "new",
                "misc notes",
                "a note that mentions deploy once",
                "2030-01-01T00:00:00Z",
            ),
        )
        .unwrap();
        assert_eq!(
            hits(&conn, "deploy").first().map(String::as_str),
            Some("old")
        );
    }

    /// The external-content FTS follows every upsert and delete by key: an edited body stops
    /// matching its old words, a deleted row stops matching at all, and questions/aliases match.
    #[test]
    fn fts_tracks_updates_deletes_and_retrieval_keys() {
        let conn = mem_conn();
        let mut row = r("a", "auth", "uses jwt tokens", "2020-01-01T00:00:00Z");
        upsert(&conn, &row).unwrap();
        assert_eq!(hits(&conn, "jwt"), vec!["a"]);

        row.body = "uses opaque tokens".into();
        row.aliases = "login\nauthn".into();
        row.questions = "how do sessions expire?".into();
        upsert(&conn, &row).unwrap();
        assert!(
            hits(&conn, "jwt").is_empty(),
            "old body must leave the index"
        );
        assert_eq!(hits(&conn, "opaque"), vec!["a"]);
        assert_eq!(hits(&conn, "authn"), vec!["a"]);
        assert_eq!(hits(&conn, "expire"), vec!["a"]);

        delete(&conn, "a").unwrap();
        assert!(hits(&conn, "opaque").is_empty());
        conn.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('integrity-check')")
            .unwrap();
    }

    /// A v1 store (`id TEXT PRIMARY KEY`, FTS keyed by an UNINDEXED id column) migrates in place:
    /// rows survive, search works through the new index, and a second open is a no-op.
    #[test]
    fn migrates_a_v1_store_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memories (id TEXT PRIMARY KEY, kind TEXT NOT NULL, status TEXT NOT NULL,
               topic TEXT NOT NULL DEFAULT '', project_id TEXT NOT NULL DEFAULT '',
               confidence REAL NOT NULL DEFAULT 1.0, created_at TEXT NOT NULL DEFAULT '',
               updated_at TEXT NOT NULL DEFAULT '', expires_at TEXT NOT NULL DEFAULT '',
               tags TEXT NOT NULL DEFAULT '', path TEXT NOT NULL DEFAULT '',
               body TEXT NOT NULL DEFAULT '');
             CREATE VIRTUAL TABLE memories_fts USING fts5(id UNINDEXED, topic, body, tags);
             CREATE TABLE embeddings (id TEXT PRIMARY KEY, dim INTEGER NOT NULL, vec BLOB NOT NULL);
             CREATE INDEX idx_memories_status_updated ON memories(status, updated_at DESC);
             INSERT INTO memories (id, kind, status, topic, body)
               VALUES ('x', 'decision', 'active', 'Auth', 'we rotate keys nightly');
             INSERT INTO memories_fts (id, topic, body, tags)
               VALUES ('x', 'Auth', 'we rotate keys nightly', '');",
        )
        .unwrap();
        assert_eq!(init_schema(&conn).unwrap(), 0);
        assert_eq!(hits(&conn, "rotate"), vec!["x"]);
        assert_eq!(init_schema(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(hits(&conn, "nightly"), vec!["x"]);
        // The unique index exists and is case-insensitive.
        let clash = conn.execute(
            "INSERT INTO memories (id, kind, status, topic) VALUES ('y', 'decision', 'active', 'auth')",
            [],
        );
        assert!(clash.is_err());
    }
}
