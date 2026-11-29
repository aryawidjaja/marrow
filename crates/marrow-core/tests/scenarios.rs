//! End-to-end staleness scenarios: seed an anchor, edit the code, check the verdict.
//!
//! These exercise the S3 ∧ S4 hybrid through the public API across every mutation
//! category. `stale` is the positive class.

use std::fs;
use std::path::Path;

use marrow_core::{check_anchor, seed_anchor};

/// Write `files` into a fresh temp repo and return it.
fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), files);
    dir
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, src) in files {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, src).unwrap();
    }
}

const ORIGINAL: &str = "\
pub struct Calc;

impl Calc {
    pub fn add(&self, x: i32, y: i32) -> i32 {
        let total = x + y;
        total
    }
}
";

/// Seed an anchor on `Calc::add`, then overwrite the file with `mutated`.
fn seed_then_mutate(mutated: &str) -> (tempfile::TempDir, marrow_core::Anchor) {
    let dir = repo(&[("src/lib.rs", ORIGINAL)]);
    let anchor = seed_anchor(dir.path(), "src/lib.rs", "Calc::add").expect("seed");
    fs::write(dir.path().join("src/lib.rs"), mutated).unwrap();
    (dir, anchor)
}

#[test]
fn control_no_change_is_not_stale() {
    let (dir, anchor) = seed_then_mutate(ORIGINAL);
    assert!(!check_anchor(dir.path(), &anchor).stale);
}

#[test]
fn reformat_is_not_stale() {
    let mutated = "\
pub struct Calc;

impl Calc {
    // recalculation helper
    pub fn add(&self,   x: i32,   y: i32)   ->   i32 {

        let total =
            x + y;

        total
    }
}
";
    let (dir, anchor) = seed_then_mutate(mutated);
    assert!(
        !check_anchor(dir.path(), &anchor).stale,
        "reformat should be valid"
    );
}

#[test]
fn rename_local_is_not_stale() {
    let mutated = "\
pub struct Calc;

impl Calc {
    pub fn add(&self, a: i32, b: i32) -> i32 {
        let sum = a + b;
        sum
    }
}
";
    let (dir, anchor) = seed_then_mutate(mutated);
    assert!(
        !check_anchor(dir.path(), &anchor).stale,
        "renaming locals/params should be valid (S3 holds)"
    );
}

#[test]
fn add_adjacent_item_is_not_stale() {
    let mutated = "\
pub struct Calc;

impl Calc {
    pub fn helper(&self) -> i32 { 0 }

    pub fn add(&self, x: i32, y: i32) -> i32 {
        let total = x + y;
        total
    }
}
";
    let (dir, anchor) = seed_then_mutate(mutated);
    assert!(
        !check_anchor(dir.path(), &anchor).stale,
        "unrelated neighbor should be valid"
    );
}

#[test]
fn move_to_another_file_is_not_stale_and_relocates() {
    // Remove from the origin file, add an identical copy in another file.
    let dir = repo(&[("src/lib.rs", ORIGINAL)]);
    let anchor = seed_anchor(dir.path(), "src/lib.rs", "Calc::add").expect("seed");
    fs::write(dir.path().join("src/lib.rs"), "pub struct Calc;\n").unwrap();
    fs::write(
        dir.path().join("src/moved.rs"),
        format!("pub struct Calc;\n{}", anchor.snippet),
    )
    .unwrap();

    let verdict = check_anchor(dir.path(), &anchor);
    assert!(!verdict.stale, "a cross-file move should not be stale");
    assert_eq!(verdict.relocated_to.as_deref(), Some("src/moved.rs:2"));
    assert_eq!(verdict.relocated_symbol.as_deref(), Some("add"));
}

#[test]
fn copies_in_ignored_dirs_do_not_vouch_for_changed_code() {
    let (dir, anchor) = seed_then_mutate(&ORIGINAL.replace("x + y", "x - y"));
    write_files(
        dir.path(),
        &[
            (".gitignore", "/generated/\n"),
            ("target/debug/old.rs", ORIGINAL),
            ("vendor/calc/lib.rs", ORIGINAL),
            ("generated/copy.rs", ORIGINAL),
        ],
    );
    assert!(check_anchor(dir.path(), &anchor).stale);
}

#[test]
fn trait_impl_methods_anchor_separately_and_old_form_still_resolves() {
    let src = "\
pub struct Calc;
impl From<u8> for Calc {
    fn from(x: u8) -> Calc { let _ = x; Calc }
}
impl From<bool> for Calc {
    fn from(x: bool) -> Calc { let _ = (x, x); Calc }
}
";
    let dir = repo(&[("src/lib.rs", src)]);
    let seed = |symbol| seed_anchor(dir.path(), "src/lib.rs", symbol).expect(symbol);
    let (old, a, b) = (
        seed("Calc::from"),
        seed("<Calc as From<u8>>::from"),
        seed("<Calc as From<bool>>::from"),
    );
    assert_eq!(old.fingerprint, a.fingerprint);
    assert_ne!(a.fingerprint, b.fingerprint);

    // Editing the second impl leaves anchors on the first one alone.
    fs::write(
        dir.path().join("src/lib.rs"),
        src.replace("(x, x)", "(x, 1)"),
    )
    .unwrap();
    assert!(!check_anchor(dir.path(), &old).stale);
    assert!(!check_anchor(dir.path(), &a).stale);
    assert!(check_anchor(dir.path(), &b).stale);
}

/// The scenarios every language must get right.
struct Case {
    file: &'static str,
    symbol: &'static str,
    original: &'static str,
    /// Comments/docs added and whitespace reflowed.
    comments: &'static str,
    /// Locals and parameters renamed.
    renamed: &'static str,
    /// The logic changed.
    changed: &'static str,
    /// What the origin file holds after the symbol is moved out.
    emptied: &'static str,
    /// Where it moved to (reformatted and renamed there, so only S3 can find it).
    moved_file: &'static str,
    moved: &'static str,
    moved_to: &'static str,
    moved_symbol: &'static str,
}

fn run_scenarios(c: &Case) {
    let seeded = |now: &str| {
        let dir = repo(&[(c.file, c.original)]);
        let anchor = seed_anchor(dir.path(), c.file, c.symbol).expect("seed");
        fs::write(dir.path().join(c.file), now).unwrap();
        (dir, anchor)
    };
    let check = |now: &str| {
        let (dir, anchor) = seeded(now);
        check_anchor(dir.path(), &anchor)
    };
    let fresh = |now: &str, what: &str| {
        let v = check(now);
        assert!(!v.stale && v.relocated_to.is_none(), "{}: {what}", c.file);
    };

    fresh(c.original, "unchanged");
    fresh(c.comments, "comment-only");
    fresh(c.renamed, "rename-only");
    assert!(check(c.changed).stale, "{}: body change", c.file);
    assert!(check(c.emptied).stale, "{}: deleted", c.file);

    let (dir, anchor) = seeded(c.emptied);
    write_files(dir.path(), &[(c.moved_file, c.moved)]);
    let v = check_anchor(dir.path(), &anchor);
    assert!(!v.stale, "{}: moved", c.file);
    assert_eq!(v.relocated_to.as_deref(), Some(c.moved_to), "{}", c.file);
    assert_eq!(
        v.relocated_symbol.as_deref(),
        Some(c.moved_symbol),
        "{}",
        c.file
    );
}

#[test]
fn typescript_scenarios() {
    run_scenarios(&Case {
        file: "src/calc.ts",
        symbol: "Calc::add",
        original: "\
export class Calc {
  add(x: number, y: number): number {
    const total = x + y;
    return total;
  }
}
",
        comments: "\
export class Calc {
  /** Adds two numbers. */
  add(x: number,
      y: number): number {
    // sum them
    const total = x + y;
    return total; /* done */
  }
}
",
        renamed: "\
export class Calc {
  add(a: number, b: number): number {
    const sum = a + b;
    return sum;
  }
}
",
        changed: "\
export class Calc {
  add(x: number, y: number): number {
    const total = x - y;
    return total;
  }
}
",
        emptied: "export class Calc {}\n",
        moved_file: "src/math/adder.ts",
        moved: "\
export class Adder {
  // moved here
  add(a: number, b: number): number {
    const sum = a + b;
    return sum;
  }
}
",
        moved_to: "src/math/adder.ts:3",
        moved_symbol: "Adder::add",
    });
}

#[test]
fn tsx_scenarios() {
    run_scenarios(&Case {
        file: "web/Badge.tsx",
        symbol: "Badge",
        original: "\
export function Badge(props: { n: number }) {
  const label = props.n + 1;
  return <span className=\"badge\">{label}</span>;
}
",
        comments: "\
// A little counter badge.
export function Badge(props: { n: number }) {
  const label =
    props.n + 1; // one-based
  return <span className=\"badge\">{label}</span>;
}
",
        renamed: "\
export function Badge(p: { n: number }) {
  const text = p.n + 1;
  return <span className=\"badge\">{text}</span>;
}
",
        changed: "\
export function Badge(props: { n: number }) {
  const label = props.n + 2;
  return <span className=\"badge\">{label}</span>;
}
",
        emptied: "export const nothing = 0;\n",
        moved_file: "web/ui/Badge.tsx",
        moved: "\
import React from 'react';

export function Badge(p: { n: number }) {
  const text = p.n + 1;
  return <span className=\"badge\">{text}</span>;
}
",
        moved_to: "web/ui/Badge.tsx:3",
        moved_symbol: "Badge",
    });
}

#[test]
fn python_scenarios() {
    run_scenarios(&Case {
        file: "tools/calc.py",
        symbol: "Calc::add",
        original: "\
class Calc:
    def add(self, x, y):
        total = x + y
        return total
",
        comments: "\
class Calc:
    def add(self, x, y):
        \"\"\"Add two numbers.\"\"\"
        # sum them
        total = x + y

        return total  # done
",
        renamed: "\
class Calc:
    def add(self, a, b):
        s = a + b
        return s
",
        changed: "\
class Calc:
    def add(self, x, y):
        total = x - y
        return total
",
        emptied: "class Calc:\n    pass\n",
        moved_file: "tools/math/adder.py",
        moved: "\
class Adder:
    def add(self, a, b):
        s = a + b
        return s
",
        moved_to: "tools/math/adder.py:2",
        moved_symbol: "Adder::add",
    });
}

#[test]
fn go_scenarios() {
    run_scenarios(&Case {
        file: "calc/calc.go",
        symbol: "Calc::Add",
        original: "\
package calc

type Calc struct{}

func (c *Calc) Add(x int, y int) int {
\ttotal := x + y
\treturn total
}
",
        comments: "\
package calc

type Calc struct{}

// Add sums two ints.
func (c *Calc) Add(x int,
\ty int) int {
\t// sum them
\ttotal := x + y
\treturn total /* done */
}
",
        renamed: "\
package calc

type Calc struct{}

func (k *Calc) Add(a int, b int) int {
\tsum := a + b
\treturn sum
}
",
        changed: "\
package calc

type Calc struct{}

func (c *Calc) Add(x int, y int) int {
\ttotal := x - y
\treturn total
}
",
        emptied: "package calc\n\ntype Calc struct{}\n",
        moved_file: "calc/add.go",
        moved: "\
package calc

func (k *Calc) Add(a int, b int) int {
\tsum := a + b
\treturn sum
}
",
        moved_to: "calc/add.go:3",
        moved_symbol: "Calc::Add",
    });
}

#[test]
fn change_logic_is_stale() {
    let mutated = "\
pub struct Calc;

impl Calc {
    pub fn add(&self, x: i32, y: i32) -> i32 {
        let total = x - y;
        total
    }
}
";
    let (dir, anchor) = seed_then_mutate(mutated);
    assert!(
        check_anchor(dir.path(), &anchor).stale,
        "operator change should be stale"
    );
}

#[test]
fn change_signature_is_stale() {
    let mutated = "\
pub struct Calc;

impl Calc {
    pub fn add(&self, x: i32, y: i32, z: i32) -> i32 {
        let total = x + y;
        total
    }
}
";
    let (dir, anchor) = seed_then_mutate(mutated);
    assert!(
        check_anchor(dir.path(), &anchor).stale,
        "added parameter should be stale"
    );
}

#[test]
fn delete_symbol_is_stale() {
    let mutated = "pub struct Calc;\n";
    let (dir, anchor) = seed_then_mutate(mutated);
    assert!(
        check_anchor(dir.path(), &anchor).stale,
        "deletion should be stale"
    );
}
