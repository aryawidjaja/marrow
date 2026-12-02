//! The in-process vector index: every stored embedding, L2-normalised, in one contiguous buffer.
//!
//! Loaded with a single query the first time a process needs vectors, then kept in step with this
//! store's own writes; another process's commits are noticed through `PRAGMA data_version` and
//! trigger a reload. Search is a brute-force dot product — exact, and fast enough well past the
//! sizes a project brain reaches (no ANN index below ~1M vectors).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension};

use crate::index::{decode_vec, IndexRow};
use crate::query::Query;

/// The row fields a structured [`Query`] filters on, kept beside each vector so the vector lane
/// can honour the filter without touching SQLite.
#[derive(Debug, Clone, Default)]
pub(crate) struct VecMeta {
    pub kind: String,
    pub status: String,
    pub topic: String,
    pub project_id: String,
    pub confidence: f64,
    pub expires_at: String,
    pub valid_to: String,
    pub valid_from: String,
    pub tags: String,
    pub owner: String,
    pub visibility: String,
}

impl VecMeta {
    pub fn of(row: &IndexRow) -> Self {
        VecMeta {
            kind: row.kind.clone(),
            status: row.status.clone(),
            topic: row.topic.clone(),
            project_id: row.project_id.clone(),
            confidence: row.confidence,
            expires_at: row.expires_at.clone(),
            valid_to: row.valid_to.clone(),
            valid_from: row.valid_from.clone(),
            tags: row.tags.clone(),
            owner: row.owner.clone(),
            visibility: row.visibility.clone(),
        }
    }

    /// The same predicate `index::filters` builds in SQL.
    pub fn matches(&self, q: &Query, now: &str) -> bool {
        q.kind
            .is_none_or(|k| self.kind == crate::convert::kind_str(k))
            && q.status
                .is_none_or(|s| self.status == crate::convert::status_str(s))
            && q.topic.as_ref().is_none_or(|t| &self.topic == t)
            && q.project_id.as_ref().is_none_or(|p| &self.project_id == p)
            && q.min_confidence.is_none_or(|c| self.confidence >= c)
            && q.as_of.as_ref().is_none_or(|t| &self.valid_from <= t)
            && q.tag
                .as_ref()
                .is_none_or(|t| self.tags.contains(&format!(",{t},")))
            && (!q.exclude_expired
                || ((self.expires_at.is_empty() || self.expires_at.as_str() >= now)
                    && (self.valid_to.is_empty() || self.valid_to.as_str() >= now)))
    }
}

/// Normalise in place; a zero vector stays zero (it then scores 0 against everything).
fn normalise(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

#[derive(Default)]
pub(crate) struct VecIndex {
    /// Dimension of every vector held. Vectors of another dimension (a different model) are skipped.
    pub dim: usize,
    ids: Vec<String>,
    meta: Vec<VecMeta>,
    data: Vec<f32>,
    pos: HashMap<String, usize>,
    /// `PRAGMA data_version` at load time; a change means another connection committed.
    pub data_version: i64,
}

pub(crate) fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
}

impl VecIndex {
    /// Load every embedding with one query. When vectors of several dimensions coexist (a model
    /// change not yet re-embedded) the most common dimension wins.
    pub fn load(conn: &Connection) -> rusqlite::Result<Self> {
        let data_version = data_version(conn)?;
        let mut stmt = conn.prepare(
            "SELECT m.id, m.kind, m.status, m.topic, m.project_id, m.confidence, m.expires_at,
                    m.valid_to, m.tags, e.dim, e.vec, m.owner, m.visibility, m.valid_from
             FROM embeddings e JOIN memories m ON m.id = e.id",
        )?;
        let mut loaded: Vec<(String, VecMeta, Vec<f32>)> = Vec::new();
        let rows = stmt.query_map([], |r| {
            let meta = VecMeta {
                kind: r.get(1)?,
                status: r.get(2)?,
                topic: r.get(3)?,
                project_id: r.get(4)?,
                confidence: r.get(5)?,
                expires_at: r.get(6)?,
                valid_to: r.get(7)?,
                tags: r.get(8)?,
                owner: r.get(11)?,
                visibility: r.get(12)?,
                valid_from: r.get(13)?,
            };
            let dim: i64 = r.get(9)?;
            let blob: Vec<u8> = r.get(10)?;
            Ok((r.get::<_, String>(0)?, meta, dim as usize, blob))
        })?;
        let mut dims: HashMap<usize, usize> = HashMap::new();
        for row in rows {
            let (id, meta, dim, blob) = row?;
            if let Some(v) = decode_vec(dim, &blob) {
                *dims.entry(v.len()).or_default() += 1;
                loaded.push((id, meta, v));
            }
        }
        let dim = dims
            .into_iter()
            .max_by_key(|&(d, n)| (n, d))
            .map(|(d, _)| d)
            .unwrap_or(0);
        let mut index = VecIndex {
            dim,
            data_version,
            ..VecIndex::default()
        };
        for (id, meta, v) in loaded {
            index.upsert(&id, meta, v);
        }
        Ok(index)
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Insert or replace `id`'s vector. The first vector fixes the dimension of an empty index.
    pub fn upsert(&mut self, id: &str, meta: VecMeta, mut v: Vec<f32>) {
        if self.ids.is_empty() && self.dim == 0 {
            self.dim = v.len();
        }
        if v.len() != self.dim || v.is_empty() {
            self.remove(id);
            return;
        }
        normalise(&mut v);
        match self.pos.get(id) {
            Some(&i) => {
                self.data[i * self.dim..(i + 1) * self.dim].copy_from_slice(&v);
                self.meta[i] = meta;
            }
            None => {
                self.pos.insert(id.to_string(), self.ids.len());
                self.ids.push(id.to_string());
                self.meta.push(meta);
                self.data.extend_from_slice(&v);
            }
        }
    }

    /// Update the filter fields of a held vector (a status change, say) without touching it.
    pub fn set_meta(&mut self, id: &str, meta: VecMeta) {
        if let Some(&i) = self.pos.get(id) {
            self.meta[i] = meta;
        }
    }

    pub fn remove(&mut self, id: &str) {
        let Some(i) = self.pos.remove(id) else {
            return;
        };
        let last = self.ids.len() - 1;
        if i != last {
            self.ids.swap(i, last);
            self.meta.swap(i, last);
            let (head, tail) = self.data.split_at_mut(last * self.dim);
            head[i * self.dim..(i + 1) * self.dim].copy_from_slice(&tail[..self.dim]);
            self.pos.insert(self.ids[i].clone(), i);
        }
        self.ids.pop();
        self.meta.pop();
        self.data.truncate(last * self.dim);
    }

    pub fn get(&self, id: &str) -> Option<&[f32]> {
        self.pos
            .get(id)
            .map(|&i| &self.data[i * self.dim..(i + 1) * self.dim])
    }

    /// Iterate `(id, meta, unit vector)`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &VecMeta, &[f32])> {
        self.ids
            .iter()
            .zip(&self.meta)
            .enumerate()
            .map(|(i, (id, m))| (id.as_str(), m, &self.data[i * self.dim..(i + 1) * self.dim]))
    }

    /// The `k` best `(id, cosine)` for `query` among vectors whose meta passes `keep`, best first,
    /// ties broken by id so results are deterministic.
    pub fn top_k(
        &self,
        query: &[f32],
        k: usize,
        keep: impl Fn(&str, &VecMeta) -> bool,
    ) -> Vec<(String, f32)> {
        if query.len() != self.dim || k == 0 {
            return Vec::new();
        }
        let mut q = query.to_vec();
        normalise(&mut q);
        let mut scored: Vec<(&str, f32)> = self
            .iter()
            .filter(|(id, m, _)| keep(id, m))
            .map(|(id, _, v)| (id, v.iter().zip(&q).map(|(a, b)| a * b).sum::<f32>()))
            .collect();
        scored.sort_by(|(a_id, a), (b_id, b)| b.total_cmp(a).then_with(|| a_id.cmp(b_id)));
        scored.truncate(k);
        scored
            .into_iter()
            .map(|(id, s)| (id.to_string(), s))
            .collect()
    }
}

/// One memory's current vector and filter fields, for keeping the index in step after a write.
pub(crate) fn load_one(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<Option<(VecMeta, Option<Vec<f32>>)>> {
    let Some(row) = crate::index::query_one(conn, id)? else {
        return Ok(None);
    };
    let vec = conn
        .query_row("SELECT dim, vec FROM embeddings WHERE id = ?1", [id], |r| {
            Ok((r.get::<_, i64>(0)? as usize, r.get::<_, Vec<u8>>(1)?))
        })
        .optional()?
        .and_then(|(dim, blob)| decode_vec(dim, &blob));
    Ok(Some((VecMeta::of(&row), vec)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(project: &str) -> VecMeta {
        VecMeta {
            status: "active".into(),
            project_id: project.into(),
            ..VecMeta::default()
        }
    }

    #[test]
    fn top_k_is_cosine_ordered_filtered_and_survives_removal() {
        let mut ix = VecIndex::default();
        ix.upsert("a", meta("p"), vec![1.0, 0.0]);
        ix.upsert("b", meta("p"), vec![3.0, 3.0]); // normalised: cosine 0.707 to [1,0]
        ix.upsert("c", meta("q"), vec![0.9, 0.1]);
        ix.upsert("wrong-dim", meta("p"), vec![1.0, 0.0, 0.0]);
        assert_eq!(ix.len(), 3);

        let all = ix.top_k(&[2.0, 0.0], 3, |_, _| true);
        assert_eq!(all[0].0, "a");
        assert!((all[0].1 - 1.0).abs() < 1e-6);
        assert_eq!(all[1].0, "c");

        let only_p = ix.top_k(&[1.0, 0.0], 3, |_, m| m.project_id == "p");
        assert_eq!(
            only_p.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );

        ix.remove("a");
        assert!(ix.get("a").is_none());
        assert_eq!(ix.top_k(&[1.0, 0.0], 1, |_, _| true)[0].0, "c");
        ix.upsert("b", meta("p"), vec![1.0, 0.0]);
        assert_eq!(ix.top_k(&[1.0, 0.0], 1, |_, _| true)[0].0, "b");
    }

    #[test]
    fn meta_filter_mirrors_the_sql_filter() {
        let mut m = meta("p");
        m.tags = ",jwt,".into();
        m.valid_to = "2000-01-01T00:00:00Z".into();
        let now = "2026-01-01T00:00:00Z";
        assert!(m.matches(&Query::default(), now));
        let q = Query {
            tag: Some("jwt".into()),
            project_id: Some("p".into()),
            ..Query::default()
        };
        assert!(m.matches(&q, now));
        let expired = Query {
            exclude_expired: true,
            ..Query::default()
        };
        assert!(!m.matches(&expired, now));
    }
}
