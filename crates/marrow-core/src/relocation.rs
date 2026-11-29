//! The file walk behind the cross-file relocation search (the S4 check).
//!
//! S4 collapses whitespace in the snippet and in every candidate source file, then tests
//! substring containment. This absorbs reformatting but is intentionally blind to
//! identifier renames (the changed text breaks the match) — the complement of S3.

use std::fs;
use std::path::Path;

use crate::gitignore::{self, Rule};
use crate::parser::Lang;

/// Directories that never hold first-party source, skipped whatever `.gitignore` says.
const SKIP_DIRS: &[&str] = &["target", "node_modules", ".git", "dist", "build", "vendor"];

/// Repo-relative paths (posix separators) of every parseable source file under `root`,
/// sorted for deterministic results. Honours `.gitignore` files, skips [`SKIP_DIRS`], and
/// does not follow symlinks.
pub fn source_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    collect(root, "", &mut Vec::new(), &mut out);
    out.sort();
    out
}

/// `prefix` is the directory's repo-relative path with a trailing `/` (`""` at the root).
fn collect(root: &Path, prefix: &str, rules: &mut Vec<Rule>, out: &mut Vec<String>) {
    let dir = root.join(prefix);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let inherited = rules.len();
    if let Ok(text) = fs::read_to_string(dir.join(".gitignore")) {
        rules.extend(gitignore::parse(prefix, &text));
    }
    for entry in entries.flatten() {
        let (Ok(name), Ok(kind)) = (entry.file_name().into_string(), entry.file_type()) else {
            continue;
        };
        let rel = format!("{prefix}{name}");
        if kind.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) && !gitignore::ignored(rules, &rel, true) {
                collect(root, &format!("{rel}/"), rules, out);
            }
        } else if kind.is_file()
            && Lang::from_path(&name).is_some()
            && !gitignore::ignored(rules, &rel, false)
        {
            out.push(rel);
        }
    }
    rules.truncate(inherited);
}

/// Best-effort 1-based line of the match: the first line whose trimmed text contains the
/// snippet's first non-empty trimmed line. Falls back to 1.
pub fn approx_line(text: &str, snippet: &str) -> usize {
    let Some(first) = snippet.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return 1;
    };
    text.lines()
        .position(|l| l.trim().contains(first))
        .map(|i| i + 1)
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_respects_gitignore_and_skip_dirs() {
        let dir = tempfile::tempdir().unwrap();
        for rel in [
            "src/a.rs",
            "web/app.tsx",
            "tools/x.py",
            "cmd/main.go",
            "README.md",
            "target/debug/gen.rs",
            "web/node_modules/pkg/index.ts",
            "web/dist/app.js",
            "build/out.py",
            "vendor/dep/dep.go",
            ".git/hooks/x.py",
            "generated/api.ts",
            "src/scratch.rs",
            "src/keep/scratch.rs",
            "tools/tmp/y.py",
        ] {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "").unwrap();
        }
        fs::write(dir.path().join(".gitignore"), "/generated/\n").unwrap();
        fs::write(dir.path().join("src/.gitignore"), "/scratch.rs\n").unwrap();
        fs::write(dir.path().join("tools/.gitignore"), "tmp/\n").unwrap();
        assert_eq!(
            source_files(dir.path()),
            [
                "cmd/main.go",
                "src/a.rs",
                "src/keep/scratch.rs",
                "tools/x.py",
                "web/app.tsx"
            ]
        );
    }

    #[test]
    fn approx_line_finds_first_snippet_line() {
        assert_eq!(approx_line("a\n  fn f() {\n}\n", "fn f() {\n}"), 2);
        assert_eq!(approx_line("a\n", "fn f() {}"), 1);
    }
}
