//! Structural AST fingerprint (the S3 check).
//!
//! Walks a symbol's tree-sitter subtree and builds a canonical string that is stable
//! across reformatting and identifier renames, but changes when the structure, operators,
//! literal values, or signature change. Comments (including doc comments) are dropped.
//!
//! Every identifier is canonicalized to a positional token (`#0`, `#1`, ...). This is an
//! accepted simplification: the fingerprint is blind to *which* non-local name is
//! referenced (e.g. `foo()` vs `bar()` hash the same), but it never false-flags a rename.

use std::collections::HashMap;

use sha2::{Digest, Sha256};
use tree_sitter::Node;

use crate::parser::Lang;
use crate::symbols::{analyze, resolve};

/// Comment node kinds across all grammars, skipped entirely (subtree included).
const COMMENT_KINDS: &[&str] = &["line_comment", "block_comment", "comment"];

/// Identifier node kinds across all grammars, canonicalized to positional tokens.
const IDENT_KINDS: &[&str] = &[
    "identifier",
    "type_identifier",
    "field_identifier",
    "shorthand_field_identifier",
    // TypeScript
    "property_identifier",
    "private_property_identifier",
    "shorthand_property_identifier",
    "shorthand_property_identifier_pattern",
    // Go
    "package_identifier",
    "label_name",
];

/// Structural fingerprint of the Rust `symbol` in `source`, hex-encoded. `None` if the
/// source can't be parsed or the symbol isn't found.
pub fn fingerprint(source: &str, symbol: &str) -> Option<String> {
    fingerprint_in(Lang::Rust, source, symbol)
}

/// [`fingerprint`] for any supported language.
pub fn fingerprint_in(lang: Lang, source: &str, symbol: &str) -> Option<String> {
    resolve(&analyze(lang, source), symbol).map(|s| s.fingerprint.clone())
}

/// Structural fingerprint of one syntax node.
pub(crate) fn fingerprint_node(lang: Lang, node: Node, source: &str) -> String {
    let mut idents: HashMap<String, usize> = HashMap::new();
    let mut tokens = String::new();
    serialize(lang, node, source, &mut idents, &mut tokens);
    let mut hasher = Sha256::new();
    hasher.update(tokens.as_bytes());
    hex(&hasher.finalize())
}

/// Collapse all whitespace runs to single spaces and trim (the S4 needle form).
pub fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A Python statement that is only a string literal: a docstring, i.e. a comment.
fn is_docstring(lang: Lang, node: Node) -> bool {
    lang == Lang::Python
        && node.kind() == "expression_statement"
        && node.named_child_count() == 1
        && node.named_child(0).is_some_and(|c| c.kind() == "string")
}

fn serialize(
    lang: Lang,
    node: Node,
    source: &str,
    idents: &mut HashMap<String, usize>,
    out: &mut String,
) {
    let kind = node.kind();
    if COMMENT_KINDS.contains(&kind) || is_docstring(lang, node) {
        return;
    }
    if node.child_count() == 0 {
        let text = &source[node.byte_range()];
        if IDENT_KINDS.contains(&kind) {
            let next = idents.len();
            let id = *idents.entry(text.to_string()).or_insert(next);
            out.push_str(&format!("#{id} "));
        } else {
            // keywords, operators, punctuation, primitive_type, and all literals: verbatim
            out.push_str(text);
            out.push(' ');
        }
        return;
    }
    out.push('(');
    out.push_str(kind);
    out.push(' ');
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        serialize(lang, child, source, idents, out);
    }
    out.push(')');
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_across_whitespace_reformat() {
        let a = "fn f(x: i32) -> i32 {\n    let total = x + 1;\n    total\n}";
        let b = "fn f(x: i32)   ->   i32 {\n\n        let total=x+1;\n        total\n}";
        assert_eq!(fingerprint(a, "f"), fingerprint(b, "f"));
    }

    #[test]
    fn stable_across_local_rename() {
        let a = "fn f(x: i32) -> i32 { let total = x + 1; total }";
        let b = "fn f(y: i32) -> i32 { let sum = y + 1; sum }";
        assert_eq!(fingerprint(a, "f"), fingerprint(b, "f"));
    }

    #[test]
    fn stable_across_comment_changes() {
        let a = "fn f() -> i32 { 1 }";
        let b = "/// docs\nfn f() -> i32 {\n    // inner\n    1\n}";
        assert_eq!(fingerprint(a, "f"), fingerprint(b, "f"));
    }

    #[test]
    fn changes_on_literal_change() {
        let a = "fn f(x: i32) -> i32 { x + 1 }";
        let b = "fn f(x: i32) -> i32 { x + 2 }";
        assert_ne!(fingerprint(a, "f"), fingerprint(b, "f"));
    }

    #[test]
    fn changes_on_operator_change() {
        let a = "fn f(x: i32) -> i32 { x + 1 }";
        let b = "fn f(x: i32) -> i32 { x - 1 }";
        assert_ne!(fingerprint(a, "f"), fingerprint(b, "f"));
    }

    #[test]
    fn changes_on_signature_change() {
        let a = "fn f(x: i32) -> i32 { x }";
        let b = "fn f(x: i32, y: i32) -> i32 { x }";
        assert_ne!(fingerprint(a, "f"), fingerprint(b, "f"));
    }

    /// Fingerprints are persisted in memories: the Rust encoding must never drift.
    #[test]
    fn rust_fingerprints_are_pinned() {
        let src = "/// doc\npub struct Calc { pub total: i64 }\n\nimpl Calc {\n    pub fn add(&self, x: i32, y: i32) -> i32 {\n        // sum\n        let total = x + y;\n        total * 2\n    }\n}\n\nmod inner {\n    pub fn greet(name: &str) -> String { format!(\"hi {name}\") }\n}\n";
        for (symbol, want) in [
            (
                "Calc",
                "95129231f45707f37ab27b1c9d35458a99c3682032354674e6fae148cd2ebcab",
            ),
            (
                "Calc::add",
                "d2e6c055919fd43eea80792c063fc68f88bee93b38af2bcbf94ea6ab28014250",
            ),
            (
                "inner",
                "27b30dd5293eb1db8121fc1ac1815f69c3e53c57d0e4f6ef120b0a0c0ce2edfe",
            ),
            (
                "inner::greet",
                "56c23ec6a94da72322dfd6d61c6bdf3484e68a0ce49368caa1c7987843bf68ab",
            ),
        ] {
            assert_eq!(fingerprint(src, symbol).as_deref(), Some(want), "{symbol}");
        }
    }

    #[test]
    fn python_docstring_is_a_comment() {
        let a = "def f(x):\n    return x + 1\n";
        let b = "def f(x):\n    \"\"\"Adds one.\"\"\"\n    # really\n    return x + 1\n";
        let c = "def f(x):\n    return \"x + 1\"\n";
        let fp = |s| fingerprint_in(Lang::Python, s, "f").unwrap();
        assert_eq!(fp(a), fp(b));
        assert_ne!(fp(a), fp(c));
    }

    #[test]
    fn missing_symbol_is_none() {
        assert!(fingerprint("fn f() {}", "nope").is_none());
    }

    #[test]
    fn normalize_ws_collapses() {
        assert_eq!(normalize_ws("fn  f( )\n  {  1 }"), "fn f( ) { 1 }");
    }
}
