//! The Marrow hub: an opt-in overlay that federates the per-project brains on one machine into a
//! single second brain — cross-project recall, cross-session awareness, and a shared `core` store
//! (memory about the user) that every project can see.
//!
//! Projects stay sovereign: their markdown + index remain the source of truth and nothing is
//! copied or migrated. The hub only keeps a registry of project roots and its own core store, and
//! unions their results at read time. A project participates only once it is registered, so the
//! per-project privacy default is preserved — cross-project sharing is a deliberate opt-in.

use std::fs;
use std::path::{Path, PathBuf};

use marrow_episodic::Event;
use marrow_memdocs::Memory;
use serde::{Deserialize, Serialize};

use crate::query::Query;
use crate::store::{Error, Store};

/// A project registered with the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub root: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    projects: Vec<Project>,
}

/// A memory found in the hive, tagged with the project it came from.
pub struct HubHit {
    pub project: String,
    pub memory: Memory,
}

/// An activity event tagged with the project it happened in.
pub struct HubEvent {
    pub project: String,
    pub event: Event,
}

/// The federation layer over the machine's registered project brains plus a shared core store.
pub struct Hub {
    home: PathBuf,
    registry: Registry,
}

impl Hub {
    /// The hub home: `$MARROW_HUB`, else `~/.marrow/hub`.
    pub fn home() -> PathBuf {
        if let Some(h) = std::env::var_os("MARROW_HUB") {
            return PathBuf::from(h);
        }
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".marrow")
            .join("hub")
    }

    /// Whether a hive with at least one live project exists — checked without creating anything on
    /// disk, so merely listing MCP tools never materializes a hub for users who don't use one.
    pub fn active() -> bool {
        std::fs::read_to_string(Self::home().join("registry.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Registry>(&s).ok())
            .map(|r| r.projects.iter().any(|p| p.root.join(".marrow").is_dir()))
            .unwrap_or(false)
    }

    /// Open (creating if needed) the hub at its home directory.
    pub fn open() -> Result<Hub, Error> {
        let home = Self::home();
        fs::create_dir_all(&home).map_err(|e| Error::Io(e.to_string()))?;
        let registry = read_registry(&home);
        Ok(Hub { home, registry })
    }

    /// Apply one change to the registry under an exclusive lock, re-reading it first, then replace
    /// the file atomically: two processes registering at once can't drop each other's entries,
    /// and a crash mid-write can't leave a torn registry.
    fn update<T>(&mut self, change: impl FnOnce(&mut Registry) -> T) -> Result<T, Error> {
        use std::io::Write;
        let io = |e: std::io::Error| Error::Io(e.to_string());
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.home.join("registry.lock"))
            .map_err(io)?;
        lock.lock().map_err(io)?;
        self.registry = read_registry(&self.home);
        let out = change(&mut self.registry);
        let json =
            serde_json::to_string_pretty(&self.registry).map_err(|e| Error::Io(e.to_string()))?;
        let tmp = self.home.join("registry.json.tmp");
        let mut f = fs::File::create(&tmp).map_err(io)?;
        f.write_all(json.as_bytes()).map_err(io)?;
        f.sync_all().map_err(io)?;
        fs::rename(&tmp, self.home.join("registry.json")).map_err(io)?;
        Ok(out)
    }

    /// The shared core store, where memory about the user (or any cross-project fact) lives. It is
    /// created on first use and is always included in federated reads.
    pub fn core(&self) -> Result<Store, Error> {
        let root = self.home.join("core");
        if !root.join(".marrow").is_dir() {
            Store::init(&root)?;
        }
        Store::open(&root)
    }

    /// Register a project so it joins the hive. Idempotent: re-registering a path updates its name.
    /// The name defaults to the directory basename.
    pub fn register(&mut self, root: &Path, name: Option<&str>) -> Result<Project, Error> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let name = name
            .map(str::to_string)
            .or_else(|| {
                root.file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "project".into());
        let project = Project {
            name,
            root: root.clone(),
        };
        let entry = project.clone();
        self.update(|r| {
            r.projects.retain(|p| p.root != root);
            r.projects.push(entry);
        })?;
        Ok(project)
    }

    /// Drop a project from the hive by name or root path. Returns whether anything was removed.
    pub fn forget(&mut self, key: &str) -> Result<bool, Error> {
        let key_path = Path::new(key).canonicalize().ok();
        self.update(|r| {
            let before = r.projects.len();
            r.projects
                .retain(|p| p.name != key && Some(&p.root) != key_path.as_ref());
            r.projects.len() != before
        })
    }

    /// Registered projects whose store still exists on disk (dead roots are skipped, not pruned —
    /// a project on an unmounted drive should return once it is back).
    pub fn projects(&self) -> Vec<Project> {
        self.registry
            .projects
            .iter()
            .filter(|p| p.root.join(".marrow").is_dir())
            .cloned()
            .collect()
    }

    /// Open every live project store plus core, tagged by project name. Core is first so shared
    /// user memory always leads.
    fn stores(&self) -> Vec<(String, Store)> {
        let mut out = Vec::new();
        if let Ok(core) = self.core() {
            out.push(("core".to_string(), core));
        }
        for p in self.projects() {
            if let Ok(s) = Store::open(&p.root) {
                out.push((p.name.clone(), s));
            }
        }
        out
    }

    /// Cross-project recall: union goal-relevant memories from every registered brain, tagged by
    /// project. Uses `search` (not `recall`) so a read-only hive query never writes a retrieval
    /// event into another project's ledger. Results are interleaved round-robin so no single
    /// project can starve the rest, then capped at `limit`.
    pub fn recall(&self, text: &str, per_project: usize, limit: usize) -> Vec<HubHit> {
        let query = Query {
            status: Some(marrow_memdocs::Status::Active),
            exclude_expired: true,
            limit: Some(per_project),
            // Preserve exact keyword/topic evidence while still using semantic meaning.
            hybrid_weight: None,
            ..Query::default()
        };
        let mut lanes: Vec<_> = self
            .stores()
            .into_iter()
            .map(|(project, store)| {
                let found = store.search(text, &query).unwrap_or_default();
                found
                    .into_iter()
                    .map(move |memory| HubHit {
                        project: project.clone(),
                        memory,
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
            })
            .collect();

        let mut hits = Vec::new();
        loop {
            let mut drained_any = false;
            for lane in &mut lanes {
                if let Some(hit) = lane.next() {
                    hits.push(hit);
                    drained_any = true;
                    if hits.len() >= limit {
                        return hits;
                    }
                }
            }
            if !drained_any {
                break;
            }
        }
        hits
    }

    /// Cross-project awareness: the most recent activity across every registered brain, newest
    /// first — what agents in *other* projects are doing right now.
    pub fn activity(&self, limit: usize) -> Vec<HubEvent> {
        let mut events = Vec::new();
        for (project, store) in self.stores() {
            if let Ok(evts) = store.activity(limit) {
                for event in evts {
                    events.push(HubEvent {
                        project: project.clone(),
                        event,
                    });
                }
            }
        }
        events.sort_by(|a, b| b.event.ts.cmp(&a.event.ts));
        events.truncate(limit);
        events
    }
}

fn read_registry(home: &Path) -> Registry {
    fs::read_to_string(home.join("registry.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use marrow_memdocs::{Frontmatter, MemoryKind, Provenance, Scope, Status};

    fn fact(topic: &str, body: &str) -> Memory {
        Memory {
            frontmatter: Frontmatter {
                id: String::new(),
                kind: MemoryKind::Fact,
                status: Status::Active,
                topic: Some(topic.into()),
                area: None,
                scope: Scope {
                    project_id: String::new(),
                },
                refs: vec![],
                code_anchors: vec![],
                confidence: 1.0,
                decay: None,
                provenance: Provenance {
                    written_by: "test".into(),
                    model: None,
                    session_id: None,
                    sources: vec![],
                },
                supersedes: vec![],
                tags: vec![],
                created_at: String::new(),
                updated_at: String::new(),
                hmac: None,
                ..Default::default()
            },
            body: body.into(),
        }
    }

    fn isolated_hub() -> (Hub, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("MARROW_HUB", dir.path().join("hub"));
        (Hub::open().unwrap(), dir)
    }

    #[test]
    fn federates_recall_and_activity_across_projects() {
        // Serialize the env-var mutation these tests share.
        let _guard = TEST_LOCK.lock().unwrap();
        let (mut hub, dir) = isolated_hub();

        let proj_a = dir.path().join("a");
        let proj_b = dir.path().join("b");
        let a = Store::init(&proj_a).unwrap();
        let b = Store::init(&proj_b).unwrap();
        a.write(&mut fact("auth", "Project A uses JWT rotation for auth."))
            .unwrap();
        b.write(&mut fact(
            "billing",
            "Project B charges via Stripe with JWT-signed webhooks.",
        ))
        .unwrap();

        hub.register(&proj_a, Some("alpha")).unwrap();
        hub.register(&proj_b, Some("beta")).unwrap();

        let hits = hub.recall("JWT", 5, 10);
        let projects: Vec<&str> = hits.iter().map(|h| h.project.as_str()).collect();
        assert!(projects.contains(&"alpha"), "got {projects:?}");
        assert!(projects.contains(&"beta"), "got {projects:?}");

        let act = hub.activity(20);
        assert!(act.iter().any(|e| e.project == "alpha"));
        assert!(act.iter().any(|e| e.project == "beta"));
        std::env::remove_var("MARROW_HUB");
    }

    #[test]
    fn recall_is_read_only_and_fair_across_projects() {
        let _guard = TEST_LOCK.lock().unwrap();
        let (mut hub, dir) = isolated_hub();
        let (pa, pb) = (dir.path().join("a"), dir.path().join("b"));
        let a = Store::init(&pa).unwrap();
        let b = Store::init(&pb).unwrap();
        // Project A has many matches; B has one. Round-robin must still surface B.
        for i in 0..6 {
            a.write(&mut fact(
                &format!("t{i}"),
                &format!("auth token detail {i}"),
            ))
            .unwrap();
        }
        b.write(&mut fact("auth", "auth is handled by the gateway"))
            .unwrap();
        hub.register(&pa, Some("alpha")).unwrap();
        hub.register(&pb, Some("beta")).unwrap();

        let before = b.history().unwrap().len();
        let hits = hub.recall("auth", 5, 4);
        assert!(
            hits.iter().any(|h| h.project == "beta"),
            "round-robin should not let alpha starve beta"
        );
        // A read-only hive query must not append a retrieval event to a project's ledger.
        assert_eq!(
            b.history().unwrap().len(),
            before,
            "recall wrote to a project ledger"
        );
        std::env::remove_var("MARROW_HUB");
    }

    #[test]
    fn register_is_idempotent_and_forget_removes() {
        let _guard = TEST_LOCK.lock().unwrap();
        let (mut hub, dir) = isolated_hub();
        let proj = dir.path().join("p");
        Store::init(&proj).unwrap();
        hub.register(&proj, Some("p1")).unwrap();
        hub.register(&proj, Some("p1")).unwrap();
        assert_eq!(hub.projects().len(), 1);
        assert!(hub.forget("p1").unwrap());
        assert_eq!(hub.projects().len(), 0);
        std::env::remove_var("MARROW_HUB");
    }

    #[test]
    fn concurrent_registrations_are_all_kept() {
        let _guard = TEST_LOCK.lock().unwrap();
        let (_hub, dir) = isolated_hub();
        let roots: Vec<PathBuf> = (0..8)
            .map(|i| {
                let root = dir.path().join(format!("p{i}"));
                Store::init(&root).unwrap();
                root
            })
            .collect();
        let threads: Vec<_> = roots
            .into_iter()
            .map(|root| {
                // Each thread holds its own soon-stale snapshot, as separate processes do.
                let mut hub = Hub::open().unwrap();
                std::thread::spawn(move || hub.register(&root, None).unwrap())
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(Hub::open().unwrap().projects().len(), 8);
        std::env::remove_var("MARROW_HUB");
    }

    use std::sync::Mutex;
    static TEST_LOCK: Mutex<()> = Mutex::new(());
}
