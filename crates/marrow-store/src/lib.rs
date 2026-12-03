//! marrow-store: the Marrow memory store.
//!
//! SQLite (WAL) is the source of truth for reads; each memory is also exported as markdown under
//! `<root>/.marrow/memory`, from which `reindex` can rebuild the index. Writes are validated against the
//! memdocs schemas, optionally HMAC-signed, and persisted atomically. Code anchors are
//! staleness-checked against live code via marrow-core's S3∧S4 hybrid.

pub mod associative;
pub mod backend;
pub mod backend_local;
pub mod channel;
pub mod config;
pub mod consolidate;
pub mod convert;
pub mod coordinate;
pub mod edge;
pub mod embed;
#[cfg(feature = "embed-fastembed")]
pub mod embed_fastembed;
#[cfg(feature = "embed-http")]
pub mod embed_http;
pub mod handover;
pub mod hub;
pub mod identity;
pub mod index;
pub mod integrity;
pub mod provenance;
pub mod query;
pub mod rank;
pub mod sharing;
pub mod staleness;
pub mod store;
pub mod team;
pub mod util;
mod vecindex;

pub use associative::{ConnectedRecall, Neighbor};
pub use backend::{BackendError, Ctx, MemoryBackend};
pub use backend_local::LocalBackend;
pub use channel::Message;
pub use config::{default_provider, Config, EnrichConfig, EnrichMode, ResponseMode};
pub use consolidate::{
    Cluster, ClusterAction, ConsolidationOutcome, ConsolidationReport, Distiller,
    HeuristicDistiller, Verdict,
};
pub use coordinate::{knowledge_docs, Briefing, Claim, ClaimScope};
pub use handover::{DeparturePlan, DeparturePolicy, PrivatePolicy, TeamPolicy};
pub use hub::{Hub, HubEvent, HubHit, Project};

/// Whether this binary was built with a real semantic-embedding backend (local `fastembed` or
/// `http`). When false, only keyword search is available regardless of config.
pub fn semantic_supported() -> bool {
    cfg!(feature = "embed-fastembed") || cfg!(feature = "embed-http")
}
pub use edge::{Edge, EdgeCorpus, EdgeRel, Trust};
pub use embed::{EmbedError, Embedder, HashEmbedder};
pub use provenance::{MemoryRef, ProvenanceTrail};
pub use query::Query;
pub use sharing::SharedRemote;
pub use staleness::StaleHit;
pub use store::{Error, Store};
pub use team::{
    scan_secrets, signature_ok, unverified, Finding, GrantTarget, Nomination, ReadRecord, Viewer,
};
