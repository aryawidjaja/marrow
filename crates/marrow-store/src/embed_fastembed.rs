//! Local ONNX embedding backend via fastembed (feature `embed-fastembed`).
//!
//! Runs fully offline after the model is fetched once. The default model is
//! `multilingual-e5-small` (384 dims), so non-English memories — including Arabic — embed sensibly.
//!
//! Model names (`embedding.model`):
//! - `multilingual-e5-small` (default), `multilingual-e5-large` / `e5-large`
//! - `bge-small` / `bge-small-en`, `minilm`
//! - `bge-m3`: legacy alias. Every store created before v2 was configured with it, and it always ran
//!   multilingual-e5-small, so it keeps mapping there and existing vectors stay valid.
//!
//! An unknown name is an error, never a silent fallback.

use std::path::PathBuf;
use std::sync::Mutex;

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

use crate::config::EmbeddingConfig;
use crate::embed::{EmbedError, Embedder};

/// Shared model cache, so the embedding model downloads once for all repos instead of into each
/// project's `./.fastembed_cache`.
fn model_cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("marrow")
        .join("models")
}

/// `(model, canonical name, uses E5 query:/passage: prefixes, default similarity floor)`.
fn resolve(name: &str) -> Result<(EmbeddingModel, &'static str, bool, f32), String> {
    // ponytail: floors are calibration knobs (the score a semantic-only hit must reach); tune them
    // per model with MarrowBench, or per store with `embedding.min_similarity`.
    Ok(match name {
        "multilingual-e5-small" | "e5-small" | "bge-m3" => (
            EmbeddingModel::MultilingualE5Small,
            "multilingual-e5-small",
            true,
            0.75,
        ),
        "multilingual-e5-large" | "e5-large" => (
            EmbeddingModel::MultilingualE5Large,
            "multilingual-e5-large",
            true,
            0.75,
        ),
        "bge-small" | "bge-small-en" => (EmbeddingModel::BGESmallENV15, "bge-small-en", false, 0.5),
        "minilm" => (EmbeddingModel::AllMiniLML6V2, "minilm", false, 0.25),
        other => {
            return Err(format!(
                "unknown fastembed model '{other}' (supported: multilingual-e5-small, multilingual-e5-large, bge-small-en, minilm)"
            ))
        }
    })
}

pub struct FastEmbedder {
    model: Mutex<TextEmbedding>,
    name: &'static str,
    e5: bool,
    floor: f32,
    dim: usize,
}

impl FastEmbedder {
    /// Build from config. The dimension is the model's own, not `cfg.dim`.
    pub fn from_config(cfg: &EmbeddingConfig) -> Result<FastEmbedder, String> {
        let (model, name, e5, floor) = resolve(cfg.model.as_str())?;
        let dim = TextEmbedding::get_model_info(&model)
            .map(|info| info.dim)
            .map_err(|e| e.to_string())?;
        let opts = TextInitOptions::new(model).with_cache_dir(model_cache_dir());
        let embedding = TextEmbedding::try_new(opts).map_err(|e| e.to_string())?;
        Ok(FastEmbedder {
            model: Mutex::new(embedding),
            name,
            e5,
            floor,
            dim,
        })
    }

    fn run(&self, docs: Vec<String>) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.model
            .lock()
            .map_err(|e| EmbedError::Backend(e.to_string()))?
            .embed(docs, None)
            .map_err(|e| EmbedError::Backend(e.to_string()))
    }

    fn prefixed(&self, prefix: &str, texts: &[String]) -> Vec<String> {
        if self.e5 {
            texts.iter().map(|t| format!("{prefix}{t}")).collect()
        } else {
            texts.to_vec()
        }
    }
}

impl Embedder for FastEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.run(texts.to_vec())
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        self.run(self.prefixed("query: ", &[text.to_string()]))?
            .pop()
            .ok_or_else(|| EmbedError::Shape("no vector returned".into()))
    }

    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.run(self.prefixed("passage: ", texts))
    }

    fn space(&self) -> String {
        format!(
            "fastembed:{}:{}",
            self.name,
            if self.e5 { "e5p" } else { "raw" }
        )
    }

    fn min_similarity(&self) -> f32 {
        self.floor
    }
}

#[cfg(test)]
mod tests {
    use super::resolve;

    #[test]
    fn legacy_default_maps_explicitly_and_unknown_names_fail() {
        assert_eq!(resolve("bge-m3").unwrap().1, "multilingual-e5-small");
        assert!(resolve("bge-m3").unwrap().2, "e5 models get prefixes");
        assert!(resolve("no-such-model").is_err());
    }
}
