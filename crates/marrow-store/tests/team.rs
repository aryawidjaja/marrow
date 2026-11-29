//! A private memory must be invisible to anyone it is not shared with — not just absent from
//! results, but undetectable through every API: search, recall neighbours, areas, read by id,
//! provenance, counts and conflict messages.

use marrow_memdocs::{Frontmatter, Memory, MemoryKind, Provenance, Scope};
use marrow_store::identity::Identity;
use marrow_store::{GrantTarget, HashEmbedder, Query, Store, Viewer};

const SECRET: &str = "ZEBRAFISH payroll rotation runs nightly from the vault host";

fn mem(kind: MemoryKind, topic: &str, area: &str, tags: &[&str], body: &str) -> Memory {
    Memory {
        frontmatter: Frontmatter {
            kind,
            topic: Some(topic.into()),
            area: Some(area.into()),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            scope: Scope {
                project_id: "p".into(),
            },
            provenance: Provenance {
                written_by: "test".into(),
                ..Provenance::default()
            },
            refs: marrow_memdocs::wiki_refs(body),
            ..Frontmatter::default()
        },
        body: body.into(),
    }
}

/// A store holding alice's private decision plus a team memory linked to it every way recall can
/// follow: same tag, a `[[topic]]` link, and near-identical wording for the vector lane.
fn setup() -> (tempfile::TempDir, Store, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::init(dir.path()).unwrap();
    store.set_identity(Identity::load_or_create_in(&dir.path().join("home")).unwrap());
    store.set_embedder(Box::new(HashEmbedder::new(64)));
    store.set_viewer(Some(Viewer::member("alice")), "test");
    let secret = store
        .write(&mut mem(
            MemoryKind::Decision,
            "vault",
            "secrets",
            &["ops"],
            SECRET,
        ))
        .unwrap();
    let mut public = mem(
        MemoryKind::Fact,
        "deploys",
        "infra",
        &["ops"],
        "Deploys run on Fridays; see [[vault]] for the payroll rotation host.",
    );
    let public_id = store.write(&mut public).unwrap();
    store.approve_share(&public_id, false).unwrap();
    (dir, store, secret, public_id)
}

fn as_bob(store: &Store) {
    store.set_viewer(Some(Viewer::member("bob")), "test");
}

#[test]
fn new_writes_are_private_owned_and_signed() {
    let (_d, store, secret, _) = setup();
    let m = store.read(&secret).unwrap().unwrap();
    assert_eq!(m.frontmatter.owner.as_deref(), Some("alice"));
    assert_eq!(
        m.frontmatter.visibility,
        Some(marrow_memdocs::Visibility::Private)
    );
    assert!(marrow_store::signature_ok(&m));
    assert!(!marrow_store::unverified(&m));
}

#[test]
fn a_non_owner_cannot_learn_a_private_memory_exists() {
    let (_d, store, secret, public_id) = setup();
    as_bob(&store);
    let leaks = |text: &str| text.contains(&secret) || text.contains("ZEBRAFISH");

    for weight in [0.0, 0.5, 1.0] {
        let q = Query {
            hybrid_weight: Some(weight),
            ..Query::for_project("p")
        };
        let hits = store
            .search("ZEBRAFISH payroll vault rotation", &q)
            .unwrap();
        assert!(
            hits.iter().all(|m| m.frontmatter.id != secret),
            "search w={weight}"
        );
        let r = store
            .recall_connected("deploys fridays payroll vault", &q, "bob", 10)
            .unwrap();
        assert!(r.seeds.iter().any(|m| m.frontmatter.id == public_id));
        for n in &r.neighbors {
            assert_ne!(n.memory.frontmatter.id, secret, "neighbour via {:?}", n.via);
            assert!(!leaks(&n.memory.body));
        }
    }
    assert!(store.read(&secret).unwrap().is_none(), "read by id");
    assert!(store.provenance(&secret).unwrap().is_none(), "provenance");
    assert!(store.list().unwrap().iter().all(|r| r.id != secret));
    assert!(store
        .query(&Query::default())
        .unwrap()
        .iter()
        .all(|m| m.frontmatter.id != secret));
    assert!(store.vectors().unwrap().iter().all(|(id, _)| id != &secret));
    assert!(store
        .related(10, 0.0)
        .unwrap()
        .iter()
        .all(|(a, b, _)| a != &secret && b != &secret));
    let areas = store.areas().unwrap();
    assert!(areas.iter().all(|(a, _)| a != "secrets"), "{areas:?}");
    assert_eq!(areas.iter().map(|(_, n)| n).sum::<usize>(), 1, "{areas:?}");
    assert!(store.revision().unwrap().starts_with("1:"));
    assert!(store.reads(50).unwrap().is_empty(), "bob owns nothing read");

    // Same topic and the same words: no conflict, no dedup onto alice's id, no mention of it.
    let mut dup = mem(MemoryKind::Decision, "vault", "secrets", &[], SECRET);
    let bob_id = store.write(&mut dup).unwrap();
    assert_ne!(bob_id, secret);
    let err = store
        .supersede(
            &secret,
            &mut mem(MemoryKind::Decision, "vault", "", &[], "x"),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("not found"), "{err}");
    assert!(store.nominate(&secret, "", "bob").is_err());
    assert!(store
        .grant("bob", &GrantTarget::Id(secret.clone()), None)
        .is_err());

    // The store owner still sees everything — including the secret as a linked neighbour, which
    // proves the links above were real paths a post-filter would have leaked through.
    store.set_viewer(None, "test");
    assert!(store.read(&secret).unwrap().is_some());
    let r = store
        .recall_connected("deploys fridays", &Query::for_project("p"), "owner", 10)
        .unwrap();
    assert!(
        r.neighbors
            .iter()
            .any(|n| n.memory.frontmatter.id == secret),
        "{:?}",
        r.neighbors
            .iter()
            .map(|n| &n.memory.frontmatter.id)
            .collect::<Vec<_>>()
    );
}

#[test]
fn grants_apply_until_they_expire_or_are_revoked() {
    let (_d, store, secret, _) = setup();
    let visible_to_bob = |store: &Store| {
        as_bob(store);
        let seen = store.read(&secret).unwrap().is_some();
        store.set_viewer(Some(Viewer::member("alice")), "test");
        seen
    };
    store
        .grant("bob", &GrantTarget::Id(secret.clone()), None)
        .unwrap();
    assert!(visible_to_bob(&store));
    assert!(store
        .revoke("bob", &GrantTarget::Id(secret.clone()))
        .unwrap());
    assert!(!visible_to_bob(&store));

    store
        .grant(
            "bob",
            &GrantTarget::Area("Secrets".into()),
            Some("2000-01-01T00:00:00Z".into()),
        )
        .unwrap();
    assert!(!visible_to_bob(&store), "an expired grant must not apply");
    store
        .grant("bob", &GrantTarget::Topic("VAULT".into()), None)
        .unwrap();
    assert!(visible_to_bob(&store));
    // The vector lane honours grants too.
    as_bob(&store);
    let q = Query {
        hybrid_weight: Some(1.0),
        ..Query::for_project("p")
    };
    let hits = store.search(SECRET, &q).unwrap();
    assert!(hits.iter().any(|m| m.frontmatter.id == secret));
    store.set_viewer(Some(Viewer::member("alice")), "test");
    assert!(store
        .revoke("bob", &GrantTarget::Topic("vault".into()))
        .unwrap());
    assert!(!visible_to_bob(&store));
}

#[test]
fn promotion_is_owner_approved_and_blocks_secrets() {
    let (_d, store, _secret, _) = setup();
    let id = store
        .write(&mut mem(
            MemoryKind::Fact,
            "ci token",
            "infra",
            &[],
            "CI uses ghp_abcdefghijklmnopqrstuvwxyz0123456789 to push tags.",
        ))
        .unwrap();
    store
        .nominate(&id, "useful for everyone", "claude")
        .unwrap();
    let queue = store.share_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert!(queue[0].findings.iter().any(|f| f.kind == "github_token"));

    as_bob(&store);
    assert!(
        store.share_queue().unwrap().is_empty(),
        "not bob's to decide"
    );
    assert!(store.approve_share(&id, true).is_err());

    store.set_viewer(Some(Viewer::member("alice")), "test");
    let err = store.approve_share(&id, false).unwrap_err().to_string();
    assert!(err.contains("github_token"), "{err}");
    store.approve_share(&id, true).unwrap();
    assert!(store.share_queue().unwrap().is_empty());
    as_bob(&store);
    assert!(store.read(&id).unwrap().is_some());
}

#[test]
fn cross_person_reads_are_audited_for_the_owner() {
    let (_d, store, _secret, public_id) = setup();
    as_bob(&store);
    store.set_viewer(Some(Viewer::member("bob")), "mem_read");
    store.read(&public_id).unwrap().unwrap();
    store.set_viewer(Some(Viewer::member("alice")), "test");
    store.read(&public_id).unwrap().unwrap(); // the owner's own read is not recorded
    let reads = store.reads(10).unwrap();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0].viewer, "bob");
    assert_eq!(reads[0].memory_id, public_id);
    assert_eq!(reads[0].via, "mem_read");
    as_bob(&store);
    assert!(
        store.reads(10).unwrap().is_empty(),
        "bob cannot see alice's audit"
    );
}

#[test]
fn tampered_memories_read_as_unverified() {
    let (_d, store, _secret, public_id) = setup();
    as_bob(&store);
    let mut m = store.read(&public_id).unwrap().unwrap();
    assert!(!marrow_store::unverified(&m));
    m.body.push_str(" (edited)");
    assert!(marrow_store::unverified(&m));
}
