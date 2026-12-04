//! MarrowBench layers 1–2: retrieval quality and currency over a checked-in fixture corpus, with
//! the baselines every engine change has to beat (no memory, grep, BM25).
//!
//! `cargo run -p marrow-bench -- [--json] [--weight W] [--active-only]`
//!
//! The corpus (`fixtures/corpus.json`) is a coding agent's project brain for project `atlas`:
//! facts and decisions, supersession pairs whose old and new bodies differ only in the value, and
//! look-alike memories from another project (`orbit`) that must never surface. Everything is
//! deterministic except the latency columns.

use std::collections::HashSet;
use std::io::Write;
use std::time::Instant;

use marrow_memdocs::{wiki_refs, Frontmatter, Memory, Status};
use marrow_store::query::estimate_tokens;
use marrow_store::{Query, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;

const FIXTURE: &str = include_str!("../fixtures/corpus.json");
/// How many memories an arm hands back per query; tokens and leakage are counted over these. Store
/// searches pass it as the query limit, the way every real caller bounds a retrieval.
const RETURNED: usize = 10;
/// Recall arms: direct matches, then this many connected neighbours (5 + 5 = `RETURNED`).
const SEEDS: usize = 5;
const NEIGHBORS: usize = 5;

type Res<T> = Result<T, String>;
/// `(id, project, body)` of each returned memory, in rank order.
type Hits = Vec<(String, String, String)>;

#[derive(Deserialize, Clone)]
struct Mem {
    id: String,
    kind: String,
    area: String,
    topic: String,
    tags: Vec<String>,
    project: String,
    body: String,
    /// Written through `Store::supersede`, which marks this older memory superseded.
    supersedes: Option<String>,
}

#[derive(Deserialize, Clone)]
struct Q {
    id: String,
    text: String,
    gold: Vec<String>,
    /// Currency queries: the superseded memory that must not outrank `gold[0]`.
    stale: Option<String>,
}

#[derive(Deserialize)]
struct Fixture {
    project: String,
    memories: Vec<Mem>,
    queries: Vec<Q>,
}

/// What one arm returned for one query.
#[derive(Serialize, Default)]
struct Run {
    id: String,
    ids: Vec<String>,
    tokens: usize,
    /// Returned memories that belong to another project.
    foreign: usize,
    ms: f64,
}

#[derive(Serialize)]
struct Metrics {
    recall_at_5: f64,
    recall_at_10: f64,
    ndcg_at_10: f64,
    mean_tokens: f64,
    p50_ms: f64,
    p95_ms: f64,
    stale_error_rate: f64,
    leakage_rate: f64,
}

#[derive(Serialize)]
struct Arm {
    name: &'static str,
    metrics: Metrics,
    queries: Vec<Run>,
}

struct Opts {
    /// Hybrid weight for the hybrid and recall arms; `None` uses the store default.
    weight: Option<f64>,
    /// Filter to active memories, as the MCP tools do. Off by default so ranking currency is
    /// measured rather than hidden behind the filter.
    active_only: bool,
}

fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).expect("fixtures/corpus.json is valid")
}

fn mean(xs: impl Iterator<Item = f64>) -> f64 {
    let v: Vec<f64> = xs.collect();
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn recall_at(q: &Q, ids: &[String], k: usize) -> f64 {
    let top = &ids[..ids.len().min(k)];
    q.gold.iter().filter(|g| top.contains(g)).count() as f64 / q.gold.len() as f64
}

/// Binary-relevance nDCG@10.
fn ndcg(q: &Q, ids: &[String]) -> f64 {
    let gain = |i: usize| 1.0 / (i as f64 + 2.0).log2();
    let dcg: f64 = ids
        .iter()
        .take(10)
        .enumerate()
        .filter(|(_, id)| q.gold.contains(id))
        .map(|(i, _)| gain(i))
        .fold(0.0, |a, g| a + g);
    let ideal: f64 = (0..q.gold.len().min(10)).map(gain).sum();
    dcg / ideal
}

/// A currency query fails when the successor is missing from the top 5 or the superseded memory
/// ranks above it.
fn is_stale(q: &Q, stale: &str, ids: &[String]) -> bool {
    let pos = |want: &str| ids.iter().position(|id| id == want);
    match pos(&q.gold[0]) {
        Some(new) if new < 5 => pos(stale).is_some_and(|old| old < new),
        _ => true,
    }
}

fn score(queries: &[Q], runs: &[Run]) -> Metrics {
    let pairs = || queries.iter().zip(runs);
    let mut ms: Vec<f64> = runs.iter().map(|r| r.ms).collect();
    ms.sort_by(f64::total_cmp);
    Metrics {
        recall_at_5: mean(pairs().map(|(q, r)| recall_at(q, &r.ids, 5))),
        recall_at_10: mean(pairs().map(|(q, r)| recall_at(q, &r.ids, 10))),
        ndcg_at_10: mean(pairs().map(|(q, r)| ndcg(q, &r.ids))),
        mean_tokens: mean(runs.iter().map(|r| r.tokens as f64)),
        p50_ms: percentile(&ms, 0.5),
        p95_ms: percentile(&ms, 0.95),
        stale_error_rate: mean(pairs().filter_map(|(q, r)| {
            let stale = q.stale.as_deref()?;
            Some(f64::from(u8::from(is_stale(q, stale, &r.ids))))
        })),
        leakage_rate: mean(runs.iter().map(|r| f64::from(u8::from(r.foreign > 0)))),
    }
}

/// Built from JSON rather than a struct literal so a field added to the frontmatter later (with a
/// serde default) does not break the bench.
fn to_memory(m: &Mem) -> Res<Memory> {
    let at = "2026-01-01T00:00:00Z";
    let mut frontmatter: Frontmatter = serde_json::from_value(json!({
        "id": m.id, "type": m.kind, "status": "active", "topic": m.topic, "area": m.area,
        "scope": {"project_id": m.project}, "provenance": {"written_by": "bench"},
        "tags": m.tags, "created_at": at, "updated_at": at,
    }))
    .map_err(|e| format!("{}: {e}", m.id))?;
    frontmatter.refs = wiki_refs(&m.body);
    Ok(Memory {
        frontmatter,
        body: m.body.clone(),
    })
}

fn build_store(fx: &Fixture) -> Res<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let store = Store::init(dir.path()).map_err(|e| e.to_string())?;
    for m in &fx.memories {
        let mut memory = to_memory(m)?;
        match &m.supersedes {
            Some(old) => store.supersede(old, &mut memory),
            None => store.write(&mut memory),
        }
        .map_err(|e| format!("{}: {e}", m.id))?;
    }
    Ok((dir, store))
}

/// Time `f` for one query and record the first `RETURNED` memories it produced.
fn run_query(fx: &Fixture, q: &Q, f: impl FnOnce() -> Res<Hits>) -> Res<Run> {
    let start = Instant::now();
    let hits = f()?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let hits = &hits[..hits.len().min(RETURNED)];
    Ok(Run {
        id: q.id.clone(),
        ids: hits.iter().map(|h| h.0.clone()).collect(),
        tokens: hits.iter().map(|h| estimate_tokens(&h.2)).sum(),
        foreign: hits.iter().filter(|h| h.1 != fx.project).count(),
        ms,
    })
}

fn hits<'a>(memories: impl IntoIterator<Item = &'a Memory>) -> Hits {
    memories
        .into_iter()
        .map(|m| {
            let fm = &m.frontmatter;
            (fm.id.clone(), fm.scope.project_id.clone(), m.body.clone())
        })
        .collect()
}

/// The grep baseline: rank by how many distinct query words appear in the body.
// ponytail: scope- and status-blind substring count, like `grep -ril` over the memory directory;
// that blindness is the point of the baseline, so do not teach it about projects.
fn grep(fx: &Fixture, text: &str) -> Hits {
    let words: HashSet<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(String::from)
        .collect();
    let mut scored: Vec<(usize, &Mem)> = fx
        .memories
        .iter()
        .map(|m| {
            let body = m.body.to_lowercase();
            (
                words.iter().filter(|w| body.contains(w.as_str())).count(),
                m,
            )
        })
        .filter(|(n, _)| *n > 0)
        .collect();
    scored.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    scored
        .into_iter()
        .map(|(_, m)| (m.id.clone(), m.project.clone(), m.body.clone()))
        .collect()
}

fn run(fx: &Fixture, opts: &Opts) -> Res<(bool, Vec<Arm>)> {
    let (_dir, store) = build_store(fx)?;
    let query = |weight: Option<f64>, limit: Option<usize>| Query {
        status: opts.active_only.then_some(Status::Active),
        hybrid_weight: weight,
        limit,
        ..Query::for_project(fx.project.as_str())
    };
    let search = |text: &str, weight: Option<f64>| {
        store
            .search(text, &query(weight, Some(RETURNED)))
            .map(|found| hits(&found))
            .map_err(|e| e.to_string())
    };
    let recall = |text: &str, neighbors: usize| {
        let r = store
            .recall_connected(text, &query(opts.weight, Some(SEEDS)), "bench", neighbors)
            .map_err(|e| e.to_string())?;
        Ok(hits(
            r.seeds.iter().chain(r.neighbors.iter().map(|n| &n.memory)),
        ))
    };
    let arm = |name: &'static str, f: &dyn Fn(&str) -> Res<Hits>| {
        let queries = fx
            .queries
            .iter()
            .map(|q| run_query(fx, q, || f(&q.text)))
            .collect::<Res<Vec<Run>>>()?;
        Ok(Arm {
            name,
            metrics: score(&fx.queries, &queries),
            queries,
        })
    };
    let arms: Res<Vec<Arm>> = vec![
        arm("no-memory", &|_| Ok(Vec::new())),
        arm("grep", &|t| Ok(grep(fx, t))),
        arm("bm25", &|t| search(t, Some(0.0))),
        arm("hybrid", &|t| search(t, opts.weight)),
        arm("recall-seeds", &|t| recall(t, 0)),
        arm("recall+neighbors", &|t| recall(t, NEIGHBORS)),
    ]
    .into_iter()
    .collect();
    Ok((store.semantic_active(), arms?))
}

fn table(arms: &[Arm]) -> String {
    let mut out = String::from(
        "| arm | recall@5 | recall@10 | nDCG@10 | tokens | p50 ms | p95 ms | stale err | leakage |\n\
         |---|---|---|---|---|---|---|---|---|\n",
    );
    for a in arms {
        let m = &a.metrics;
        out += &format!(
            "| {} | {:.3} | {:.3} | {:.3} | {:.0} | {:.2} | {:.2} | {:.3} | {:.3} |\n",
            a.name,
            m.recall_at_5,
            m.recall_at_10,
            m.ndcg_at_10,
            m.mean_tokens,
            m.p50_ms,
            m.p95_ms,
            m.stale_error_rate,
            m.leakage_rate
        );
    }
    out
}

fn main() -> Res<()> {
    let mut opts = Opts {
        weight: None,
        active_only: false,
    };
    let mut as_json = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--json" => as_json = true,
            "--active-only" => opts.active_only = true,
            "--weight" => {
                let w = args.next().and_then(|w| w.parse::<f64>().ok());
                opts.weight = Some(w.filter(|w| (0.0..=1.0).contains(w)).ok_or("--weight needs a number in 0..=1")?);
            }
            other => return Err(format!("unknown argument {other}; usage: marrow-bench [--json] [--weight W] [--active-only]")),
        }
    }

    let fx = fixture();
    let (semantic, arms) = run(&fx, &opts)?;
    if as_json {
        let report = json!({
            "fixture": {
                "memories": fx.memories.len(),
                "queries": fx.queries.len(),
                "currency_queries": fx.queries.iter().filter(|q| q.stale.is_some()).count(),
                "wrong_scope": fx.memories.iter().filter(|m| m.project != fx.project).count(),
            },
            "semantic": semantic,
            "weight": opts.weight,
            "active_only": opts.active_only,
            "arms": arms,
        });
        // Ignore a closed pipe (`--json | head`).
        let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        let _ = writeln!(std::io::stdout(), "{text}");
    } else {
        println!(
            "MarrowBench: {} memories, {} queries, semantic {}, weight {}, status filter {}\n",
            fx.memories.len(),
            fx.queries.len(),
            if semantic {
                "on"
            } else {
                "off (hybrid = bm25)"
            },
            opts.weight.map_or("default".into(), |w| w.to_string()),
            if opts.active_only { "active" } else { "none" },
        );
        print!("{}", table(&arms));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(gold: &[&str], stale: Option<&str>) -> Q {
        Q {
            id: "q".into(),
            text: String::new(),
            gold: gold.iter().map(|s| s.to_string()).collect(),
            stale: stale.map(String::from),
        }
    }

    fn ran(ids: &[&str], foreign: usize) -> Run {
        Run {
            ids: ids.iter().map(|s| s.to_string()).collect(),
            foreign,
            ..Run::default()
        }
    }

    #[test]
    fn metrics_compute_correctly() {
        let queries = [q(&["a", "b"], None), q(&["new"], Some("old"))];

        let perfect = score(&queries, &[ran(&["a", "b"], 0), ran(&["new", "old"], 0)]);
        assert_eq!(perfect.recall_at_5, 1.0);
        assert!((perfect.ndcg_at_10 - 1.0).abs() < 1e-12);
        assert_eq!(perfect.stale_error_rate, 0.0);
        assert_eq!(perfect.leakage_rate, 0.0);

        let empty = score(&queries, &[ran(&[], 0), ran(&[], 0)]);
        assert_eq!((empty.recall_at_5, empty.ndcg_at_10), (0.0, 0.0));
        assert_eq!(empty.stale_error_rate, 1.0);

        // Half the gold in the top 5 and the rest at rank 7; superseded above its successor; one
        // query leaking a foreign memory.
        let ids = ["x", "a", "x", "x", "x", "x", "b"];
        let mixed = score(&queries, &[ran(&ids, 1), ran(&["old", "new"], 0)]);
        assert_eq!(mixed.recall_at_5, 0.75);
        assert_eq!(mixed.recall_at_10, 1.0);
        assert_eq!(mixed.stale_error_rate, 1.0);
        assert_eq!(mixed.leakage_rate, 0.5);
        let want = (1.0 / 3f64.log2() + 1.0 / 8f64.log2()) / (1.0 + 1.0 / 3f64.log2());
        assert!((mixed.ndcg_at_10 - (want + 1.0 / 3f64.log2()) / 2.0).abs() < 1e-12);
    }

    #[test]
    fn fixture_is_consistent() {
        let fx = fixture();
        let ids: HashSet<&str> = fx.memories.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), fx.memories.len(), "duplicate memory ids");
        assert!(fx.memories.len() >= 300 && fx.queries.len() >= 120);
        for q in &fx.queries {
            for id in q.gold.iter().chain(&q.stale) {
                assert!(ids.contains(id.as_str()), "{}: unknown id {id}", q.id);
            }
        }
        let own = |id: &str| {
            fx.memories
                .iter()
                .any(|m| m.id == id && m.project == fx.project)
        };
        assert!(fx.queries.iter().all(|q| q.gold.iter().all(|g| own(g))));
    }

    #[test]
    fn tiny_subset_runs_end_to_end() {
        let mut fx = fixture();
        let keep = [
            "auth-jwt-expiry-old",
            "auth-jwt-expiry",
            "x-jwt-expiry",
            "auth-session-store",
        ];
        fx.memories.retain(|m| keep.contains(&m.id.as_str()));
        fx.queries
            .retain(|q| q.gold.iter().all(|g| keep.contains(&g.as_str())));
        assert_eq!(fx.queries.len(), 2);

        let opts = Opts {
            weight: None,
            active_only: true,
        };
        let (_, arms) = run(&fx, &opts).unwrap();
        let get = |name: &str| &arms.iter().find(|a| a.name == name).unwrap().metrics;

        assert_eq!(get("no-memory").recall_at_5, 0.0);
        // Four memories: every arm that looks at them finds the gold.
        for name in ["grep", "bm25", "hybrid", "recall-seeds", "recall+neighbors"] {
            assert_eq!(get(name).recall_at_5, 1.0, "{name}");
        }
        // The store is scoped to the project and, with the status filter, cannot serve the
        // superseded value. Grep sees every file, so the other project's look-alike leaks.
        assert_eq!(get("bm25").leakage_rate, 0.0);
        assert_eq!(get("bm25").stale_error_rate, 0.0);
        assert!(get("grep").leakage_rate > 0.0);
        assert!(get("bm25").mean_tokens > 0.0);
    }
}
