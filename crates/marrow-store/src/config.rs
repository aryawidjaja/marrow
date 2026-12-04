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

/// Whether storing asks a model to extract typed facts (`[enrich]`). Off sends nothing anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EnrichMode {
    #[default]
    Off,
    Llm,
}

impl EnrichMode {
    fn parse(s: &str) -> Option<EnrichMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(EnrichMode::Off),
            "llm" | "on" => Some(EnrichMode::Llm),
            _ => None,
        }
    }
}

/// LLM-assisted storing: an OpenAI-compatible chat-completions endpoint that `marrow import`
/// sends turns to when `mode = "llm"`. The key itself lives only in the environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichConfig {
    pub mode: EnrichMode,
    /// Base URL of the API; `/chat/completions` is appended.
    pub base_url: String,
    pub model: String,
    /// Name of the environment variable holding the API key.
    pub api_key_env: String,
}

impl Default for EnrichConfig {
    fn default() -> Self {
        EnrichConfig {
            mode: EnrichMode::Off,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            model: "anthropic/claude-haiku-5.5".to_string(),
            api_key_env: "MARROW_LLM_API_KEY".to_string(),
        }
    }
}

impl EnrichConfig {
    /// The mode in force: `MARROW_ENRICH=off|llm` wins over the config.
    pub fn effective_mode(&self) -> EnrichMode {
        self.mode_given(std::env::var("MARROW_ENRICH").ok().as_deref())
    }

    fn mode_given(&self, env: Option<&str>) -> EnrichMode {
        env.and_then(EnrichMode::parse).unwrap_or(self.mode)
    }

    /// The API key and the variable it came from: `api_key_env`, then `OPENROUTER_API_KEY`, then
    /// `OPENAI_API_KEY`. `None` is fine for local endpoints that need no key.
    pub fn api_key(&self) -> Option<(String, String)> {
        [
            self.api_key_env.as_str(),
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ]
        .into_iter()
        .find_map(|name| {
            let key = std::env::var(name).ok().filter(|k| !k.trim().is_empty())?;
            Some((name.to_string(), key))
        })
    }
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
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
    /// LLM-assisted storing. Left out of the file while it is all defaults (off).
    #[serde(default, skip_serializing_if = "is_default")]
    pub enrich: EnrichConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            project_id: "default".to_string(),
            sign: false,
            embedding: EmbeddingConfig::default(),
            consolidation: ConsolidationConfig::default(),
            retrieval: RetrievalConfig::default(),
            enrich: EnrichConfig::default(),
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
            enrich: EnrichConfig::default(),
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

    #[test]
    fn enrich_is_off_and_unwritten_by_default_and_the_env_wins() {
        let c = Config::from_toml("project_id = \"x\"\n").unwrap();
        assert_eq!(c.enrich, EnrichConfig::default());
        assert!(!c.to_toml().contains("enrich"));

        let on = Config::from_toml("project_id = \"x\"\n[enrich]\nmode = \"llm\"\n").unwrap();
        assert_eq!(on.enrich.mode, EnrichMode::Llm);
        assert_eq!(on.enrich.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(Config::from_toml(&on.to_toml()).unwrap(), on);
        assert_eq!(on.enrich.mode_given(Some("off")), EnrichMode::Off);
        assert_eq!(c.enrich.mode_given(Some("llm")), EnrichMode::Llm);
        assert_eq!(on.enrich.mode_given(Some("garbage")), EnrichMode::Llm);
        assert_eq!(on.enrich.mode_given(None), EnrichMode::Llm);
    }
}
