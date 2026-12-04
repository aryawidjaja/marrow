//! Language detection and tree-sitter parser handles.

use tree_sitter::{Parser, Tree};

/// A source language marrow can anchor to, detected from the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    TypeScript,
    /// TSX grammar; also used for plain JavaScript/JSX, which it parses as a subset.
    Tsx,
    Python,
    Go,
}

impl Lang {
    /// Language of `path` by extension, or `None` if it isn't one we can parse.
    pub fn from_path(path: &str) -> Option<Lang> {
        let (_, ext) = path.rsplit_once('.')?;
        Some(match ext.to_ascii_lowercase().as_str() {
            "rs" => Lang::Rust,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" | "js" | "jsx" | "mjs" | "cjs" => Lang::Tsx,
            "py" | "pyi" => Lang::Python,
            "go" => Lang::Go,
            _ => return None,
        })
    }

    /// True if code can plausibly move between files of the two languages (TS ↔ TSX/JS).
    pub fn same_family(self, other: Lang) -> bool {
        let ts = |l| matches!(l, Lang::TypeScript | Lang::Tsx);
        self == other || (ts(self) && ts(other))
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

/// Parse `source` as `lang` into a syntax tree, or `None` if the parser can't be configured.
pub fn parse(lang: Lang, source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar()).ok()?;
    parser.parse(source, None)
}
