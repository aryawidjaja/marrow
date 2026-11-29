//! Store configuration persisted as `.marrow/.marrow.toml`.

use serde::{Deserialize, Serialize};

/// Embedding backend configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingConfig {
    /// Backend: "none" | "hash" | "http" | "fastembed".
    pub provider: String,
    /// Model name (backend-specific). For `fastembed` the default is `multilingual-e5-small`;
    /// see `embed_fastembed` for the supported names (`bge-m3` is a legacy alias of the default).
    pub model: String,
    /// Endpoint for the "http" provider.
    pub url: String,
    /// Embedding dimension for the `hash` and `http` providers (`fastembed` reports its model's own).
    pub dim: usize,
    /// Default hybrid weight (0 = keyword only, 1 = semantic only).
    pub default_weight: f64,
    /// Cosine a semantic-only search hit must reach. Unset uses the model's own default floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_similarity: Option<f64>,
}

/// The backend a fresh store starts on: the real semantic model when this build has it compiled
/// in, otherwise keyword. Defaulting to `fastembed` in a binary without the feature would advertise
/// semantic search that silently never runs.
pub fn default_provider() -> &'static str {
    if cfg!(feature = "embed-fastembed") {
        "fastembed"
    } else {
        "none"
    }
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        EmbeddingConfig {
            provider: default_provider().to_string(),
            model: "multilingual-e5-small".to_string(),
            url: "http://localhost:8080/v1/embeddings".to_string(),
            dim: 256,
            default_weight: 0.5,
            min_similarity: None,
        }
    }
}

/// Consolidation configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationConfig {
    /// Cosine similarity at or above which two memories are considered related.
    pub sim_threshold: f64,
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        ConsolidationConfig {
            sim_threshold: 0.83,
        }
    }
}

/// How memory-returning tools render their results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ResponseMode {
    /// Full memory bodies (current behavior, default).
    #[default]
    Full,
    /// Terse, token-budgeted lines.
    Snippet,
}

/// Retrieval / response-rendering configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RetrievalConfig {
    /// Full bodies vs terse budgeted lines.
    #[serde(default)]
    pub response_mode: ResponseMode,
}

/// Per-store configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Default project id stamped onto memories that don't specify one.
    pub project_id: String,
    /// Whether to HMAC-sign entries on write (enterprise integrity).
    #[serde(default)]
    pub sign: bool,
    /// Embedding backend for semantic search.
    #[serde(default)]
    pub embedding: EmbeddingConfig,
    /// Consolidation behavior.
    #[serde(default)]
    pub consolidation: ConsolidationConfig,
    /// Retrieval / response rendering.
    #[serde(default)]
    pub retrieval: RetrievalConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            project_id: "default".to_string(),
            sign: false,
            embedding: EmbeddingConfig::default(),
            consolidation: ConsolidationConfig::default(),
            retrieval: RetrievalConfig::default(),
        }
    }
}

impl Config {
    /// Parse from TOML text.
    pub fn from_toml(text: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(text)
    }

    /// Serialize to TOML text.
    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_toml() {
        let c = Config {
            project_id: "demo".into(),
            sign: true,
            embedding: EmbeddingConfig {
                provider: "http".into(),
                ..EmbeddingConfig::default()
            },
            consolidation: ConsolidationConfig::default(),
            retrieval: RetrievalConfig::default(),
        };
        let parsed = Config::from_toml(&c.to_toml()).unwrap();
        assert_eq!(c, parsed);
    }

    #[test]
    fn defaults_fill_missing_fields() {
        let c = Config::from_toml("project_id = \"x\"\n").unwrap();
        assert_eq!(c.project_id, "x");
        assert!(!c.sign);
    }

    #[test]
    fn embedding_config_defaults() {
        let c = Config::from_toml("project_id = \"x\"\n").unwrap();
        assert_eq!(c.embedding.provider, "none");
        assert_eq!(c.embedding.default_weight, 0.5);
    }

    #[test]
    fn retrieval_defaults_to_full() {
        let c = Config::from_toml("project_id = \"x\"\n").unwrap();
        assert_eq!(c.retrieval.response_mode, ResponseMode::Full);
    }

    #[test]
    fn retrieval_response_mode_round_trips() {
        let c = Config {
            retrieval: RetrievalConfig {
                response_mode: ResponseMode::Snippet,
            },
            ..Config::default()
        };
        let parsed = Config::from_toml(&c.to_toml()).unwrap();
        assert_eq!(parsed.retrieval.response_mode, ResponseMode::Snippet);
    }
}
