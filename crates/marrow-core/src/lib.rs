//! marrow-core: code-anchored staleness detection.
//!
//! Anchors a memory to a code symbol (Rust, TypeScript/TSX/JavaScript, Python, Go — chosen
//! by file extension) and decides whether it is still valid after the code changes, by
//! combining a structural AST fingerprint (S3) with a cross-file relocation search (S4)
//! and flagging stale only when both agree. Checking many anchors? Share one [`Checker`].
//!
//! ```no_run
//! use std::path::Path;
//! use marrow_core::{seed_anchor, check_anchor};
//!
//! let repo = Path::new(".");
//! if let Some(anchor) = seed_anchor(repo, "src/lib.rs", "seed_anchor") {
//!     let verdict = check_anchor(repo, &anchor);
//!     println!("stale = {}, relocated = {:?}", verdict.stale, verdict.relocated_to);
//! }
//! ```

pub mod anchor;
pub mod fingerprint;
mod gitignore;
pub mod parser;
pub mod relocation;
pub mod symbols;
pub mod types;

pub use anchor::{check_anchor, extract_anchor_refs, seed_anchor, Checker};
pub use fingerprint::{fingerprint, fingerprint_in};
pub use parser::Lang;
pub use symbols::{analyze, iter_symbols, Symbol};
pub use types::{Anchor, Verdict};
