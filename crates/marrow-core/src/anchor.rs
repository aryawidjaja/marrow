//! Seed anchors and check them against the current repo (the S3 ∧ S4 hybrid).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use crate::fingerprint::normalize_ws;
use crate::parser::Lang;
use crate::relocation::{approx_line, source_files};
use crate::symbols::{analyze, leaf, resolve, Symbol};
use crate::types::{Anchor, Verdict};

/// Build an anchor for `symbol` in `repo_root/file_path` from the current source.
///
/// Returns `None` if the file's language isn't supported, it can't be read or parsed, or
/// the symbol isn't found.
pub fn seed_anchor(repo_root: &Path, file_path: &str, symbol: &str) -> Option<Anchor> {
    let lang = Lang::from_path(file_path)?;
    let source = fs::read_to_string(repo_root.join(file_path)).ok()?;
    let symbols = analyze(lang, &source);
    let found = resolve(&symbols, symbol)?;
    let snippet = source[found.start..found.end].to_string();
    let norm = normalize_ws(&snippet);
    Some(Anchor {
        file_path: file_path.to_string(),
        symbol: symbol.to_string(),
        snippet,
        fingerprint: found.fingerprint.clone(),
        norm,
    })
}

/// Pull out `file.ext::symbol` (or `file.ext:symbol`) references written in a memory body, so a
/// memory that plainly names the code it is about can be anchored to it automatically. Returns
/// `(file, symbol)` pairs in order of appearance, de-duplicated.
///
/// Deliberately conservative: it requires the JOINED form (path with an extension, then `::`/`:`,
/// then a symbol) — a bare filename or a bare symbol never matches, so only a deliberate "this is
/// about X" reference is picked up. Whether a pair is REAL is settled downstream by [`seed_anchor`],
/// which returns `None` unless the file exists and the symbol resolves; a non-resolving pair is
/// simply dropped, so this never produces a false anchor.
pub fn extract_anchor_refs(body: &str) -> Vec<(String, String)> {
    fn is_path(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
    }
    fn is_sym(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '_' | ':')
    }
    // The last path segment must end in a short alphabetic extension, e.g. `.rs`, `.tsx`.
    fn has_ext(path: &str) -> bool {
        let seg = path.rsplit('/').next().unwrap_or(path);
        match seg.rfind('.') {
            Some(i) => {
                let ext = &seg[i + 1..];
                !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphabetic())
            }
            None => false,
        }
    }

    let chars: Vec<char> = body.chars().collect();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != ':' {
            i += 1;
            continue;
        }
        // Longest path run ending just before this colon.
        let mut l = i;
        while l > 0 && is_path(chars[l - 1]) {
            l -= 1;
        }
        // Separator is `::` or `:`.
        let sep_len = if i + 1 < chars.len() && chars[i + 1] == ':' {
            2
        } else {
            1
        };
        let sym_start = i + sep_len;
        let mut r = sym_start;
        while r < chars.len() && is_sym(chars[r]) {
            r += 1;
        }
        if l < i && sym_start < r {
            let path: String = chars[l..i].iter().collect();
            let symbol: String = chars[sym_start..r].iter().collect();
            let symbol = symbol.trim_matches(':').to_string();
            if has_ext(&path) && symbol.chars().any(|c| c.is_ascii_alphabetic()) {
                let pair = (path, symbol);
                if seen.insert(pair.clone()) {
                    out.push(pair);
                }
            }
        }
        i = r.max(i + 1);
    }
    out
}

/// Decide whether `anchor` has gone stale. One-shot form of [`Checker::check`]; to check
/// many anchors, share a [`Checker`] so files are parsed once.
pub fn check_anchor(repo_root: &Path, anchor: &Anchor) -> Verdict {
    Checker::new(repo_root).check(anchor)
}

/// One staleness run over a repo. Caches each file's parsed symbols and fingerprints,
/// keyed by (path, mtime, len), plus the source file listing; drop it when the run ends.
pub struct Checker {
    root: PathBuf,
    files: Option<Rc<[String]>>,
    cache: HashMap<String, (FileStamp, Rc<[Symbol]>)>,
    parses: usize,
}

type FileStamp = (Option<SystemTime>, u64);

impl Checker {
    pub fn new(repo_root: &Path) -> Self {
        Checker {
            root: repo_root.to_path_buf(),
            files: None,
            cache: HashMap::new(),
            parses: 0,
        }
    }

    /// Decide whether `anchor` has gone stale.
    ///
    /// Fresh if the symbol still has its fingerprint where it was seeded (S3); nothing
    /// else is read in that case. Otherwise the repo is searched for where it went: the
    /// snippet's text modulo whitespace (S4), or — when the symbol no longer resolves at
    /// its origin — a same-named symbol with the same fingerprint. A hit is reported via
    /// `relocated_to` / `relocated_symbol` and is not stale; stale means neither found it.
    pub fn check(&mut self, anchor: &Anchor) -> Verdict {
        let origin = self.symbols(&anchor.file_path);
        let here = origin
            .as_deref()
            .and_then(|syms| resolve(syms, &anchor.symbol));
        if here.is_some_and(|s| s.fingerprint == anchor.fingerprint) {
            return verdict(false, None);
        }
        // A symbol that still resolves but fingerprints differently was edited in place:
        // only its verbatim text elsewhere (S4) can vouch for it, never a look-alike.
        let gone = here.is_none();
        let name = leaf(&anchor.symbol);
        let lang = Lang::from_path(&anchor.file_path);

        // ponytail: every non-fresh anchor re-reads the candidate files for the text
        // search (parses are cached, text is not). Cache normalised text per run if a
        // repo with many stale anchors makes this slow.
        for rel in self.source_files().iter() {
            let related = match (lang, Lang::from_path(rel)) {
                (Some(a), Some(b)) => a.same_family(b),
                _ => true,
            };
            if !related {
                continue;
            }
            let Ok(text) = fs::read_to_string(self.root.join(rel)) else {
                continue;
            };
            let s4 = !anchor.norm.is_empty() && normalize_ws(&text).contains(&anchor.norm);
            if !s4 && !(gone && text.contains(name)) {
                continue;
            }
            let twin = self.symbols(rel).and_then(|syms| {
                syms.iter()
                    .find(|s| s.fingerprint == anchor.fingerprint && leaf(&s.name) == name)
                    .map(|s| (s.name.clone(), s.line))
            });
            let (symbol, line) = match twin {
                Some((symbol, line)) => (Some(symbol), line),
                None if s4 => (None, approx_line(&text, &anchor.snippet)),
                None => continue,
            };
            let moved =
                *rel != anchor.file_path || symbol.as_deref().is_some_and(|s| s != anchor.symbol);
            return verdict(false, moved.then(|| (format!("{rel}:{line}"), symbol)));
        }
        verdict(true, None)
    }

    /// Symbols of the repo-relative file `rel`, parsed at most once per (mtime, len).
    fn symbols(&mut self, rel: &str) -> Option<Rc<[Symbol]>> {
        let lang = Lang::from_path(rel)?;
        let path = self.root.join(rel);
        let meta = fs::metadata(&path).ok()?;
        let stamp = (meta.modified().ok(), meta.len());
        if let Some((cached, syms)) = self.cache.get(rel) {
            if *cached == stamp {
                return Some(syms.clone());
            }
        }
        let source = fs::read_to_string(&path).ok()?;
        let syms: Rc<[Symbol]> = analyze(lang, &source).into();
        self.parses += 1;
        self.cache.insert(rel.to_string(), (stamp, syms.clone()));
        Some(syms)
    }

    fn source_files(&mut self) -> Rc<[String]> {
        self.files
            .get_or_insert_with(|| source_files(&self.root).into())
            .clone()
    }
}

fn verdict(stale: bool, relocation: Option<(String, Option<String>)>) -> Verdict {
    let (relocated_to, relocated_symbol) = match relocation {
        Some((to, symbol)) => (Some(to), symbol),
        None => (None, None),
    };
    Verdict {
        stale,
        relocated_to,
        relocated_symbol,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, src) in files {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, src).unwrap();
        }
        dir
    }

    #[test]
    fn seed_then_unchanged_is_not_stale() {
        let dir = repo(&[("a.rs", "fn f(x: i32) -> i32 { x + 1 }\n")]);
        let anchor = seed_anchor(dir.path(), "a.rs", "f").expect("seed");
        let v = check_anchor(dir.path(), &anchor);
        assert!(!v.stale);
        assert!(v.relocated_to.is_none());
    }

    #[test]
    fn seed_missing_symbol_is_none() {
        let dir = repo(&[("a.rs", "fn f() {}\n")]);
        assert!(seed_anchor(dir.path(), "a.rs", "nope").is_none());
    }

    #[test]
    fn seed_captures_snippet_and_fingerprint() {
        let dir = repo(&[("a.rs", "fn f(x: i32) -> i32 { x + 1 }\n")]);
        let anchor = seed_anchor(dir.path(), "a.rs", "f").unwrap();
        assert!(anchor.snippet.starts_with("fn f"));
        assert!(!anchor.fingerprint.is_empty());
        assert_eq!(anchor.norm, "fn f(x: i32) -> i32 { x + 1 }");
    }

    #[test]
    fn checker_parses_each_file_once_until_it_changes() {
        let dir = repo(&[("a.rs", "fn f() -> i32 { 1 }\nfn g() -> i32 { 2 }\n")]);
        let f = seed_anchor(dir.path(), "a.rs", "f").unwrap();
        let g = seed_anchor(dir.path(), "a.rs", "g").unwrap();
        let mut checker = Checker::new(dir.path());
        assert!(!checker.check(&f).stale);
        assert!(!checker.check(&g).stale);
        assert!(!checker.check(&f).stale);
        assert_eq!(checker.parses, 1, "same (mtime, len) must hit the cache");

        fs::write(dir.path().join("a.rs"), "fn f() -> i32 { 1 + 41 }\n").unwrap();
        assert!(checker.check(&f).stale, "changed file must be re-read");
        assert_eq!(checker.parses, 2);
        assert!(checker.check(&g).stale);
        assert_eq!(checker.parses, 2);
    }

    #[test]
    fn fresh_anchor_never_walks_the_repo() {
        let dir = repo(&[("a.rs", "fn f() -> i32 { 1 }\n")]);
        let f = seed_anchor(dir.path(), "a.rs", "f").unwrap();
        let mut checker = Checker::new(dir.path());
        assert!(!checker.check(&f).stale);
        assert!(checker.files.is_none(), "S4 must be skipped when S3 passes");
    }

    #[test]
    fn extracts_joined_file_symbol_refs() {
        // `::` and `:` forms, with and without a directory, inside backticks or prose.
        let refs = extract_anchor_refs(
            "The fix is in `crates/marrow-store/src/index.rs::search`; see also config.rs:build.",
        );
        assert!(refs.contains(&(
            "crates/marrow-store/src/index.rs".to_string(),
            "search".to_string()
        )));
        assert!(refs.contains(&("config.rs".to_string(), "build".to_string())));
    }

    #[test]
    fn ignores_bare_names_urls_and_line_numbers() {
        // bare file, bare symbol, a URL, and a file:line — none is a JOINED code ref.
        let refs = extract_anchor_refs(
            "See index.rs and the search function at https://example.com; note.txt:5 line ref.",
        );
        assert!(refs.is_empty(), "should extract nothing, got {refs:?}");
    }

    #[test]
    fn dedupes_repeated_refs() {
        let refs = extract_anchor_refs("a.rs::f and again a.rs::f");
        assert_eq!(refs, vec![("a.rs".to_string(), "f".to_string())]);
    }
}
