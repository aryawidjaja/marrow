//! End-to-end store behavior: write, read, query, search, supersede, validation,
//! uniqueness, decay/expiry, token budget, HMAC, staleness, and reindex.

use std::fs;
use std::path::Path;

use marrow_core::seed_anchor;
use marrow_memdocs::{
    CodeAnchor, Decay, Frontmatter, Memory, MemoryKind, Provenance, Ref, RefKind, Scope, Status,
};
use marrow_store::{Error, Query, Store};

fn mem(kind: MemoryKind, topic: &str, body: &str) -> Memory {
    Memory {
        frontmatter: Frontmatter {
            id: String::new(), // store assigns a ULID
            kind,
            status: Status::Active,
            topic: Some(topic.into()),
            area: None,
            scope: Scope {
                project_id: "demo".into(),
            },
            refs: vec![],
            code_anchors: vec![],
            confidence: 1.0,
            decay: None,
            provenance: Provenance {
                written_by: "agent-1".into(),
                model: None,
                session_id: None,
                sources: vec![],
            },
            supersedes: vec![],
            tags: vec![],
            created_at: String::new(),
            updated_at: String::new(),
            hmac: None,
            ..Default::default()
        },
        body: body.into(),
    }
}

#[test]
fn write_read_round_trips_and_assigns_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();

    let mut m = mem(
        MemoryKind::Fact,
        "auth",
        "We rotate API keys every 90 days.",
    );
    let id = store.write(&mut m).unwrap();
    assert!(!id.is_empty(), "an id should be assigned");

    let got = store.read(&id).unwrap().expect("memory present");
    assert_eq!(got.body.trim(), "We rotate API keys every 90 days.");
    assert_eq!(got.frontmatter.scope.project_id, "demo");
    // The file exists under the kind directory.
    assert!(dir
        .path()
        .join(format!(".marrow/memory/fact/{id}.md"))
        .exists());
}

#[test]
fn query_and_search_find_memories() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(
        MemoryKind::Decision,
        "rate-limits",
        "EHR endpoints use a token bucket.",
    );
    let id = store.write(&mut m).unwrap();

    let q = Query {
        kind: Some(MemoryKind::Decision),
        status: Some(Status::Active),
        project_id: Some("demo".into()),
        ..Query::default()
    };
    let hits = store.query(&q).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].frontmatter.id, id);

    let found = store
        .search("token bucket", &Query::for_project("demo"))
        .unwrap();
    assert_eq!(found.len(), 1, "FTS should match the body text");

    let none = store
        .search("nonexistent phrase", &Query::for_project("demo"))
        .unwrap();
    assert!(none.is_empty());
}

#[test]
fn unique_active_decision_per_topic_is_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut a = mem(MemoryKind::Decision, "auth", "Use JWT.");
    store.write(&mut a).unwrap();

    let mut b = mem(MemoryKind::Decision, "auth", "Use sessions.");
    match store.write(&mut b) {
        Err(Error::Conflict(_)) => {}
        other => panic!("expected conflict, got {other:?}"),
    }
}

#[test]
fn exact_retries_are_idempotent_without_forbidding_fact_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut first = mem(
        MemoryKind::Fact,
        "cache-policy",
        "Cache writes invalidate entries.",
    );
    let first_id = store.write(&mut first).unwrap();

    let mut retry = mem(
        MemoryKind::Fact,
        "cache-policy",
        "Cache writes invalidate entries.",
    );
    assert_eq!(store.write(&mut retry).unwrap(), first_id);
    assert_eq!(store.list().unwrap().len(), 1, "retry must not grow memory");

    let mut changed = mem(
        MemoryKind::Fact,
        "cache-policy",
        "Cache writes retain entries.",
    );
    assert!(
        store.write(&mut changed).is_ok(),
        "distinct facts may deliberately share a subject topic"
    );
}

#[test]
fn supersede_marks_old_and_links_new() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut old = mem(MemoryKind::Decision, "auth", "Use JWT.");
    let old_id = store.write(&mut old).unwrap();

    let mut new = mem(MemoryKind::Decision, "auth", "Use opaque tokens.");
    let new_id = store.supersede(&old_id, &mut new).unwrap();

    let old_now = store.read(&old_id).unwrap().unwrap();
    assert_eq!(old_now.frontmatter.status, Status::Superseded);
    let new_now = store.read(&new_id).unwrap().unwrap();
    assert_eq!(new_now.frontmatter.status, Status::Active);
    assert!(new_now.frontmatter.supersedes.contains(&old_id));
}

#[test]
fn invalid_memory_is_rejected_with_violations() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut bad = mem(MemoryKind::Fact, "x", "body");
    bad.frontmatter.provenance.written_by = String::new();
    match store.write(&mut bad) {
        Err(Error::Invalid(v)) => assert!(v.iter().any(|e| e.field == "provenance.written_by")),
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn expired_memories_are_excluded_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(MemoryKind::Fact, "temp", "ephemeral note");
    m.frontmatter.decay = Some(Decay {
        expires_at: Some("2000-01-01T00:00:00Z".into()),
    });
    store.write(&mut m).unwrap();

    assert!(store.query(&Query::for_project("demo")).unwrap().is_empty());

    let include = Query {
        project_id: Some("demo".into()),
        exclude_expired: false,
        ..Query::default()
    };
    assert_eq!(store.query(&include).unwrap().len(), 1);
}

#[test]
fn token_budget_limits_results() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    for i in 0..3 {
        let mut m = mem(MemoryKind::Fact, &format!("t{i}"), &"word ".repeat(40));
        store.write(&mut m).unwrap();
    }
    let q = Query {
        project_id: Some("demo".into()),
        max_tokens: Some(60), // ~one body of 40 words (~50 tokens)
        ..Query::default()
    };
    let hits = store.query(&q).unwrap();
    assert!(
        hits.len() < 3,
        "budget should cut results, got {}",
        hits.len()
    );
    assert!(!hits.is_empty(), "at least one result is always returned");
}

#[test]
fn hmac_signing_round_trips_and_detects_tamper() {
    let dir = tempfile::tempdir().unwrap();
    // Enable signing in config before opening.
    Store::init(dir.path()).unwrap();
    fs::write(
        dir.path().join(".marrow/.marrow.toml"),
        "project_id = \"demo\"\nsign = true\n",
    )
    .unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.set_key(b"super-secret".to_vec());

    let mut m = mem(MemoryKind::Fact, "auth", "signed fact");
    let id = store.write(&mut m).unwrap();

    let stored = store.read(&id).unwrap().unwrap();
    assert!(stored.frontmatter.hmac.is_some());
    assert_eq!(store.verify(&stored), Some(true));

    let mut tampered = stored.clone();
    tampered.body = "tampered".into();
    assert_eq!(store.verify(&tampered), Some(false));
}

const CODE: &str =
    "pub struct Calc;\nimpl Calc {\n    pub fn add(&self, x: i32, y: i32) -> i32 { x + y }\n}\n";

fn write_code(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), CODE).unwrap();
}

#[test]
fn list_stale_flags_changed_code_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    // The "repo" being referenced lives alongside the store.
    write_code(dir.path());
    let core = seed_anchor(dir.path(), "src/lib.rs", "Calc::add").unwrap();

    let mut m = mem(MemoryKind::Decision, "calc", "Calc::add sums two integers.");
    m.frontmatter.refs.push(Ref {
        kind: RefKind::Symbol,
        value: "src/lib.rs::Calc::add".into(),
    });
    m.frontmatter.code_anchors.push(CodeAnchor {
        file_path: core.file_path,
        symbol: core.symbol,
        snippet: core.snippet,
        fingerprint: core.fingerprint,
        norm: core.norm,
    });
    let old_id = store.write(&mut m).unwrap();

    assert!(
        store.list_stale(dir.path()).unwrap().is_empty(),
        "fresh anchor is not stale"
    );

    // Materially change the function so both checks see it gone.
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub struct Calc;\nimpl Calc {\n    pub fn add(&self, x: i32, y: i32) -> i32 { x * y - 7 }\n}\n",
    )
    .unwrap();
    let stale = store.list_stale(dir.path()).unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].symbol, "Calc::add");

    let mut replacement = mem(
        MemoryKind::Decision,
        "calc",
        "Calc::add behavior must be re-evaluated after the implementation changed.",
    );
    store.supersede(&old_id, &mut replacement).unwrap();
    assert!(
        store.list_stale(dir.path()).unwrap().is_empty(),
        "superseded history must not keep producing stale warnings"
    );
}

#[test]
fn reindex_rebuilds_from_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(MemoryKind::Fact, "auth", "rebuildable index entry");
    let id = store.write(&mut m).unwrap();

    // Wipe the index database, reopen, and rebuild from the markdown files.
    drop(store);
    fs::remove_file(dir.path().join(".marrow/.index/sqlite.db")).unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert!(
        store.read(&id).unwrap().is_none(),
        "index is empty before reindex"
    );

    let count = store.reindex().unwrap();
    assert_eq!(count, 1);
    assert!(
        store.read(&id).unwrap().is_some(),
        "memory is findable after reindex"
    );
}

/// A deterministic embedder with a tiny synonym map, so semantic search can be tested
/// independently of keyword overlap. "red"/"crimson" -> [1,0,0]; "green" -> [0,1,0];
/// anything else -> [0,0,1].
struct StubEmbedder;

impl marrow_store::Embedder for StubEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, marrow_store::EmbedError> {
        Ok(texts
            .iter()
            .map(|t| {
                let t = t.to_lowercase();
                if t.contains("red") || t.contains("crimson") {
                    vec![1.0, 0.0, 0.0]
                } else if t.contains("green") {
                    vec![0.0, 1.0, 0.0]
                } else {
                    vec![0.0, 0.0, 1.0]
                }
            })
            .collect())
    }
}

#[test]
fn semantic_search_surfaces_a_keyword_miss() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_embedder(Box::new(StubEmbedder));

    let mut a = mem(
        MemoryKind::Fact,
        "alerts",
        "RED alert when the disk fills up",
    );
    let id = store.write(&mut a).unwrap();
    let mut b = mem(
        MemoryKind::Fact,
        "fields",
        "GREEN pastures and rolling hills",
    );
    store.write(&mut b).unwrap();

    // "crimson" shares no term with any body, so keyword search finds nothing...
    let kw = Query {
        project_id: Some("demo".into()),
        hybrid_weight: Some(0.0),
        ..Query::default()
    };
    assert!(store.search("crimson", &kw).unwrap().is_empty());

    // ...but semantically it maps to the RED memory, and only that one.
    let sem = Query {
        project_id: Some("demo".into()),
        hybrid_weight: Some(1.0),
        ..Query::default()
    };
    let hits = store.search("crimson", &sem).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].frontmatter.id, id);
}

#[test]
fn weight_zero_is_keyword_only_even_with_embedder() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_embedder(Box::new(StubEmbedder));
    let mut a = mem(MemoryKind::Fact, "x", "alpha beta gamma");
    store.write(&mut a).unwrap();

    let kw = Query {
        project_id: Some("demo".into()),
        hybrid_weight: Some(0.0),
        ..Query::default()
    };
    assert_eq!(store.search("alpha", &kw).unwrap().len(), 1);
    // A semantic-only synonym query returns nothing at w=0.
    assert!(store.search("crimson", &kw).unwrap().is_empty());
}

#[test]
fn reembed_backfills_vectors() {
    let dir = tempfile::tempdir().unwrap();
    // Written with no embedder configured -> no vectors stored.
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(MemoryKind::Fact, "zone", "the RED zone is off limits");
    store.write(&mut m).unwrap();

    // Reopen, attach an embedder, and backfill.
    let mut store = Store::open(dir.path()).unwrap();
    store.set_embedder(Box::new(StubEmbedder));
    assert!(store.reembed().unwrap() >= 1);

    let sem = Query {
        project_id: Some("demo".into()),
        hybrid_weight: Some(1.0),
        ..Query::default()
    };
    assert_eq!(store.search("crimson", &sem).unwrap().len(), 1);
}

#[test]
fn writes_are_recorded_in_the_audit_log_and_chain_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut a = mem(MemoryKind::Fact, "auth", "rotate keys every 90 days");
    let id = store.write(&mut a).unwrap();

    let history = store.history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind, "write");
    assert_eq!(history[0].memory_id.as_deref(), Some(id.as_str()));
    assert_eq!(store.verify_log(), Ok(()));
}

#[test]
fn supersede_records_write_and_supersede_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut old = mem(MemoryKind::Decision, "auth", "use JWT");
    let old_id = store.write(&mut old).unwrap();
    let mut new = mem(MemoryKind::Decision, "auth", "use opaque tokens");
    store.supersede(&old_id, &mut new).unwrap();

    let kinds: Vec<String> = store
        .history()
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    // write(old) + write(old as superseded) + write(new) + supersede
    assert!(kinds.contains(&"supersede".to_string()));
    assert!(kinds.iter().filter(|k| *k == "write").count() >= 2);
    assert_eq!(store.verify_log(), Ok(()));
}

#[test]
fn tampering_with_the_log_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut a = mem(MemoryKind::Fact, "auth", "a sensitive fact");
    store.write(&mut a).unwrap(); // recorded actor is "agent-1"

    // Rewrite history: swap the recorded actor. The hash chain must catch it.
    let log_path = dir.path().join(".marrow/episodic/log.jsonl");
    let content = std::fs::read_to_string(&log_path).unwrap();
    std::fs::write(&log_path, content.replace("agent-1", "intruder")).unwrap();

    assert!(store.verify_log().is_err());
}

#[test]
fn consolidate_detects_without_changing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut a = mem(MemoryKind::Fact, "a", "the disk is full");
    let a_id = store.write(&mut a).unwrap();
    let mut b = mem(MemoryKind::Fact, "b", "the disk is full");
    store.write(&mut b).unwrap();

    let report = store.consolidate(dir.path()).unwrap();
    assert_eq!(report.clusters.len(), 1);
    assert_eq!(report.clusters[0].others.len(), 1);
    // Read-only: both still active.
    assert_eq!(
        store.read(&a_id).unwrap().unwrap().frontmatter.status,
        Status::Active
    );
}

#[test]
fn consolidate_apply_merges_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut a = mem(MemoryKind::Fact, "a", "the disk is full");
    let a_id = store.write(&mut a).unwrap();
    let mut b = mem(MemoryKind::Fact, "b", "the disk is full");
    let b_id = store.write(&mut b).unwrap();

    let outcome = store.consolidate_apply(dir.path()).unwrap();
    assert_eq!(outcome.merged, 1);

    // The newer one (b) is kept active and now supersedes the older (a).
    let kept = store.read(&b_id).unwrap().unwrap();
    assert_eq!(kept.frontmatter.status, Status::Active);
    assert!(kept.frontmatter.supersedes.contains(&a_id));
    assert_eq!(
        store.read(&a_id).unwrap().unwrap().frontmatter.status,
        Status::Superseded
    );

    // Only one active fact with that body remains.
    let active = store
        .query(&Query {
            kind: Some(MemoryKind::Fact),
            status: Some(Status::Active),
            project_id: Some("demo".into()),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(active.len(), 1);
}

#[test]
fn consolidate_apply_retires_expired() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(MemoryKind::Fact, "temp", "ephemeral note");
    m.frontmatter.decay = Some(Decay {
        expires_at: Some("2000-01-01T00:00:00Z".into()),
    });
    let id = store.write(&mut m).unwrap();

    let outcome = store.consolidate_apply(dir.path()).unwrap();
    assert_eq!(outcome.deprecated, 1);
    assert_eq!(
        store.read(&id).unwrap().unwrap().frontmatter.status,
        Status::Deprecated
    );
}

/// A distiller that always reports a conflict, with a fixed resolved body.
struct ConflictDistiller;
impl marrow_store::Distiller for ConflictDistiller {
    fn distill(&self, _bodies: &[String]) -> Result<marrow_store::Verdict, String> {
        Ok(marrow_store::Verdict {
            action: marrow_store::ClusterAction::Conflict,
            body: "resolved: the cache is invalidated on write".to_string(),
            rationale: "kept the higher-confidence statement".to_string(),
        })
    }
}

#[test]
fn semantic_clustering_groups_differently_worded_memories() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_embedder(Box::new(StubEmbedder)); // "red" -> same vector regardless of wording

    // Same meaning, different words -> exact-match would miss this; semantic catches it.
    let mut a = mem(
        MemoryKind::Fact,
        "alerts",
        "a RED alert fires when the disk fills",
    );
    store.write(&mut a).unwrap();
    let mut b = mem(
        MemoryKind::Fact,
        "alerts",
        "disk exhaustion raises a RED warning",
    );
    store.write(&mut b).unwrap();

    let report = store.consolidate(dir.path()).unwrap();
    assert_eq!(
        report.clusters.len(),
        1,
        "differently-worded memories should cluster"
    );
    assert_eq!(report.clusters[0].others.len(), 1);
}

#[test]
fn salience_keeps_the_higher_confidence_memory() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap(); // no embedder -> exact-match cluster
    let mut weak = mem(MemoryKind::Fact, "a", "the build runs on CI");
    weak.frontmatter.confidence = 0.4;
    let weak_id = store.write(&mut weak).unwrap();
    let mut strong = mem(MemoryKind::Fact, "b", "the build runs on CI");
    strong.frontmatter.confidence = 0.95;
    let strong_id = store.write(&mut strong).unwrap();

    store.consolidate_apply(dir.path()).unwrap();
    // The higher-confidence memory survives; the weaker one is superseded.
    assert_eq!(
        store.read(&strong_id).unwrap().unwrap().frontmatter.status,
        Status::Active
    );
    assert_eq!(
        store.read(&weak_id).unwrap().unwrap().frontmatter.status,
        Status::Superseded
    );
}

#[test]
fn conflict_resolution_records_an_audit_event() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_distiller(Box::new(ConflictDistiller));
    // Two exact-duplicate bodies so they cluster without an embedder.
    let mut a = mem(MemoryKind::Fact, "cache", "cache cleared on write");
    store.write(&mut a).unwrap();
    let mut b = mem(
        MemoryKind::Fact,
        "cache-restatement",
        "cache cleared on write",
    );
    store.write(&mut b).unwrap();

    let outcome = store.consolidate_apply(dir.path()).unwrap();
    assert_eq!(outcome.conflicts_resolved, 1);
    let kinds: Vec<String> = store
        .history()
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&"conflict_resolved".to_string()));
    assert_eq!(store.verify_log(), Ok(()));
}

#[test]
fn provenance_traces_lineage_and_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut old = mem(MemoryKind::Decision, "auth", "Use JWT.");
    let old_id = store.write(&mut old).unwrap();
    let mut new = mem(MemoryKind::Decision, "auth", "Use opaque tokens.");
    let new_id = store.supersede(&old_id, &mut new).unwrap();

    let new_trail = store.provenance(&new_id).unwrap().unwrap();
    assert!(new_trail.supersedes.iter().any(|r| r.id == old_id));
    assert_eq!(new_trail.written_by, "agent-1");
    assert!(!new_trail.events.is_empty());

    let old_trail = store.provenance(&old_id).unwrap().unwrap();
    assert!(old_trail.superseded_by.iter().any(|r| r.id == new_id));
}

#[test]
fn recall_logs_a_traceable_retrieval() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(MemoryKind::Fact, "limits", "rate limit is 100 per minute");
    let id = store.write(&mut m).unwrap();

    let q = Query::for_project("demo");
    let hits = store.recall("rate limit", &q, "agent-7").unwrap();
    assert_eq!(hits.len(), 1);

    // The retrieval is recorded, and shows up in the memory's provenance trail.
    let kinds: Vec<String> = store
        .history()
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&"retrieve".to_string()));
    let trail = store.provenance(&id).unwrap().unwrap();
    assert!(trail.events.iter().any(|e| e.kind == "retrieve"));
}

#[test]
fn search_matches_word_stems() {
    // A user searching the singular "JWT" should find a memory that stored the plural "JWTs".
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(
        MemoryKind::Fact,
        "auth",
        "We use short-lived JWTs for sessions.",
    );
    store.write(&mut m).unwrap();

    let hits = store.search("JWT", &Query::for_project("demo")).unwrap();
    assert_eq!(
        hits.len(),
        1,
        "singular query must match the plural in the body (porter stemming)"
    );

    // And the reverse: a plural query matches a singular body word.
    let hits2 = store
        .search("session", &Query::for_project("demo"))
        .unwrap();
    assert_eq!(
        hits2.len(),
        1,
        "stemming should match 'session' against 'sessions'"
    );
}

#[test]
fn search_survives_missing_tokens_and_punctuation() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(
        MemoryKind::Fact,
        "ui",
        "The legend renders a colored symbol.",
    );
    store.write(&mut m).unwrap();
    let q = Query::for_project("demo");

    // A token present in no memory ("autocount") must not AND-collapse the whole query to zero.
    assert_eq!(
        store.search("legend autocount symbol", &q).unwrap().len(),
        1
    );
    // Punctuation that FTS5 reads as operators must not error.
    assert!(store.search("symbol.", &q).is_ok());
    assert!(store.search("E201:", &q).is_ok());
    assert!(store.search("…", &q).unwrap().is_empty());
}

#[test]
fn search_puts_topic_exact_match_first() {
    // Relevance, not recency: a memory whose TOPIC is exactly the query must lead, even
    // when another memory merely mentions the term in its body and was written later.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();

    // Body deliberately repeats the term so raw bm25 favors THIS row over the topic-exact one.
    let mut body_only = mem(
        MemoryKind::Fact,
        "misc",
        "jwt-expiry jwt-expiry jwt-expiry jwt-expiry jwt-expiry notes",
    );
    store.write(&mut body_only).unwrap();

    let mut topic_exact = mem(MemoryKind::Fact, "jwt-expiry", "short");
    store.write(&mut topic_exact).unwrap();

    let hits = store
        .search("jwt-expiry", &Query::for_project("demo"))
        .unwrap();
    assert_eq!(
        hits.first().unwrap().frontmatter.topic.as_deref(),
        Some("jwt-expiry"),
        "topic-exact match should rank above a mere body mention"
    );
}

#[test]
fn hub_topic_does_not_flood_recall() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    // A large topic-star: 60 observations share one generic subject (a hub).
    for i in 0..60 {
        let mut m = mem(MemoryKind::Fact, "status", &format!("status update {i}"));
        store.write(&mut m).unwrap();
    }
    // A seed links into that topic hub.
    let mut seed = mem(MemoryKind::Fact, "widget", "the widget, see [[status]]");
    store.write(&mut seed).unwrap();

    let r = store
        .recall_connected("widget", &Query::for_project("demo"), "tester", 50)
        .unwrap();
    // Without the hub cap, spreading THROUGH the 60-member "status" topic returns dozens
    // of unrelated neighbours. With it, the hub is reached but not expanded.
    assert!(
        r.neighbors.len() < 15,
        "hub flooded recall with {} neighbours",
        r.neighbors.len()
    );
}

#[test]
fn open_discovers_store_in_an_ancestor_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = Store::init(dir.path()).unwrap();
    let mut m = mem(MemoryKind::Fact, "x", "shared brain entry");
    root.write(&mut m).unwrap();

    let sub = dir.path().join("nested/deep");
    std::fs::create_dir_all(&sub).unwrap();
    let sub_store = Store::open(&sub).unwrap();
    assert_eq!(sub_store.list().unwrap().len(), 1);
}

/// A memory's file lives under a directory named for its kind, so changing the kind moves it. If the
/// copy at the old path survived, the same id would exist twice on disk and a reindex could revive
/// the retired version over the live one.
#[test]
fn changing_a_memorys_kind_leaves_no_copy_at_the_old_path() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();

    let mut m = mem(MemoryKind::Entity, "jwt-expiry", "JWTs last 15 minutes.");
    let id = store.write(&mut m).unwrap();
    assert!(dir
        .path()
        .join(".marrow/memory/entity")
        .join(format!("{id}.md"))
        .exists());

    let mut moved = store.read(&id).unwrap().unwrap();
    moved.frontmatter.kind = MemoryKind::Fact;
    store.write(&mut moved).unwrap();

    assert!(
        !dir.path()
            .join(".marrow/memory/entity")
            .join(format!("{id}.md"))
            .exists(),
        "the file at the old kind's path must not survive the move"
    );
    assert!(dir
        .path()
        .join(".marrow/memory/fact")
        .join(format!("{id}.md"))
        .exists());

    // And a reindex must not resurrect anything from a stranded file.
    store.reindex().unwrap();
    let rows: Vec<_> = store
        .list()
        .unwrap()
        .into_iter()
        .filter(|r| r.id == id)
        .collect();
    assert_eq!(rows.len(), 1, "one id, one row");
    assert!(rows[0].path.starts_with("fact/"), "got {}", rows[0].path);
}

#[test]
fn recall_treats_topic_and_tag_as_hints_not_filters() {
    // The regression this exists for: an agent asked for "refund order partial amount" with
    // topic="refund", got zero results because no topic is literally "refund", concluded the
    // project knew nothing, and then broke the very convention the store was holding.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();

    let mut flag = mem(
        MemoryKind::Decision,
        "partial-refunds-flag",
        "Partial refunds are gated behind the partial_refunds feature flag.",
    );
    flag.frontmatter.tags = vec!["billing".into()];
    store.write(&mut flag).unwrap();

    let mut tables = mem(
        MemoryKind::Decision,
        "no-new-tables",
        "Never create tables in application code; audit rows go into the events table.",
    );
    store.write(&mut tables).unwrap();

    let hinted = Query {
        topic: Some("refund".into()),
        ..Query::for_project("demo")
    };
    let hits = store
        .search("refund order partial amount", &hinted)
        .unwrap();
    assert!(
        !hits.is_empty(),
        "a topic hint that matches no topic exactly must not empty the result"
    );
    assert_eq!(
        hits[0].frontmatter.topic.as_deref(),
        Some("partial-refunds-flag"),
        "the hint should still rank its closest topic first"
    );

    // A tag the store has never seen must also not hide anything.
    let tagged = Query {
        tag: Some("nonexistent".into()),
        ..Query::for_project("demo")
    };
    assert!(
        !store.search("refund", &tagged).unwrap().is_empty(),
        "an unknown tag hint must not empty the result either"
    );

    // Scope is still a contract, not a hint: another project sees nothing.
    let elsewhere = Query::for_project("other-project");
    assert!(
        store.search("refund", &elsewhere).unwrap().is_empty(),
        "project scope must keep filtering"
    );

    // And the structured query keeps exact topic matching, which is its whole purpose.
    let exact = Query {
        topic: Some("refund".into()),
        ..Query::for_project("demo")
    };
    assert!(
        store.query(&exact).unwrap().is_empty(),
        "structured query must still filter on the exact topic"
    );
    let exact_hit = Query {
        topic: Some("no-new-tables".into()),
        ..Query::for_project("demo")
    };
    assert_eq!(store.query(&exact_hit).unwrap().len(), 1);
}

// ---- v2 engine behaviour -------------------------------------------------------------------

fn demo_query() -> Query {
    Query::for_project("demo")
}

#[test]
fn search_limit_is_applied_after_ranking() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    for i in 0..30 {
        let body = format!("rollout checklist item {i} rollout rollout rollout");
        store
            .write(&mut mem(MemoryKind::Fact, &format!("misc {i}"), &body))
            .unwrap();
    }
    let topic = store
        .write(&mut mem(
            MemoryKind::Fact,
            "rollout",
            "short note on the rollout",
        ))
        .unwrap();
    let all = store.search("rollout", &demo_query()).unwrap();
    let top5 = store
        .search(
            "rollout",
            &Query {
                limit: Some(5),
                ..demo_query()
            },
        )
        .unwrap();
    assert_eq!(top5.len(), 5);
    // A topic match the bm25 order put last still leads, and a smaller limit is a prefix.
    assert_eq!(top5[0].frontmatter.id, topic);
    let ids = |v: &[Memory]| {
        v.iter()
            .map(|m| m.frontmatter.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&top5), ids(&all)[..5].to_vec());
}

#[test]
fn default_search_hides_superseded_and_past_validity() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let old = store
        .write(&mut mem(
            MemoryKind::Decision,
            "token ttl",
            "Tokens live 60 minutes.",
        ))
        .unwrap();
    let new = store
        .supersede(
            &old,
            &mut mem(MemoryKind::Decision, "token ttl", "Tokens live 15 minutes."),
        )
        .unwrap();
    let mut gone = mem(
        MemoryKind::Fact,
        "token cache",
        "Tokens are cached in memcached.",
    );
    gone.frontmatter.valid_to = Some("2001-01-01T00:00:00Z".into());
    store.write(&mut gone).unwrap();

    // No status in the query: still only the current version answers.
    let hits = store.search("tokens", &demo_query()).unwrap();
    let ids: Vec<_> = hits.iter().map(|m| m.frontmatter.id.as_str()).collect();
    assert_eq!(ids, vec![new.as_str()]);

    // The old version carries a forward pointer and the history is still queryable on request.
    let old_mem = store.read(&old).unwrap().unwrap();
    assert_eq!(
        old_mem.frontmatter.superseded_by.as_deref(),
        Some(new.as_str())
    );
    let history = Query {
        status: Some(Status::Superseded),
        ..demo_query()
    };
    assert_eq!(store.search("tokens", &history).unwrap().len(), 1);
}

#[test]
fn recall_neighbours_never_cross_project_scope() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let seed = store
        .write(&mut mem(
            MemoryKind::Fact,
            "deploy",
            "deploy runs on fridays",
        ))
        .unwrap();
    let mut foreign = mem(MemoryKind::Fact, "deploy", "");
    foreign.frontmatter.scope.project_id = "other".into();
    foreign.body = format!("other team deploys hourly, see [[{seed}]]");
    store.write(&mut foreign).unwrap();
    let sibling = store
        .write(&mut mem(
            MemoryKind::Fact,
            "deploy",
            "rollback takes five minutes",
        ))
        .unwrap();

    let r = store
        .recall_connected(
            "fridays",
            &Query {
                limit: Some(1),
                ..demo_query()
            },
            "t",
            5,
        )
        .unwrap();
    assert_eq!(r.seeds[0].frontmatter.id, seed);
    assert!(r
        .neighbors
        .iter()
        .all(|n| n.memory.frontmatter.scope.project_id == "demo"));
    assert!(r
        .neighbors
        .iter()
        .any(|n| n.memory.frontmatter.id == sibling));
}

#[test]
fn questions_and_aliases_are_searchable_but_bodies_stay_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let mut m = mem(
        MemoryKind::Fact,
        "session store",
        "Redis keyed by token hash.",
    );
    m.frontmatter.aliases = vec!["authn".into()];
    m.frontmatter.questions = vec!["where do logins persist?".into()];
    let id = store.write(&mut m).unwrap();
    for q in ["authn", "logins persist"] {
        let hits = store.search(q, &demo_query()).unwrap();
        assert_eq!(
            hits.first().map(|h| h.frontmatter.id.as_str()),
            Some(id.as_str()),
            "{q}"
        );
        assert_eq!(hits[0].body, "Redis keyed by token hash.\n");
    }
}

#[test]
fn active_decision_topics_are_unique_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    store
        .write(&mut mem(MemoryKind::Decision, "Auth", "Use JWT."))
        .unwrap();
    let err = store
        .write(&mut mem(MemoryKind::Decision, "auth", "Use opaque tokens."))
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");
}

/// An embedder that always fails: a write must still succeed, and say what it is missing.
struct BrokenEmbedder;
impl marrow_store::Embedder for BrokenEmbedder {
    fn dim(&self) -> usize {
        3
    }
    fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>, marrow_store::EmbedError> {
        Err(marrow_store::EmbedError::Backend("model offline".into()))
    }
}

#[test]
fn embed_failures_are_recorded_and_repaired_later() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_embedder(Box::new(BrokenEmbedder));
    store
        .write(&mut mem(
            MemoryKind::Fact,
            "zone",
            "the RED zone is off limits",
        ))
        .unwrap();
    assert_eq!(store.needs_embedding_count().unwrap(), 1);
    assert!(store.embedder_error().unwrap().contains("model offline"));

    store.set_embedder(Box::new(StubEmbedder));
    assert_eq!(store.embed_pending().unwrap(), 1);
    assert_eq!(store.needs_embedding_count().unwrap(), 0);
    let sem = Query {
        hybrid_weight: Some(1.0),
        ..demo_query()
    };
    assert_eq!(store.search("crimson", &sem).unwrap().len(), 1);
    // Nothing left to do: unchanged memories are not re-embedded.
    assert_eq!(store.embed_pending().unwrap(), 0);
}

#[test]
fn opening_a_store_does_not_build_the_embedder() {
    let dir = tempfile::tempdir().unwrap();
    Store::init(dir.path()).unwrap();
    let toml = dir.path().join(".marrow/.marrow.toml");
    let cfg = fs::read_to_string(&toml)
        .unwrap()
        .replace("provider = \"none\"", "provider = \"hash\"");
    fs::write(&toml, cfg).unwrap();
    let store = Store::open(dir.path()).unwrap();
    // Reported as available without loading anything; a store with no vectors never needs it.
    assert!(store.semantic_active());
    store.list().unwrap();
    let q = Query {
        hybrid_weight: Some(0.5),
        ..demo_query()
    };
    store.search("anything", &q).unwrap();
    assert!(store.embedder_error().is_none());
}

#[test]
fn claims_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let scope = marrow_store::ClaimScope {
        files: vec!["src/a.rs".into()],
        project_id: "demo".into(),
        ..Default::default()
    };
    let c = store.claim("s1", "a", scope, "edit a", 600).unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.active_claims().unwrap()[0].id, c.id);
    store.release(&c.id, "a").unwrap();
    assert!(store.active_claims().unwrap().is_empty());
}

#[test]
fn new_fields_are_covered_by_the_signature() {
    let dir = tempfile::tempdir().unwrap();
    Store::init(dir.path()).unwrap();
    let toml = dir.path().join(".marrow/.marrow.toml");
    let cfg = fs::read_to_string(&toml)
        .unwrap()
        .replace("sign = false", "sign = true");
    fs::write(&toml, cfg).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.set_key(b"k".to_vec());
    let mut m = mem(MemoryKind::Fact, "x", "body");
    m.frontmatter.aliases = vec!["alpha".into()];
    let id = store.write(&mut m).unwrap();
    let mut got = store.read(&id).unwrap().unwrap();
    assert_eq!(store.verify(&got), Some(true));
    got.frontmatter.aliases = vec!["beta".into()];
    assert_eq!(store.verify(&got), Some(false));
}

/// A long-lived handle (one per MCP process) must see what another process committed: the vector
/// index revalidates via `PRAGMA data_version` and reloads only when it changed.
#[test]
fn a_cached_handle_sees_writes_from_another_handle() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Store::init(dir.path()).unwrap();
    a.set_embedder(Box::new(StubEmbedder));
    let mut b = Store::open(dir.path()).unwrap();
    b.set_embedder(Box::new(StubEmbedder));
    let sem = Query {
        hybrid_weight: Some(1.0),
        ..demo_query()
    };
    // A loads its (empty-ish) vector index first.
    a.write(&mut mem(MemoryKind::Fact, "fields", "GREEN pastures"))
        .unwrap();
    assert!(a.search("crimson", &sem).unwrap().is_empty());

    let id = b
        .write(&mut mem(
            MemoryKind::Fact,
            "alerts",
            "RED alert when the disk fills",
        ))
        .unwrap();
    let hits = a.search("crimson", &sem).unwrap();
    assert_eq!(
        hits.first().map(|m| m.frontmatter.id.clone()),
        Some(id.clone())
    );
    assert_eq!(
        a.search("disk", &demo_query()).unwrap()[0].frontmatter.id,
        id
    );

    // A supersede through B retires the old vector from A's view too.
    let new = b
        .supersede(
            &id,
            &mut mem(MemoryKind::Fact, "alerts", "GREEN means healthy"),
        )
        .unwrap();
    assert!(a
        .search("crimson", &sem)
        .unwrap()
        .iter()
        .all(|m| m.frontmatter.id != id));
    assert_eq!(a.read(&new).unwrap().unwrap().body, "GREEN means healthy\n");
}
