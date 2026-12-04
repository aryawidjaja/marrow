//! A small `.gitignore` matcher for the relocation file walk.
//!
// ponytail: reads only `.gitignore` files inside the repo (no `.git/info/exclude`, no
// global excludes) and trims trailing spaces even when escaped. Swap in the `ignore`
// crate if those ever matter.

/// One pattern line from a `.gitignore`.
#[derive(Debug)]
pub(crate) struct Rule {
    /// Directory holding the `.gitignore`, repo-relative with a trailing `/` (`""` = root).
    base: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    /// Matched against the path below `base` rather than against the bare file name.
    anchored: bool,
}

/// Parse the `.gitignore` text found in directory `base`.
pub(crate) fn parse(base: &str, text: &str) -> Vec<Rule> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (negated, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (dir_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let anchored = line.contains('/');
            let pattern = line.strip_prefix('/').unwrap_or(line);
            (!pattern.is_empty()).then(|| Rule {
                base: base.to_string(),
                pattern: pattern.to_string(),
                negated,
                dir_only,
                anchored,
            })
        })
        .collect()
}

/// Whether the repo-relative path `rel` is ignored. `rules` run outermost `.gitignore`
/// first; as in git, the last matching pattern wins.
pub(crate) fn ignored(rules: &[Rule], rel: &str, is_dir: bool) -> bool {
    let mut out = false;
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        let Some(below) = rel.strip_prefix(rule.base.as_str()) else {
            continue;
        };
        let subject = if rule.anchored {
            below
        } else {
            below.rsplit('/').next().unwrap_or(below)
        };
        if glob(rule.pattern.as_bytes(), subject.as_bytes()) {
            out = !rule.negated;
        }
    }
    out
}

/// Gitignore glob: `*` and `?` stay within a path segment, `**` crosses segments,
/// `[a-z]` / `[!a-z]` classes, `\` escapes.
fn glob(p: &[u8], s: &[u8]) -> bool {
    match p {
        [] => s.is_empty(),
        b"**" => true,
        [b'*', b'*', b'/', rest @ ..] => {
            glob(rest, s) || (0..s.len()).any(|i| s[i] == b'/' && glob(rest, &s[i + 1..]))
        }
        [b'*', rest @ ..] => {
            let seg = s.iter().position(|&c| c == b'/').unwrap_or(s.len());
            (0..=seg).any(|i| glob(rest, &s[i..]))
        }
        [b'?', rest @ ..] => matches!(s, [c, tail @ ..] if *c != b'/' && glob(rest, tail)),
        [b'[', rest @ ..] => {
            let (Some(close), [c, tail @ ..]) = (rest.iter().skip(1).position(|&b| b == b']'), s)
            else {
                return false;
            };
            let (class, rest) = (&rest[..close + 1], &rest[close + 2..]);
            let (negated, class) = match class {
                [b'!' | b'^', class @ ..] => (true, class),
                _ => (false, class),
            };
            let mut hit = false;
            let mut i = 0;
            while i < class.len() {
                if i + 2 < class.len() && class[i + 1] == b'-' {
                    hit |= (class[i]..=class[i + 2]).contains(c);
                    i += 3;
                } else {
                    hit |= class[i] == *c;
                    i += 1;
                }
            }
            *c != b'/' && hit != negated && glob(rest, tail)
        }
        [b'\\', lit, rest @ ..] | [lit, rest @ ..] => {
            matches!(s, [c, tail @ ..] if c == lit && glob(rest, tail))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ig(text: &str, rel: &str, is_dir: bool) -> bool {
        ignored(&parse("", text), rel, is_dir)
    }

    #[test]
    fn basename_patterns_match_at_any_depth() {
        assert!(ig("*.gen.rs\n", "a/b/x.gen.rs", false));
        assert!(ig("out\n", "deep/out", true));
        assert!(!ig("*.gen.rs\n", "a/b/x.rs", false));
        assert!(!ig("# comment\n\n", "a.rs", false));
    }

    #[test]
    fn anchored_and_dir_only_patterns() {
        assert!(ig("/gen/\n", "gen", true));
        assert!(!ig("/gen/\n", "src/gen", true));
        assert!(!ig("gen/\n", "gen", false), "dir-only pattern skips files");
        assert!(ig("spike/results/\n", "spike/results", true));
        assert!(!ig("spike/results/\n", "x/spike/results", true));
    }

    #[test]
    fn double_star_classes_and_negation() {
        assert!(ig("**/fixtures/*.py\n", "a/b/fixtures/x.py", false));
        assert!(ig("**/fixtures/*.py\n", "fixtures/x.py", false));
        assert!(ig("docs/**\n", "docs/a/b.ts", false));
        assert!(ig("a/**/z.go\n", "a/b/c/z.go", false));
        assert!(ig("file[0-9].ts\n", "file7.ts", false));
        assert!(!ig("file[!0-9].ts\n", "file7.ts", false));
        assert!(!ig("*.ts\n!keep.ts\n", "keep.ts", false));
        assert!(ig("*.ts\n!keep.ts\n", "drop.ts", false));
        assert!(!ig("*.ts\n", "a/b.tsx", false));
    }

    #[test]
    fn nested_gitignore_applies_below_its_directory_only() {
        let rules = parse("sub/", "/local.rs\n");
        assert!(ignored(&rules, "sub/local.rs", false));
        assert!(!ignored(&rules, "local.rs", false));
        assert!(!ignored(&rules, "sub/deeper/local.rs", false));
    }
}
