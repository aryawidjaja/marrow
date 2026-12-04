//! marrowd — the local Marrow daemon.
//!
//! One per user. Owns the session registry and the message store (SQLite, WAL), runs the loop
//! guard, and pushes messages into idle agent sessions through each vendor's native wake channel.
//! Event-driven: blocks on its Unix socket, no polling loops, exits when idle.

pub mod client;
pub mod db;
pub mod guard;
pub mod paths;
pub mod protocol;
pub mod registry;
pub mod relay;
pub mod server;
pub mod wake;
