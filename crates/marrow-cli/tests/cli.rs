//! Drive the CLI through parsed args against a temp store and assert on its output.

use clap::Parser;
use marrow_cli::{run, Cli};

/// Every test runs in-process, so env vars are shared by the whole binary: set them ONCE (a per-test
/// `set_var` races other tests and swaps the device identity under them). One temp MARROW_HOME
/// keeps tests off the real `~/.marrow`; a bogus MARROWD_BIN means no test ever spawns a daemon.
fn test_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sandbox = std::env::temp_dir().join(format!("marrow-cli-tests-{}", std::process::id()));
        std::env::set_var("MARROW_HOME", sandbox.join("marrow-home"));
        std::env::set_var("MARROWD_BIN", "/nonexistent/marrowd");
        // `setup`/`uninstall` shell out to `claude mcp …` and read user-level config. Any test may
        // run them, in any order, so the sandbox must be in place before the FIRST command: user
        // config dirs in the sandbox, and stub `claude`/`codex` first on PATH that only log.
        std::env::set_var("CLAUDE_CONFIG_DIR", sandbox.join("user-claude"));
        std::env::set_var("CODEX_HOME", sandbox.join("user-codex"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = sandbox.join("stub-bin");
            std::fs::create_dir_all(&bin).unwrap();
            for name in ["claude", "codex"] {
                let stub = bin.join(name);
                let script = format!(
                    "#!/bin/sh\necho \"{name} $*\" >> '{}'\n",
                    bin.join("calls.log").display()
                );
                std::fs::write(&stub, script).unwrap();
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut dirs = vec![bin];
            dirs.extend(std::env::split_paths(&path));
            std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
        }
    });
}

/// Calls the stub `claude`/`codex` CLIs received (see [`test_env`]).
#[cfg(unix)]
fn stub_calls() -> String {
    let log = std::path::PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap())
        .with_file_name("stub-bin")
        .join("calls.log");
    std::fs::read_to_string(log).unwrap_or_default()
}

/// Run `marrow <args...>` rooted at `root`; return captured stdout (panics on error).
fn ok(root: &std::path::Path, args: &[&str]) -> String {
    test_env();
    let mut full = vec!["marrow", "--root", root.to_str().unwrap()];
    full.extend_from_slice(args);
    let cli = Cli::parse_from(full);
    let mut buf = Vec::new();
    run(cli, &mut buf).expect("command succeeds");
    String::from_utf8(buf).unwrap()
}

/// Like `ok`, but expects the command to return an error.
fn err(root: &std::path::Path, args: &[&str]) -> String {
    test_env();
    let mut full = vec!["marrow", "--root", root.to_str().unwrap()];
    full.extend_from_slice(args);
    let cli = Cli::parse_from(full);
    let mut buf = Vec::new();
    run(cli, &mut buf).expect_err("command fails")
}

#[test]
fn init_add_read_query_search_flow() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let out = ok(root, &["init"]);
    assert!(out.contains("Initialized"));

    let id = ok(
        root,
        &[
            "add",
            "--kind",
            "decision",
            "--topic",
            "auth",
            "We use JWT for sessions.",
        ],
    )
    .trim()
    .to_string();
    assert!(!id.is_empty());

    let read = ok(root, &["read", &id]);
    assert!(read.contains("type: decision"));
    assert!(read.contains("We use JWT for sessions."));

    let q = ok(root, &["query", "--kind", "decision"]);
    assert!(q.contains(&id));
    assert!(q.contains("1 result(s)"));

    let s = ok(root, &["search", "JWT"]);
    assert!(s.contains(&id), "search should find the memory");

    let none = ok(root, &["search", "kubernetes"]);
    assert!(none.contains("0 result(s)"));
}

#[test]
fn status_counts_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(root, &["add", "--kind", "fact", "--topic", "a", "fact one"]);
    ok(root, &["add", "--kind", "fact", "--topic", "b", "fact two"]);
    let status = ok(root, &["status"]);
    assert!(status.contains("total: 2"));
    assert!(status.contains("fact: 2"));
}

#[test]
fn supersede_then_only_new_is_active() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let old = ok(
        root,
        &["add", "--kind", "decision", "--topic", "auth", "Use JWT."],
    )
    .trim()
    .to_string();
    let new = ok(
        root,
        &[
            "supersede",
            &old,
            "--kind",
            "decision",
            "--topic",
            "auth",
            "Use opaque tokens.",
        ],
    )
    .trim()
    .to_string();
    // Active decision query returns only the new one.
    let q = ok(root, &["query", "--kind", "decision"]);
    assert!(q.contains(&new));
    assert!(q.contains("1 result(s)"), "superseded one is filtered out");
}

#[test]
fn invalid_write_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    // A decision with no topic violates the schema.
    let msg = err(
        root,
        &["add", "--kind", "decision", "decision without a topic"],
    );
    assert!(msg.contains("topic"), "got: {msg}");
}

#[test]
fn doctor_reindexes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(root, &["add", "--kind", "fact", "--topic", "x", "a fact"]);
    // Remove the index db, then doctor rebuilds it.
    std::fs::remove_file(root.join(".marrow/.index/sqlite.db")).unwrap();
    let out = ok(root, &["doctor"]);
    assert!(out.contains("Reindexed 1"));
    assert!(ok(root, &["status"]).contains("total: 1"));
}

#[test]
fn list_stale_reports_changed_code() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    // No code anchors yet -> nothing stale.
    let out = ok(root, &["list-stale", "--repo", root.to_str().unwrap()]);
    assert!(out.contains("0 stale anchor(s)"));
}

#[test]
fn anchor_then_staleness_tracks_code_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.to_str().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/auth.rs"),
        "pub fn issue_token(user: &str) -> String { format!(\"jwt:{user}\") }\n",
    )
    .unwrap();

    ok(root, &["init"]);
    let id = ok(
        root,
        &[
            "anchor",
            "--kind",
            "decision",
            "--topic",
            "auth",
            "--repo",
            repo,
            "--file",
            "src/auth.rs",
            "--symbol",
            "issue_token",
            "Auth issues a signed JWT string.",
        ],
    )
    .trim()
    .to_string();
    assert!(!id.is_empty());

    // Fresh anchor: nothing stale.
    assert!(ok(root, &["list-stale", "--repo", repo]).contains("0 stale anchor(s)"));

    // Change the function's behavior; the anchored memory must be flagged.
    std::fs::write(
        root.join("src/auth.rs"),
        "pub fn issue_token(user: &str) -> String { format!(\"opaque:{user}:v2\") }\n",
    )
    .unwrap();
    let stale = ok(root, &["list-stale", "--repo", repo]);
    assert!(stale.contains("1 stale anchor(s)"), "got: {stale}");
    assert!(stale.contains("issue_token"));
    assert!(stale.contains(&id));
}

#[test]
fn search_accepts_weight_flag() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(
        root,
        &["add", "--kind", "fact", "--topic", "x", "alpha beta"],
    );
    let hits = ok(root, &["search", "alpha", "--weight", "0"]);
    assert!(hits.contains("1 result(s)"));
}

#[test]
fn history_and_audit_track_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(root, &["add", "--kind", "fact", "--topic", "x", "a fact"]);
    ok(root, &["log", "--kind", "observe", "saw something"]);

    let hist = ok(root, &["history"]);
    assert!(hist.contains("write"));
    assert!(hist.contains("observe"));
    assert!(hist.contains("2 event(s)"));

    let audit = ok(root, &["audit"]);
    assert!(audit.contains("audit ok"));
    assert!(audit.contains("chain intact"));
}

#[test]
fn consolidate_reports_and_applies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.to_str().unwrap();
    ok(root, &["init"]);
    let first = ok(
        root,
        &["add", "--kind", "fact", "--topic", "a", "the disk is full"],
    );
    let second = ok(
        root,
        &["add", "--kind", "fact", "--topic", "b", "the disk is full"],
    );

    let report = ok(root, &["consolidate", "--repo", repo]);
    assert!(report.contains("related memories: 1"));
    assert!(report.contains("review cluster:"));
    assert!(report.contains(first.trim()));
    assert!(report.contains(second.trim()));

    let applied = ok(root, &["consolidate", "--repo", repo, "--apply"]);
    assert!(applied.contains("1 merged"));
    // After applying, no duplicates remain.
    assert!(ok(root, &["consolidate", "--repo", repo]).contains("related memories: 0"));
}

#[test]
fn recall_and_provenance_trace_usage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let id = ok(
        root,
        &[
            "add",
            "--kind",
            "fact",
            "--topic",
            "limits",
            "rate limit is 100 per minute",
        ],
    )
    .trim()
    .to_string();
    // recall records a retrieval
    let hits = ok(root, &["recall", "rate limit", "--by", "agent"]);
    assert!(hits.contains(&id));
    // provenance shows the write and the retrieval
    let prov = ok(root, &["provenance", &id]);
    assert!(prov.contains("written by"));
    assert!(prov.contains("retrieve"));
}

#[test]
fn claim_release_and_bootstrap_flow() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);

    // Agent A claims the auth refactor on a file.
    let claim_id = ok(
        root,
        &[
            "claim",
            "refactor auth",
            "--session",
            "a",
            "--file",
            "src/auth.rs",
            "--project",
            "demo",
        ],
    )
    .trim()
    .to_string();
    assert!(!claim_id.is_empty());

    // Agent B checks the same file and sees the collision.
    let overlap = ok(
        root,
        &["claims", "--file", "src/auth.rs", "--project", "demo"],
    );
    assert!(overlap.contains("refactor auth"));
    assert!(overlap.contains("1 active claim(s)"));

    // Activity shows the claim event.
    let act = ok(root, &["activity"]);
    assert!(act.contains("claim"));

    // Release it; no claims remain.
    ok(root, &["release", &claim_id]);
    let after = ok(root, &["claims"]);
    assert!(after.contains("0 active claim(s)"));

    // Bootstrap announces a session; released claims cost the briefing nothing.
    let brief = ok(root, &["bootstrap", "set up auth", "--project", "demo"]);
    assert!(brief.contains("goal: set up auth"));
    assert!(!brief.contains("claims ("), "{brief}");
    assert!(brief.contains("more: mem_recall"), "{brief}");
}

#[test]
fn setup_scaffolds_hooks_settings_and_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // `test_env` (run by `ok`) sandboxes user config and puts stub CLIs first on PATH.
    ok(root, &["setup"]);
    #[cfg(unix)]
    {
        let calls = stub_calls();
        assert!(calls.contains("claude mcp add marrow -s user"), "{calls}");
        // Codex is present (the stub), so it is wired inside the project and nowhere else.
        let hooks = std::fs::read_to_string(root.join(".codex/hooks.json")).unwrap();
        assert!(hooks.contains("session register"), "{hooks}");
        assert!(!root.join("user-codex").exists());
    }

    assert!(root.join(".claude/hooks/marrow-bootstrap.sh").exists());
    assert!(root.join(".claude/hooks/marrow-guard.sh").exists());
    assert!(root.join(".claude/hooks/marrow-progress.sh").exists());
    assert!(root.join(".claude/settings.json").exists());
    assert!(root.join(".claude/commands/marrow-save.md").exists());
    let claude_md = std::fs::read_to_string(root.join("CLAUDE.md")).unwrap();
    assert!(
        claude_md.contains("marrow:begin"),
        "guidance block added to CLAUDE.md"
    );

    // Uninstall shells out to `claude mcp remove` too: only with the stub in front of it.
    #[cfg(unix)]
    {
        let gone = ok(root, &["uninstall"]);
        assert!(gone.contains("codex hooks -> removed"), "{gone}");
        assert!(!root.join(".codex/hooks.json").exists());
        assert!(!root.join(".claude/hooks/marrow-guard.sh").exists());
    }
}

#[test]
fn embed_sets_backend_and_status_reflects_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);

    // Default build has no semantic support, so status reports keyword search.
    assert!(ok(root, &["status"]).contains("search: keyword"));

    let out = ok(root, &["embed", "fastembed"]);
    assert!(out.contains("set to 'fastembed'"));
    // Config persisted.
    let cfg = std::fs::read_to_string(root.join(".marrow/.marrow.toml")).unwrap();
    assert!(cfg.contains("provider = \"fastembed\""));
    // Configuration is not capability: a binary without the feature must not claim semantic
    // search is active.
    let status = ok(root, &["status"]);
    assert!(status.contains("search: keyword"));
    assert!(status.contains("configured but unavailable"));
}

#[test]
fn bare_invocation_shows_getting_started() {
    let dir = tempfile::tempdir().unwrap();
    let out = ok(dir.path(), &[]);
    assert!(out.contains("shared memory for AI agents"));
    assert!(out.contains("marrow setup"));
}

#[test]
fn ingest_lists_docs_with_distill_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    std::fs::write(root.join("README.md"), "# readme").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/architecture.md"), "arch").unwrap();

    let out = ok(root, &["ingest"]);
    assert!(out.contains("README.md"));
    assert!(out.contains("docs/architecture.md"));
    assert!(out.contains("mem_write"));
    assert!(out.contains("distill"));

    // A project with no docs says so plainly.
    let empty = tempfile::tempdir().unwrap();
    ok(empty.path(), &["init"]);
    assert!(ok(empty.path(), &["ingest"]).contains("No knowledge docs"));
}

#[test]
fn consolidate_if_due_runs_only_past_threshold_and_bootstrap_nudges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);

    // A few writes: not due, no nudge.
    for i in 0..3 {
        ok(
            root,
            &[
                "add",
                "--kind",
                "fact",
                "--topic",
                &format!("t{i}"),
                &format!("body {i}"),
            ],
        );
    }
    assert!(ok(root, &["consolidate", "--if-due"]).contains("not due"));
    assert!(!ok(root, &["bootstrap", "resume", "--project", "demo"]).contains("maintenance:"));

    // Cross the threshold (20 writes since last consolidation).
    for i in 3..20 {
        ok(
            root,
            &[
                "add",
                "--kind",
                "fact",
                "--topic",
                &format!("t{i}"),
                &format!("body {i}"),
            ],
        );
    }
    let brief = ok(root, &["bootstrap", "resume", "--project", "demo"]);
    assert!(brief.contains("maintenance:"));
    assert!(brief.contains("marrow consolidate"));

    // Now --if-due applies, and a second call is a no-op again (counter reset).
    assert!(ok(root, &["consolidate", "--if-due"]).contains("applied:"));
    assert!(ok(root, &["consolidate", "--if-due"]).contains("not due"));
}

#[test]
fn release_by_session_frees_all_that_sessions_claims() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(
        root,
        &[
            "claim",
            "edit a",
            "--session",
            "s1",
            "--file",
            "a.rs",
            "--project",
            "demo",
        ],
    );
    ok(
        root,
        &[
            "claim",
            "edit b",
            "--session",
            "s1",
            "--file",
            "b.rs",
            "--project",
            "demo",
        ],
    );
    ok(
        root,
        &[
            "claim",
            "edit c",
            "--session",
            "other",
            "--file",
            "c.rs",
            "--project",
            "demo",
        ],
    );
    assert!(ok(root, &["claims"]).contains("3 active claim(s)"));

    let out = ok(root, &["release", "--session", "s1"]);
    assert!(out.contains("released 2 claim(s) for session s1"));
    // s1's two are gone; the other session's claim remains.
    let after = ok(root, &["claims"]);
    assert!(after.contains("1 active claim(s)"));
    assert!(after.contains("edit c"));
}

#[test]
fn watch_shows_other_sessions_then_advances_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Mail comes from marrowd; `test_env` points it at a temp home with no daemon binary.
    assert!(ok(root, &["daemon", "status"]).contains("not running"));
    ok(root, &["init"]);
    ok(
        root,
        &[
            "claim",
            "refactor auth",
            "--session",
            "other",
            "--file",
            "src/auth.rs",
            "--project",
            "demo",
        ],
    );
    ok(
        root,
        &[
            "progress",
            "edited the parser",
            "--session",
            "other",
            "--file",
            "src/parser.rs",
        ],
    );

    let first = ok(root, &["watch", "--session", "me"]);
    assert!(first.contains("refactor auth"));
    assert!(first.contains("edited the parser"));

    // Watermark advanced: the deltas are gone, but the still-active claim is noted.
    let second = ok(root, &["watch", "--session", "me"]);
    assert!(!second.contains("edited the parser"));
    assert!(second.contains("other session(s) hold active claims"));

    // My own activity never shows up as someone else's.
    ok(
        root,
        &[
            "progress",
            "my own edit",
            "--session",
            "me",
            "--file",
            "src/me.rs",
        ],
    );
    assert!(!ok(root, &["watch", "--session", "me"]).contains("my own edit"));
}

#[test]
fn bootstrap_nudges_ingest_when_empty_with_docs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    std::fs::write(root.join("README.md"), "# readme").unwrap();

    let brief = ok(root, &["bootstrap", "resume", "--project", "demo"]);
    assert!(brief.contains("onboarding"));
    assert!(brief.contains("marrow ingest"));
}

#[test]
fn share_queue_approve_reject_grant_revoke_and_audit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let clean = ok(
        root,
        &["add", "--kind", "fact", "--topic", "ci", "CI runs on push."],
    )
    .trim()
    .to_string();
    let secret = ok(
        root,
        &[
            "add",
            "--kind",
            "fact",
            "--topic",
            "db",
            "DB_PASSWORD=correcthorse99",
        ],
    )
    .trim()
    .to_string();
    assert!(ok(root, &["share", "queue"]).contains("nothing waiting"));

    let store = marrow_store::Store::open(root).unwrap();
    store
        .nominate(&clean, "everyone needs it", "claude")
        .unwrap();
    store.nominate(&secret, "", "claude").unwrap();
    let queue = ok(root, &["share", "queue"]);
    assert!(
        queue.contains(&clean) && queue.contains("everyone needs it"),
        "{queue}"
    );
    assert!(
        queue.contains("BLOCKED") && queue.contains("env_secret"),
        "{queue}"
    );

    assert!(err(root, &["share", "approve", &secret]).contains("env_secret"));
    assert!(ok(root, &["share", "reject", &secret]).contains("stays private"));
    assert!(ok(root, &["share", "approve", &clean]).contains("visible to the team"));
    assert!(ok(root, &["share", "queue"]).contains("nothing waiting"));

    // A teammate (e.g. through the server) reads as their own viewer.
    store.set_viewer(Some(marrow_store::Viewer::member("bob")), "mem_read");
    assert!(store.read(&secret).unwrap().is_none());
    assert!(store.read(&clean).unwrap().is_some());
    assert!(ok(root, &["grant", "bob", "--id", &secret, "--expires", "30d"]).contains("until"));
    assert!(store.read(&secret).unwrap().is_some());
    assert!(ok(root, &["revoke", "bob", "--id", &secret]).contains("revoked"));
    assert!(store.read(&secret).unwrap().is_none());
    assert!(ok(root, &["grant", "bob", "--topic", "DB"]).contains("granted"));
    assert!(store.read(&secret).unwrap().is_some());
    assert!(ok(root, &["revoke", "bob", "--topic", "db"]).contains("revoked"));
    assert!(store.read(&secret).unwrap().is_none());

    let audit = ok(root, &["audit", "reads"]);
    assert!(
        audit.contains("bob read") && audit.contains(&clean),
        "{audit}"
    );
    assert!(err(root, &["share"]).contains("--gateway"));
}

#[test]
fn without_a_terminal_the_cli_is_not_a_human() {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return; // run interactively: a person is at the terminal
    }
    let dir = tempfile::tempdir().unwrap();
    let e = err(dir.path(), &["daemon", "resume", "r_x"]);
    assert!(e.contains("terminal"), "{e}");
}

#[test]
fn handover_brief_is_cited_deterministic_and_filtered_for_its_recipient() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let add = |topic: &str, body: &str| {
        ok(root, &["add", "--kind", "decision", "--topic", topic, body])
            .trim()
            .to_string()
    };
    let shared = add(
        "storage",
        "SQLite is the source of truth; markdown is the export.",
    );
    let private = add("payroll", "QUOKKA payroll host rotation stays with me.");
    ok(root, &["share", "approve", &shared]);

    let mine = ok(root, &["handover"]);
    assert_eq!(mine, ok(root, &["handover"]), "deterministic");
    assert!(mine.contains("## Recent decisions") && mine.contains(&private));
    for line in mine.lines().filter(|l| l.starts_with("- ")) {
        assert!(
            line.contains('[') || line == "- none" || line.starts_with("- marrowd"),
            "uncited: {line}"
        );
    }

    let bobs = ok(root, &["handover", "--to", "bob"]);
    assert!(
        bobs.contains(&shared) && bobs.contains("for: bob"),
        "{bobs}"
    );
    assert!(
        !bobs.contains(&private) && !bobs.contains("QUOKKA"),
        "{bobs}"
    );

    let file = root.join("brief.md");
    let said = ok(
        root,
        &["handover", "--to", "bob", "--out", file.to_str().unwrap()],
    );
    assert!(said.contains("wrote the handover brief"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), bobs);
    assert!(err(root, &["handover", "--since", "soon"]).contains("--since"));
}

#[test]
fn departure_policy_is_visible_and_dry_run_until_applied() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let shown = ok(root, &["policy", "show"]);
    assert!(
        shown.contains("team_memories = \"keep\"")
            && shown.contains("private_memories = \"stay-private\"")
            && shown.contains("EU workplaces"),
        "{shown}"
    );

    let add = |topic: &str, body: &str| {
        ok(root, &["add", "--kind", "fact", "--topic", topic, body])
            .trim()
            .to_string()
    };
    let team = add("ci", "CI runs on every push.");
    let private = add("notes", "my own notes");
    ok(root, &["share", "approve", &team]);
    let owner_line = |id: &str| {
        ok(root, &["read", id])
            .lines()
            .find(|l| l.starts_with("owner:"))
            .unwrap_or_default()
            .to_string()
    };
    let leaver = owner_line(&team)
        .trim_start_matches("owner:")
        .trim()
        .to_string();
    assert!(leaver.starts_with("ed25519:"), "{leaver}");

    std::fs::write(
        root.join(".marrow/policy.toml"),
        "[departure]\nteam_memories = \"transfer:bob\"\nprivate_memories = \"expire:30\"\n",
    )
    .unwrap();
    assert!(ok(root, &["policy", "show"]).contains("transfer:bob"));

    let dry = ok(root, &["departure", &leaver]);
    assert!(dry.contains("dry run") && dry.contains(&team), "{dry}");
    assert_eq!(
        owner_line(&team),
        format!("owner: {leaver}"),
        "dry run changes nothing"
    );

    let done = ok(root, &["departure", &leaver, "--apply"]);
    assert!(done.contains("applied"), "{done}");
    assert_eq!(owner_line(&team), "owner: bob");
    let kept = ok(root, &["read", &private]);
    assert!(
        kept.contains("visibility: private") && kept.contains(&format!("owner: {leaver}")),
        "{kept}"
    );
    assert!(kept.contains("expires_at:"), "{kept}");
    assert!(ok(root, &["history"]).contains("transfer"));
}

/// Three conversation turns, a day apart, as the benchmark harness sends them.
fn turns_jsonl(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("turns.jsonl");
    let line = |id: &str, day: u32, text: &str| {
        serde_json::json!({
            "id": id, "text": text, "occurred_at": format!("2024-04-{day:02}T12:00:00Z"),
            "speaker": "Craig Baker", "role": "user", "title": "chat"
        })
        .to_string()
    };
    let body = [
        line(
            "1_s001_t0000",
            1,
            "My knee started hurting after the marathon.",
        ),
        line(
            "1_s001_t0001",
            2,
            "The physio said my knee needs two weeks of rest.",
        ),
        String::new(),
        line(
            "1_s002_t0000",
            3,
            "Knee is fine now, back to running every morning.",
        ),
    ]
    .join("\n");
    std::fs::write(&path, body).unwrap();
    path
}

fn search_json(root: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let mut full = vec!["search", "--json"];
    full.extend_from_slice(args);
    serde_json::from_str(&ok(root, &full)).unwrap()
}

#[test]
fn import_never_writes_into_a_parent_store() {
    let dir = tempfile::tempdir().unwrap();
    ok(dir.path(), &["init"]);
    let child = dir.path().join("run");
    std::fs::create_dir(&child).unwrap();
    let file = turns_jsonl(&child);
    let out = ok(&child, &["import", "--jsonl", file.to_str().unwrap()]);
    assert_eq!(out.trim(), "imported 3, skipped 0");
    assert!(child.join(".marrow").is_dir(), "store created at --root");
    assert!(!ok(dir.path(), &["history"]).contains("imported"));
}

#[test]
fn import_splits_long_turns_into_passages_citing_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let long = (0..40)
        .map(|i| format!("Sentence {i} about the garden."))
        .collect::<Vec<_>>()
        .join(" ");
    let line = serde_json::json!({"id": "t1", "text": format!("{long}\nThe pond needs a heron net."),
        "role": "assistant", "occurred_at": "2024-04-01T12:00:00Z"});
    let file = root.join("long.jsonl");
    std::fs::write(&file, format!("{line}\n")).unwrap();
    let f = file.to_str().unwrap();
    let out = ok(root, &["import", "--jsonl", f, "--chunk-tokens", "40"]);
    let n: usize = out
        .split_whitespace()
        .nth(1)
        .unwrap()
        .trim_end_matches(',')
        .parse()
        .unwrap();
    assert!(n >= 7, "{out}");
    assert!(ok(root, &["import", "--jsonl", f, "--chunk-tokens", "40"]).starts_with("imported 0"));
    let hits = search_json(root, &["heron"]);
    let first = &hits["results"][0];
    assert_eq!(first["sources"][0]["sourceId"], "t1");
    let content = first["content"].as_str().unwrap();
    assert!(
        content.starts_with("assistant: ") && content.contains("heron") && content.len() < 200,
        "{content}"
    );
}

#[test]
fn search_json_groups_a_turns_passages_and_orders_by_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let rows = [
        (
            "old",
            "2024-04-01T12:00:00Z",
            "The garden pond tank holds exactly 40 litres of water.\nWe put a heron net over the pond after the fish went.",
        ),
        (
            "new",
            "2024-04-02T12:00:00Z",
            "Update: we swapped the pond tank, it holds 60 litres now.\nThe old pump was too weak, so a new pump came with it.",
        ),
    ];
    let lines: String = rows
        .iter()
        .map(|(id, at, text)| {
            format!(
                "{}\n",
                serde_json::json!({"id": id, "text": text, "role": "user", "occurred_at": at})
            )
        })
        .collect();
    let file = root.join("t.jsonl");
    std::fs::write(&file, lines).unwrap();
    ok(
        root,
        &[
            "import",
            "--jsonl",
            file.to_str().unwrap(),
            "--chunk-tokens",
            "16",
        ],
    );

    let flat = search_json(root, &["pond tank litres heron pump"]);
    let grouped = search_json(
        root,
        &[
            "--group-turns",
            "--chronological",
            "pond tank litres heron pump",
        ],
    );
    let results = grouped["results"].as_array().unwrap();
    assert!(
        results.len() < flat["results"].as_array().unwrap().len(),
        "{grouped}"
    );
    let ids: Vec<_> = results
        .iter()
        .map(|r| r["sources"][0]["sourceId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["old", "new"], "oldest first, one result per turn");
    let old = results[0]["content"].as_str().unwrap();
    assert!(
        old.starts_with("user: The garden pond tank") && old.matches("user: ").count() == 1,
        "{old}"
    );
    assert_eq!(grouped["usedEvidenceTokens"], flat["usedEvidenceTokens"]);
}

#[test]
fn import_is_idempotent_on_the_turn_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    let file = turns_jsonl(root);
    let file = file.to_str().unwrap();
    assert_eq!(
        ok(root, &["import", "--jsonl", file]).trim(),
        "imported 3, skipped 0"
    );
    assert_eq!(
        ok(root, &["import", "--jsonl", file]).trim(),
        "imported 0, skipped 3"
    );
    assert_eq!(
        search_json(root, &["knee"])["results"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(ok(root, &["history"]).contains("imported 3, skipped 0"));

    std::fs::write(root.join("bad.jsonl"), "{\"text\": \"no id\"}\n").unwrap();
    let e = err(
        root,
        &[
            "import",
            "--jsonl",
            root.join("bad.jsonl").to_str().unwrap(),
        ],
    );
    assert!(e.contains("line 1"), "{e}");
}

#[test]
fn search_json_has_the_harness_shape_and_filters_by_as_of() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(
        root,
        &["import", "--jsonl", turns_jsonl(root).to_str().unwrap()],
    );

    let all = search_json(root, &["--limit", "5", "knee"]);
    assert!(all["asOf"].is_null());
    let first = &all["results"][0];
    assert_eq!(first["rank"], 1);
    let content = first["content"].as_str().unwrap();
    assert!(content.starts_with("Craig Baker (user): "), "{content}");
    assert!(first["id"].as_str().unwrap().starts_with("imp_"));
    let source = &first["sources"][0];
    assert!(source["sourceId"].as_str().unwrap().starts_with("1_s00"));
    assert_eq!(source["occurredAt"], first["occurredAt"]);
    let used: u64 = all["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["content"].as_str().unwrap().chars().count().div_ceil(4) as u64)
        .sum();
    assert_eq!(all["usedEvidenceTokens"], used);

    // Only turns that had happened by the as-of time, ranked within that slice.
    let early = search_json(root, &["--as-of", "2024-04-02T12:00:00+00:00", "knee"]);
    assert_eq!(early["asOf"], "2024-04-02T12:00:00.000000000Z");
    let when: Vec<&str> = early["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["occurredAt"].as_str().unwrap())
        .collect();
    assert_eq!(when.len(), 2, "{when:?}");
    assert!(
        when.iter().all(|w| *w <= "2024-04-02T12:00:00.000000000Z"),
        "{when:?}"
    );
}

#[test]
fn search_json_packs_the_token_budget_greedily() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(
        root,
        &["import", "--jsonl", turns_jsonl(root).to_str().unwrap()],
    );
    // Each turn costs ~17 tokens: 40 fits two, never part of a third; 5 fits none.
    let two = search_json(root, &["--max-tokens", "40", "knee"]);
    assert_eq!(two["results"].as_array().unwrap().len(), 2);
    assert!(two["usedEvidenceTokens"].as_u64().unwrap() <= 40);
    let none = search_json(root, &["--max-tokens", "5", "knee"]);
    assert!(none["results"].as_array().unwrap().is_empty());
    assert_eq!(none["usedEvidenceTokens"], 0);

    // The best hit is too big for the budget: it is skipped and the smaller ones still fill it.
    let long = format!(
        "{{\"id\": \"1_s003_t0000\", \"text\": \"{}\"}}\n",
        "knee pain again, ".repeat(30)
    );
    std::fs::write(root.join("long.jsonl"), long).unwrap();
    ok(
        root,
        &[
            "import",
            "--jsonl",
            root.join("long.jsonl").to_str().unwrap(),
        ],
    );
    let top = search_json(root, &["knee"]);
    assert_eq!(top["results"][0]["sources"][0]["sourceId"], "1_s003_t0000");
    let packed = search_json(root, &["--max-tokens", "40", "knee"]);
    assert_eq!(packed["results"].as_array().unwrap().len(), 2);
    // The limit counts what was returned, not what was skipped.
    let one = search_json(root, &["--max-tokens", "40", "--limit", "1", "knee"]);
    assert_eq!(one["results"].as_array().unwrap().len(), 1);
}

#[test]
fn search_context_adds_the_surrounding_turns_in_time_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(
        root,
        &["import", "--jsonl", turns_jsonl(root).to_str().unwrap()],
    );
    let sources = |args: &[&str]| -> Vec<String> {
        search_json(root, args)["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["sources"][0]["sourceId"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(sources(&["physio"]), ["1_s001_t0001"]);
    // The hit first, then the turn before it, then the turn after it.
    assert_eq!(
        sources(&["--context", "1", "physio"]),
        ["1_s001_t0001", "1_s001_t0000", "1_s002_t0000"]
    );
    // Context honours the same filters as the hits: nothing after the as-of time.
    assert_eq!(
        sources(&[
            "--context",
            "1",
            "--as-of",
            "2024-04-02T12:00:00Z",
            "physio"
        ]),
        ["1_s001_t0001", "1_s001_t0000"]
    );
}

#[test]
fn imported_turns_embed_in_batches_and_the_vector_lane_honours_as_of() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ok(root, &["init"]);
    ok(root, &["embed", "hash"]);
    let out = ok(
        root,
        &["import", "--jsonl", turns_jsonl(root).to_str().unwrap()],
    );
    assert!(out.contains("embedded 3"), "{out}");
    let early = search_json(
        root,
        &[
            "--weight",
            "1",
            "--as-of",
            "2024-04-01T23:00:00Z",
            "knee marathon",
        ],
    );
    let results = early["results"].as_array().unwrap();
    assert!(!results.is_empty());
    assert!(results
        .iter()
        .all(|r| r["occurredAt"].as_str().unwrap() <= "2024-04-01T23:00:00Z"));
    assert!(ok(root, &["doctor"]).contains("Reindexed 3 mem(s); embedded 0"));
}
