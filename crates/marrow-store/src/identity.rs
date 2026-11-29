//! Per-user, per-device Ed25519 identity.
//!
//! Each install owns one keypair under `$MARROW_HOME/keys/` (`MARROW_HOME` defaults to
//! `~/.marrow`). A memory is signed over the same format-independent canonical bytes the HMAC in
//! [`crate::integrity`] covers, so authorship is attributable to one principal instead of to
//! whoever holds a shared key. The private key never leaves this module.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use marrow_memdocs::Memory;

use crate::integrity::canonical_bytes;

/// `$MARROW_HOME`, else `~/.marrow`.
pub fn marrow_home() -> PathBuf {
    if let Some(h) = std::env::var_os("MARROW_HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".marrow")
}

/// The principal id for a hex public key: `ed25519:<first 16 hex chars>`.
pub fn principal_of(public_key_hex: &str) -> String {
    let prefix: String = public_key_hex.chars().take(16).collect();
    format!("ed25519:{}", prefix.to_ascii_lowercase())
}

/// Verify a hex Ed25519 `signature` over `memory`'s canonical bytes against a hex public key.
/// False on any mismatch or malformed input.
pub fn verify_memory(memory: &Memory, signature_hex: &str, public_key_hex: &str) -> bool {
    verify_bytes(&canonical_bytes(memory), signature_hex, public_key_hex)
}

/// Verify a hex Ed25519 signature over arbitrary bytes against a hex public key. False on any
/// mismatch or malformed input.
pub fn verify_bytes(msg: &[u8], signature_hex: &str, public_key_hex: &str) -> bool {
    let (Ok(sig), Ok(key)) = (hex::decode(signature_hex), hex::decode(public_key_hex)) else {
        return false;
    };
    let (Ok(sig), Ok(key)) = (
        Signature::from_slice(&sig),
        <[u8; 32]>::try_from(key.as_slice()),
    ) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(&key) else {
        return false;
    };
    // Strict: rejects weak keys and non-canonical signatures, so one message has one valid signature.
    key.verify_strict(msg, &sig).is_ok()
}

/// This device's signing identity. Deliberately not `Debug`/`Clone`/`Serialize`.
pub struct Identity {
    key: SigningKey,
}

impl Identity {
    /// Load the identity under [`marrow_home`], creating the keypair on first use.
    pub fn load_or_create() -> io::Result<Identity> {
        Self::load_or_create_in(&marrow_home())
    }

    /// As [`Identity::load_or_create`], under an explicit home directory.
    pub fn load_or_create_in(home: &Path) -> io::Result<Identity> {
        let dir = home.join("keys");
        private_dir(&dir)?;
        let path = dir.join("ed25519.key");
        if !path.exists() {
            create_key(&dir, &path)?;
        }
        load_key(&path).map(|key| Identity { key })
    }

    /// The public key, hex-encoded (64 chars). Safe to share.
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.key.verifying_key().as_bytes())
    }

    /// `ed25519:<first 16 hex chars of the public key>`.
    pub fn principal(&self) -> String {
        principal_of(&self.public_key_hex())
    }

    /// Hex Ed25519 signature over the memory's canonical bytes.
    pub fn sign_memory(&self, memory: &Memory) -> String {
        self.sign_bytes(&canonical_bytes(memory))
    }

    /// Hex Ed25519 signature over arbitrary bytes (the caller owns the canonical encoding).
    pub fn sign_bytes(&self, msg: &[u8]) -> String {
        hex::encode(self.key.sign(msg).to_bytes())
    }
}

/// Create `dir` (and parents) owner-only, and tighten it if it already exists looser.
fn private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)
}

/// Generate a key and publish it at `path` without ever exposing a partial or clobbered file:
/// the seed is written and synced to an owner-only temp file, then hard-linked into place. The
/// link fails if `path` exists, so when two processes race the loser simply adopts the winner's key.
fn create_key(dir: &Path, path: &Path) -> io::Result<()> {
    // 32 bytes of seed, then 8 for a temp name no other thread or process will pick.
    let mut random = [0u8; 40];
    getrandom::getrandom(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
    let (seed, nonce) = random.split_at(32);

    let tmp = dir.join(format!(".ed25519.key.{}.tmp", hex::encode(nonce)));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts.open(&tmp).and_then(|mut f| {
        f.write_all(format!("{}\n", hex::encode(seed)).as_bytes())?;
        f.sync_all()
    });
    let linked = written.and_then(|()| match fs::hard_link(&tmp, path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    });
    let _ = fs::remove_file(&tmp);
    linked?;
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn load_key(path: &Path) -> io::Result<SigningKey> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    // Never echo the file's contents in an error: it is the private key.
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed identity key file");
    let seed = hex::decode(fs::read_to_string(path)?.trim()).map_err(|_| bad())?;
    let seed = <[u8; 32]>::try_from(seed.as_slice()).map_err(|_| bad())?;
    Ok(SigningKey::from_bytes(&seed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use marrow_memdocs::{Frontmatter, MemoryKind, Provenance, Scope, Status};

    fn mem() -> Memory {
        Memory {
            frontmatter: Frontmatter {
                id: "01".into(),
                kind: MemoryKind::Fact,
                status: Status::Active,
                topic: Some("auth".into()),
                area: None,
                scope: Scope {
                    project_id: "demo".into(),
                },
                refs: vec![],
                code_anchors: vec![],
                confidence: 1.0,
                decay: None,
                provenance: Provenance {
                    written_by: "a".into(),
                    model: None,
                    session_id: None,
                    sources: vec![],
                },
                supersedes: vec![],
                tags: vec![],
                created_at: "2026-06-06T00:00:00Z".into(),
                updated_at: "2026-06-06T00:00:00Z".into(),
                hmac: None,
                ..Default::default()
            },
            body: "hello".into(),
        }
    }

    #[test]
    fn key_is_created_once_and_reloaded() {
        let home = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create_in(home.path()).unwrap();
        let b = Identity::load_or_create_in(home.path()).unwrap();
        assert_eq!(a.public_key_hex(), b.public_key_hex());
        assert_eq!(a.public_key_hex().len(), 64);
        assert_eq!(
            a.principal(),
            format!("ed25519:{}", &a.public_key_hex()[..16])
        );
        // No temp file left behind.
        let names: Vec<_> = fs::read_dir(home.path().join("keys"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["ed25519.key"]);
    }

    #[cfg(unix)]
    #[test]
    fn key_dir_and_file_are_owner_only_and_loose_modes_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        Identity::load_or_create_in(home.path()).unwrap();
        let dir = home.path().join("keys");
        let key = dir.join("ed25519.key");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&key), 0o600);

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        Identity::load_or_create_in(home.path()).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&key), 0o600);
    }

    #[test]
    fn racing_creators_converge_on_one_key() {
        let home = tempfile::tempdir().unwrap();
        let keys: Vec<String> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        Identity::load_or_create_in(home.path())
                            .unwrap()
                            .public_key_hex()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| k == &keys[0]), "{keys:?}");
    }

    #[test]
    fn sign_then_verify_and_reject_tamper_or_wrong_key() {
        let home = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create_in(home.path()).unwrap();
        let other = Identity::load_or_create_in(&home.path().join("other")).unwrap();
        let m = mem();
        let sig = id.sign_memory(&m);

        assert!(verify_memory(&m, &sig, &id.public_key_hex()));
        assert!(!verify_memory(&m, &sig, &other.public_key_hex()));

        let mut tampered = m.clone();
        tampered.frontmatter.provenance.written_by = "someone-else".into();
        assert!(!verify_memory(&tampered, &sig, &id.public_key_hex()));

        // Malformed inputs fail closed instead of panicking.
        assert!(!verify_memory(&m, "zz", &id.public_key_hex()));
        assert!(!verify_memory(&m, &sig, "abcd"));
        assert!(!verify_memory(&m, &sig[2..], &id.public_key_hex()));
    }

    #[test]
    fn sign_bytes_round_trips_and_fails_closed() {
        let home = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create_in(home.path()).unwrap();
        let sig = id.sign_bytes(b"envelope");
        assert!(verify_bytes(b"envelope", &sig, &id.public_key_hex()));
        assert!(!verify_bytes(b"envelopf", &sig, &id.public_key_hex()));
        assert!(!verify_bytes(b"envelope", "zz", &id.public_key_hex()));
        assert!(!verify_bytes(b"envelope", &sig, ""));
    }

    #[test]
    fn signature_survives_a_markdown_round_trip() {
        let home = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create_in(home.path()).unwrap();
        let m = mem();
        let sig = id.sign_memory(&m);
        let reparsed = marrow_memdocs::parse(&marrow_memdocs::to_markdown(&m)).unwrap();
        assert!(verify_memory(&reparsed, &sig, &id.public_key_hex()));
    }

    #[test]
    fn a_corrupt_key_file_is_an_error_not_a_silent_new_identity() {
        let home = tempfile::tempdir().unwrap();
        Identity::load_or_create_in(home.path()).unwrap();
        fs::write(home.path().join("keys/ed25519.key"), "not hex").unwrap();
        let err = Identity::load_or_create_in(home.path()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!err.to_string().contains("not hex"));
    }
}
