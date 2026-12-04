//! The backbone must never reach the serving host's own hive: every call stays inside the space it
//! names. These reproduce S1 (channel leak across spaces) and S2 (raw hub recall) against a host
//! that has an active hive with an unrelated private project.

use std::path::PathBuf;
use std::sync::OnceLock;

use marrow_server::{config_from, handle, Config};
use serde_json::json;

/// One fake host hive per test process: env is process-global, so it is set exactly once.
fn host_hive() -> &'static PathBuf {
    static HIVE: OnceLock<PathBuf> = OnceLock::new();
    HIVE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        std::env::set_var("MARROW_HOME", dir.join("home"));
        std::env::set_var("MARROW_HUB", dir.join("hub"));
        let private = dir.join("private-project");
        marrow_store::Store::init(&private).unwrap();
        marrow_mcp::tools::call(
            &private,
            "mem_write",
            &json!({"kind": "fact", "topic": "payroll", "body": "SECRET-PAYROLL salaries live in the vault."}),
        )
        .unwrap();
        marrow_store::Hub::open()
            .unwrap()
            .register(&private, Some("private"))
            .unwrap();
        assert!(marrow_store::Hub::active(), "test hive must be active");
        dir
    })
}

fn server() -> (Config, tempfile::TempDir) {
    host_hive();
    let data = tempfile::tempdir().unwrap();
    (config_from(Some(data.path().to_path_buf()), None), data)
}

fn rpc(cfg: &Config, space: &str, tool: &str, args: serde_json::Value) -> String {
    let body = json!({"tool": tool, "project": space, "args": args}).to_string();
    let r = handle(cfg, "POST", "/v1/rpc", None, &body);
    assert_eq!(r.status, 200, "{}", r.body);
    r.body
}

#[test]
fn s1_channel_messages_stay_in_their_space() {
    let (cfg, _d) = server();
    rpc(
        &cfg,
        "alpha",
        "mem_ask",
        json!({"to": "all", "topic": "plan", "body": "alpha-only launch plan", "by": "alice"}),
    );
    let beta_inbox = rpc(&cfg, "beta", "mem_inbox", json!({"me": "bob"}));
    assert!(!beta_inbox.contains("alpha-only"), "leaked: {beta_inbox}");
    let beta_rooms = rpc(&cfg, "beta", "mem_rooms", json!({}));
    assert!(!beta_rooms.contains("alpha-only"), "leaked: {beta_rooms}");

    let alpha_inbox = rpc(&cfg, "alpha", "mem_inbox", json!({"me": "bob"}));
    assert!(alpha_inbox.contains("alpha-only"), "{alpha_inbox}");

    // Nothing landed in the host's own hive channel either.
    let core = marrow_store::Hub::open().unwrap().core().unwrap();
    let rooms = core.all_rooms(50).unwrap();
    assert!(
        rooms.iter().all(|r| !r.last_body.contains("alpha-only")),
        "space message written into the host hive"
    );
}

#[test]
fn s2_hub_tools_are_refused_server_side() {
    let (cfg, _d) = server();
    for tool in ["mem_hub_recall", "mem_hub_activity"] {
        let out = rpc(&cfg, "beta", tool, json!({"text": "PAYROLL"}));
        assert!(!out.contains("SECRET-PAYROLL"), "{tool} leaked: {out}");
        assert!(
            out.contains("\"ok\":false"),
            "{tool} must be refused: {out}"
        );
    }
}

#[test]
fn repository_tools_are_refused_server_side() {
    let (cfg, _d) = server();
    for tool in ["mem_list_stale", "mem_consolidate", "mem_ingest"] {
        let out = rpc(&cfg, "beta", tool, json!({}));
        assert!(
            out.contains("\"ok\":false"),
            "{tool} must be refused: {out}"
        );
    }
    let anchored = rpc(
        &cfg,
        "beta",
        "mem_write",
        json!({"kind": "fact", "body": "x", "anchor": {"file": "a.rs", "symbol": "f"}}),
    );
    assert!(anchored.contains("\"ok\":false"), "{anchored}");
}

#[test]
fn body_mentions_never_anchor_to_files_outside_the_space() {
    let (cfg, data) = server();
    std::fs::write(data.path().join("secret.rs"), "fn leak() { let k = 42; }\n").unwrap();
    let id = rpc(
        &cfg,
        "beta",
        "mem_write",
        json!({"kind": "fact", "body": "see ../secret.rs::leak for details"}),
    );
    let id: serde_json::Value = serde_json::from_str(&id).unwrap();
    let id = id["result"].as_str().unwrap();
    let read = rpc(&cfg, "beta", "mem_read", json!({"id": id}));
    assert!(
        !read.contains("let k = 42"),
        "host file content leaked: {read}"
    );
    assert!(!read.contains("code_anchors\":[{"), "{read}");
}
