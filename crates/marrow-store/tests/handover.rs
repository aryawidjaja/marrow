//! Asking an absent owner (answers come only from what they published to you) and the departure
//! policy (dry run by default; private memories are never exposed).

use marrow_memdocs::{Frontmatter, Memory, MemoryKind, Provenance, Scope, Visibility};
use marrow_store::identity::Identity;
use marrow_store::{DeparturePolicy, PrivatePolicy, Store, TeamPolicy, Viewer};

fn mem(kind: MemoryKind, topic: &str, body: &str) -> Memory {
    Memory {
        frontmatter: Frontmatter {
            kind,
            topic: Some(topic.into()),
            area: Some("ops".into()),
            scope: Scope {
                project_id: "p".into(),
            },
            provenance: Provenance {
                written_by: "test".into(),
                ..Provenance::default()
            },
            ..Frontmatter::default()
        },
        body: body.into(),
    }
}

/// alice: a private vault decision and a published deploy fact; carol: a published deploy fact.
fn setup() -> (tempfile::TempDir, Store, String, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_identity(Identity::load_or_create_in(&dir.path().join("home")).unwrap());
    let write_as = |who: &str, m: &mut Memory, share: bool| {
        store.set_viewer(Some(Viewer::member(who)), "test");
        let id = store.write(m).unwrap();
        if share {
            store.approve_share(&id, false).unwrap();
        }
        id
    };
    let secret = write_as(
        "alice",
        &mut mem(
            MemoryKind::Decision,
            "vault",
            "ZEBRAFISH payroll rotation for deploys runs from the vault host",
        ),
        false,
    );
    let deploys = write_as(
        "alice",
        &mut mem(
            MemoryKind::Fact,
            "deploys",
            "Deploys run on Fridays after the freeze.",
        ),
        true,
    );
    let carols = write_as(
        "carol",
        &mut mem(
            MemoryKind::Fact,
            "deploy window",
            "Deploys pause during the holidays.",
        ),
        true,
    );
    store.set_viewer(None, "test");
    (dir, store, secret, deploys, carols)
}

#[test]
fn offline_answers_come_only_from_what_the_owner_published() {
    let (_d, store, secret, deploys, carols) = setup();
    store.set_viewer(Some(Viewer::member("bob")), "test");
    let hits = store
        .published_by("alice", "When do deploys run?", 5)
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|m| m.frontmatter.id.as_str()).collect();
    assert_eq!(ids, vec![deploys.as_str()], "only alice's published fact");

    // Her private decision never answers, for bob or even for the store owner.
    assert!(store
        .published_by("alice", "ZEBRAFISH payroll vault", 5)
        .unwrap()
        .is_empty());
    store.set_viewer(None, "test");
    assert!(store
        .published_by("alice", "ZEBRAFISH payroll vault", 5)
        .unwrap()
        .iter()
        .all(|m| m.frontmatter.id != secret));
    // Filler words alone match nothing: no guessing.
    store.set_viewer(Some(Viewer::member("bob")), "test");
    assert!(store
        .published_by("alice", "what is it?", 5)
        .unwrap()
        .is_empty());
    // The viewer is restored afterwards.
    assert_eq!(store.viewer(), Some(Viewer::member("bob")));

    // The answer is a cross-person read: alice sees it; carol's memory was not read.
    store.set_viewer(None, "test");
    let reads = store.reads(50).unwrap();
    assert!(reads
        .iter()
        .any(|r| r.viewer == "bob" && r.memory_id == deploys && r.via == "mem_ask_owner"));
    assert!(reads.iter().all(|r| r.memory_id != carols));
}

#[test]
fn departure_is_a_dry_run_until_applied_and_never_exposes_private_memories() {
    let (_d, store, secret, deploys, carols) = setup();
    let policy = DeparturePolicy {
        team_memories: TeamPolicy::Transfer("bob".into()),
        private_memories: PrivatePolicy::Expire(30),
    };
    let plan = store.departure("alice", &policy, false).unwrap();
    assert_eq!(plan.team, vec![deploys.clone()]);
    assert_eq!(plan.private, vec![secret.clone()]);
    let unchanged = store.read(&deploys).unwrap().unwrap();
    assert_eq!(unchanged.frontmatter.owner.as_deref(), Some("alice"));

    let before = store.read(&deploys).unwrap().unwrap().frontmatter.signer;
    store.departure("alice", &policy, true).unwrap();
    let moved = store.read(&deploys).unwrap().unwrap();
    assert_eq!(moved.frontmatter.owner.as_deref(), Some("bob"));
    assert_eq!(
        moved.frontmatter.signer, before,
        "the original signer stays"
    );
    assert!(marrow_store::signature_ok(&moved));
    let private = store.read(&secret).unwrap().unwrap();
    assert_eq!(private.frontmatter.owner.as_deref(), Some("alice"));
    assert_eq!(private.frontmatter.visibility, Some(Visibility::Private));
    assert!(private
        .frontmatter
        .decay
        .and_then(|d| d.expires_at)
        .is_some());
    let carol = store.read(&carols).unwrap().unwrap();
    assert_eq!(carol.frontmatter.owner.as_deref(), Some("carol"));

    // bob still cannot see alice's private memory; the transfer is a signed ledger event.
    store.set_viewer(Some(Viewer::member("bob")), "test");
    assert!(store.read(&secret).unwrap().is_none());
    store.set_viewer(None, "test");
    let ev = store
        .history()
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "transfer")
        .expect("transfer event");
    assert_eq!(ev.memory_id.as_deref(), Some(deploys.as_str()));
    assert_eq!(ev.data["to"], "bob");
    let statement = format!("marrow-transfer-v1\0{deploys}\0alice\0bob");
    assert!(marrow_store::identity::verify_bytes(
        statement.as_bytes(),
        ev.data["sig"].as_str().unwrap(),
        ev.data["signer"].as_str().unwrap()
    ));

    // The default policy keeps everything as it is; a member cannot run a departure.
    let kept = store
        .departure("carol", &DeparturePolicy::default(), true)
        .unwrap();
    assert!(kept.team.is_empty() && kept.private.is_empty() && kept.kept_team == 1);
    store.set_viewer(Some(Viewer::member("bob")), "test");
    assert!(store.departure("alice", &policy, false).is_err());
}
