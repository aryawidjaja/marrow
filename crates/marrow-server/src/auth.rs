//! Who is calling: per-user tokens from `<data_dir>/tokens.toml`, plus the legacy `MARROW_TOKEN`
//! as an admin token. Only SHA-256 hashes are stored; the file is re-read on every request, so a
//! revocation takes effect immediately without a restart.
//!
//! ```toml
//! [[tokens]]
//! name = "alice"
//! sha256 = "<hex sha256 of the token>"
//! spaces = ["team"]        # "*" = every space
//! revoked = false
//! ```

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The authenticated caller of one request.
#[derive(Debug, Clone, PartialEq)]
pub struct Principal {
    pub name: String,
    /// Admin (the `MARROW_TOKEN`, or an open loopback server): every space, and keeps the client's
    /// own `by`. A user token is pinned to its name and its spaces.
    pub admin: bool,
    spaces: Vec<String>,
}

impl Principal {
    fn admin(name: &str) -> Self {
        Principal {
            name: name.into(),
            admin: true,
            spaces: vec![],
        }
    }

    pub fn may_use(&self, space: &str) -> bool {
        self.admin || self.spaces.iter().any(|s| s == "*" || s == space)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenEntry {
    pub name: String,
    pub sha256: String,
    #[serde(default)]
    pub spaces: Vec<String>,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct TokensFile {
    #[serde(default)]
    tokens: Vec<TokenEntry>,
}

pub fn tokens_path(data_dir: &Path) -> PathBuf {
    data_dir.join("tokens.toml")
}

/// `None` when there is no tokens file; an unreadable or malformed file is an error, so a typo
/// fails closed instead of opening the server.
fn load(data_dir: &Path) -> Result<Option<Vec<TokenEntry>>, String> {
    let path = tokens_path(data_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str::<TokensFile>(&text)
            .map(|f| Some(f.tokens))
            .map_err(|e| format!("{} is malformed: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Why a request was refused: `(http status, message)`.
pub type Refusal = (u16, String);

/// Resolve the caller from the `Authorization` header. With no admin token and no tokens file the
/// server is open (main binds it to loopback only).
pub fn authenticate(
    data_dir: &Path,
    admin_token: Option<&str>,
    header: Option<&str>,
) -> Result<Principal, Refusal> {
    let tokens = load(data_dir).map_err(|e| (500, e))?;
    if admin_token.is_none() && tokens.is_none() {
        return Ok(Principal::admin("anonymous"));
    }
    let unauthorized = || (401, "unauthorized".to_string());
    let got = header
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(unauthorized)?;
    if admin_token.is_some_and(|a| ct_eq(got.as_bytes(), a.as_bytes())) {
        return Ok(Principal::admin("admin"));
    }
    let digest = sha256_hex(got);
    // Compare against every entry (no early exit) so timing doesn't reveal which one matched.
    let mut found = None;
    for t in tokens.iter().flatten() {
        let hit = ct_eq(digest.as_bytes(), t.sha256.to_ascii_lowercase().as_bytes());
        if hit && !t.revoked && found.is_none() {
            found = Some(t);
        }
    }
    found
        .map(|t| Principal {
            name: t.name.clone(),
            admin: false,
            spaces: t.spaces.clone(),
        })
        .ok_or_else(unauthorized)
}

/// Constant-time equality so token checks don't leak the secret through response timing.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn sha256_hex(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Issue a new token for `name` (replacing any previous one of that name) and return it. The
/// plaintext is shown once; only its hash is stored.
pub fn add_token(data_dir: &Path, name: &str, spaces: &[String]) -> Result<String, String> {
    if !crate::valid_name(name) {
        return Err("token name must be a plain slug (letters, digits, - _ .)".into());
    }
    if spaces.is_empty() {
        return Err("pass --spaces a,b (or '*' for every space)".into());
    }
    if let Some(bad) = spaces.iter().find(|s| *s != "*" && !crate::valid_name(s)) {
        return Err(format!("invalid space name: {bad}"));
    }
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| format!("no system randomness: {e}"))?;
    let token = format!("mrw_{}", hex::encode(raw));
    let mut tokens = load(data_dir)?.unwrap_or_default();
    tokens.retain(|t| t.name != name);
    tokens.push(TokenEntry {
        name: name.into(),
        sha256: sha256_hex(&token),
        spaces: spaces.to_vec(),
        revoked: false,
    });
    save(data_dir, tokens)?;
    Ok(token)
}

/// Revoke `name`'s token. Returns whether such a token existed.
pub fn revoke_token(data_dir: &Path, name: &str) -> Result<bool, String> {
    let mut tokens = load(data_dir)?.unwrap_or_default();
    let mut found = false;
    for t in tokens.iter_mut().filter(|t| t.name == name) {
        t.revoked = true;
        found = true;
    }
    if found {
        save(data_dir, tokens)?;
    }
    Ok(found)
}

pub fn list_tokens(data_dir: &Path) -> Result<Vec<TokenEntry>, String> {
    Ok(load(data_dir)?.unwrap_or_default())
}

// ponytail: no lock around the CLI's read-modify-write; token edits are a rare operator action.
fn save(data_dir: &Path, tokens: Vec<TokenEntry>) -> Result<(), String> {
    use std::io::Write;
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let text = toml::to_string_pretty(&TokensFile { tokens }).map_err(|e| e.to_string())?;
    let path = tokens_path(data_dir);
    let tmp = path.with_extension("toml.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
    f.write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_authenticate_scope_and_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // Open only when there is neither an admin token nor a tokens file.
        assert!(authenticate(d, None, None).unwrap().admin);

        let alice = add_token(d, "alice", &["team".into()]).unwrap();
        assert!(!std::fs::read_to_string(tokens_path(d))
            .unwrap()
            .contains(&alice));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(tokens_path(d))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(authenticate(d, None, None).unwrap_err().0, 401);
        let p = authenticate(d, None, Some(&format!("Bearer {alice}"))).unwrap();
        assert_eq!(p.name, "alice");
        assert!(!p.admin && p.may_use("team") && !p.may_use("other"));
        assert_eq!(
            authenticate(d, None, Some("Bearer mrw_wrong"))
                .unwrap_err()
                .0,
            401
        );

        // The legacy admin token still works alongside the file.
        assert!(
            authenticate(d, Some("root"), Some("Bearer root"))
                .unwrap()
                .admin
        );

        assert!(revoke_token(d, "alice").unwrap());
        assert_eq!(
            authenticate(d, None, Some(&format!("Bearer {alice}")))
                .unwrap_err()
                .0,
            401
        );
        assert!(!revoke_token(d, "nobody").unwrap());
    }

    #[test]
    fn malformed_tokens_file_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(tokens_path(dir.path()), "not = [valid").unwrap();
        assert_eq!(authenticate(dir.path(), None, None).unwrap_err().0, 500);
    }

    #[test]
    fn add_token_validates_input() {
        let dir = tempfile::tempdir().unwrap();
        assert!(add_token(dir.path(), "../x", &["*".into()]).is_err());
        assert!(add_token(dir.path(), "bob", &[]).is_err());
        assert!(add_token(dir.path(), "bob", &["../up".into()]).is_err());
        assert!(add_token(dir.path(), "bob", &["*".into()]).is_ok());
    }
}
