//! Discover named symbols in source code and locate them by qualified name.
//!
//! Every language qualifies nested symbols with `::` (`Class::method`, `Type::Method`), so
//! a symbol reads the same in a memory whatever language it lives in.

use tree_sitter::Node;

use crate::fingerprint::fingerprint_node;
use crate::parser::{parse, Lang};

/// A named symbol found in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    /// Qualified name, e.g. `Foo::bar` or `<Foo as Display>::fmt`.
    pub name: String,
    /// Pre-disambiguation name (`Foo::fmt` for a trait impl method), still resolvable.
    pub alias: Option<String>,
    /// Byte range of the symbol in the source.
    pub start: usize,
    pub end: usize,
    /// 1-based line the symbol starts on.
    pub line: usize,
    /// Structural fingerprint (S3), hex-encoded.
    pub fingerprint: String,
}

type Found<'t> = Vec<(String, Option<String>, Node<'t>)>;

/// Parse `source` once and return every symbol with its fingerprint, in source order.
pub fn analyze(lang: Lang, source: &str) -> Vec<Symbol> {
    let Some(tree) = parse(lang, source) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let root = tree.root_node();
    match lang {
        Lang::Rust => rust(root, "", source, &mut found),
        Lang::TypeScript | Lang::Tsx => typescript(root, "", source, &mut found),
        Lang::Python => python(root, "", source, &mut found),
        Lang::Go => go(root, source, &mut found),
    }
    found
        .into_iter()
        .map(|(name, alias, node)| Symbol {
            name,
            alias,
            start: node.start_byte(),
            end: node.end_byte(),
            line: node.start_position().row + 1,
            fingerprint: fingerprint_node(lang, node, source),
        })
        .collect()
}

/// The symbol called `name`: exact qualified name first, then the legacy alias
/// (`T::method` for `<T as Trait>::method`), then `.`-separated spelling (`Class.method`).
pub fn resolve<'a>(symbols: &'a [Symbol], name: &str) -> Option<&'a Symbol> {
    let exact = |n: &str| symbols.iter().find(|s| s.name == n);
    let alias = |n: &str| symbols.iter().find(|s| s.alias.as_deref() == Some(n));
    exact(name).or_else(|| alias(name)).or_else(|| {
        let colons = name.replace('.', "::");
        (colons != name)
            .then(|| exact(&colons).or_else(|| alias(&colons)))
            .flatten()
    })
}

/// Last segment of a qualified name (`Foo::bar` / `Foo.bar` → `bar`).
pub fn leaf(name: &str) -> &str {
    name.rsplit([':', '.']).next().unwrap_or(name)
}

/// Discover Rust symbols as `(qualified_name, (start_byte, end_byte))`, in source order.
///
/// Top-level items use their bare name. `mod m { .. }` nests its contents under `m::`.
/// `impl Type { fn method .. }` emits `Type::method`; `impl Trait for Type` emits
/// `<Type as Trait>::method`.
pub fn iter_symbols(source: &str) -> Vec<(String, (usize, usize))> {
    analyze(Lang::Rust, source)
        .into_iter()
        .map(|s| (s.name, (s.start, s.end)))
        .collect()
}

/// Byte range of the Rust symbol called `name` (see [`resolve`]).
pub fn find_symbol(source: &str, name: &str) -> Option<(usize, usize)> {
    resolve(&analyze(Lang::Rust, source), name).map(|s| (s.start, s.end))
}

fn name_field(node: Node, source: &str) -> Option<String> {
    node.child_by_field_name("name")
        .map(|n| source[n.byte_range()].to_string())
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}::{name}")
    }
}

/// Rust item kinds whose `name` field gives a directly-usable symbol name.
const RUST_ITEMS: &[&str] = &[
    "function_item",
    "struct_item",
    "enum_item",
    "trait_item",
    "union_item",
    "type_item",
    "const_item",
    "static_item",
    "macro_definition",
];

fn rust<'t>(node: Node<'t>, prefix: &str, source: &str, out: &mut Found<'t>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let kind = child.kind();
        if RUST_ITEMS.contains(&kind) {
            if let Some(name) = name_field(child, source) {
                out.push((join(prefix, &name), None, child));
            }
        } else if kind == "mod_item" {
            if let Some(name) = name_field(child, source) {
                let qn = join(prefix, &name);
                out.push((qn.clone(), None, child));
                if let Some(body) = child.child_by_field_name("body") {
                    rust(body, &qn, source, out);
                }
            }
        } else if kind == "impl_item" {
            let (Some(ty), Some(body)) = (
                child.child_by_field_name("type"),
                child.child_by_field_name("body"),
            ) else {
                continue;
            };
            let ty = &source[ty.byte_range()];
            let plain = join(prefix, ty);
            // `impl Trait for T` methods would all collide as `T::method`; qualify them and
            // keep the plain form as an alias so anchors seeded before this still resolve.
            let qualified = child
                .child_by_field_name("trait")
                .map(|tr| join(prefix, &format!("<{ty} as {}>", &source[tr.byte_range()])));
            let mut cursor = body.walk();
            for item in body.children(&mut cursor) {
                if item.kind() != "function_item" {
                    continue;
                }
                let Some(name) = name_field(item, source) else {
                    continue;
                };
                match &qualified {
                    Some(q) => out.push((join(q, &name), Some(join(&plain, &name)), item)),
                    None => out.push((join(&plain, &name), None, item)),
                }
            }
        }
    }
}

fn typescript<'t>(node: Node<'t>, prefix: &str, source: &str, out: &mut Found<'t>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            // Wrappers: the declaration inside is the symbol (so `export` is not part of it).
            "export_statement" | "expression_statement" | "ambient_declaration" => {
                typescript(child, prefix, source, out)
            }
            "function_declaration"
            | "generator_function_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration" => {
                if let Some(name) = name_field(child, source) {
                    out.push((join(prefix, &name), None, child));
                }
            }
            "class_declaration" | "abstract_class_declaration" => {
                let Some(name) = name_field(child, source) else {
                    continue;
                };
                let qn = join(prefix, &name);
                out.push((qn.clone(), None, child));
                let Some(body) = child.child_by_field_name("body") else {
                    continue;
                };
                let mut cursor = body.walk();
                for member in body.children(&mut cursor) {
                    if matches!(
                        member.kind(),
                        "method_definition"
                            | "public_field_definition"
                            | "abstract_method_signature"
                    ) {
                        if let Some(name) = name_field(member, source) {
                            out.push((join(&qn, &name), None, member));
                        }
                    }
                }
            }
            // `namespace N { .. }` nests its contents under `N::`.
            "internal_module" | "module" => {
                if let Some(name) = name_field(child, source) {
                    let qn = join(prefix, &name);
                    out.push((qn.clone(), None, child));
                    if let Some(body) = child.child_by_field_name("body") {
                        typescript(body, &qn, source, out);
                    }
                }
            }
            // `const f = () => ..` and friends. A lone declarator owns the whole statement.
            "lexical_declaration" | "variable_declaration" => {
                let mut cursor = child.walk();
                let decls: Vec<Node> = child
                    .named_children(&mut cursor)
                    .filter(|d| d.kind() == "variable_declarator")
                    .collect();
                for decl in &decls {
                    let Some(name) = decl.child_by_field_name("name") else {
                        continue;
                    };
                    if name.kind() == "identifier" {
                        let node = if decls.len() == 1 { child } else { *decl };
                        out.push((join(prefix, &source[name.byte_range()]), None, node));
                    }
                }
            }
            _ => {}
        }
    }
}

fn python<'t>(node: Node<'t>, prefix: &str, source: &str, out: &mut Found<'t>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        // Decorators change behaviour, so a decorated definition includes them.
        let def = match child.kind() {
            "decorated_definition" => match child.child_by_field_name("definition") {
                Some(def) => def,
                None => continue,
            },
            _ => child,
        };
        let Some(name) = name_field(def, source) else {
            continue;
        };
        let qn = join(prefix, &name);
        match def.kind() {
            "function_definition" => out.push((qn, None, child)),
            "class_definition" => {
                out.push((qn.clone(), None, child));
                if let Some(body) = def.child_by_field_name("body") {
                    python(body, &qn, source, out);
                }
            }
            _ => {}
        }
    }
}

fn go<'t>(root: Node<'t>, source: &str, out: &mut Found<'t>) {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "function_declaration" => {
                if let Some(name) = name_field(child, source) {
                    out.push((name, None, child));
                }
            }
            // `func (s *Stack[T]) Push()` → `Stack::Push`.
            "method_declaration" => {
                let receiver = child
                    .child_by_field_name("receiver")
                    .and_then(|r| r.named_child(0))
                    .and_then(|p| p.child_by_field_name("type"))
                    .map(|t| &source[t.byte_range()]);
                if let (Some(receiver), Some(name)) = (receiver, name_field(child, source)) {
                    let ty = receiver.trim_start_matches('*');
                    let ty = ty.split('[').next().unwrap_or(ty).trim();
                    out.push((join(ty, &name), None, child));
                }
            }
            // `type T struct{..}` owns the whole declaration; grouped `type ( .. )` specs don't.
            "type_declaration" => {
                let mut cursor = child.walk();
                let specs: Vec<Node> = child
                    .named_children(&mut cursor)
                    .filter(|s| matches!(s.kind(), "type_spec" | "type_alias"))
                    .collect();
                for spec in &specs {
                    if let Some(name) = name_field(*spec, source) {
                        let node = if specs.len() == 1 { child } else { *spec };
                        out.push((name, None, node));
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(lang: Lang, src: &str) -> Vec<String> {
        analyze(lang, src).into_iter().map(|s| s.name).collect()
    }

    #[test]
    fn finds_top_level_function_and_struct() {
        let src = "fn alpha() {}\nstruct Beta { x: u8 }\n";
        let names: Vec<_> = iter_symbols(src).into_iter().map(|(n, _)| n).collect();
        assert!(names.contains(&"alpha".to_string()));
        assert!(names.contains(&"Beta".to_string()));
    }

    #[test]
    fn qualifies_impl_methods() {
        let src = "struct S;\nimpl S { fn m(&self) {} fn n() {} }\n";
        let names: Vec<_> = iter_symbols(src).into_iter().map(|(n, _)| n).collect();
        assert!(names.contains(&"S::m".to_string()));
        assert!(names.contains(&"S::n".to_string()));
    }

    #[test]
    fn nests_module_contents() {
        let src = "mod m {\n    fn g() {}\n}\n";
        let names: Vec<_> = iter_symbols(src).into_iter().map(|(n, _)| n).collect();
        assert!(names.contains(&"m".to_string()));
        assert!(names.contains(&"m::g".to_string()));
    }

    #[test]
    fn find_symbol_hit_returns_node_text() {
        let src = "fn alpha() {}\nfn beta() { let _ = 1; }\n";
        let (s, e) = find_symbol(src, "beta").expect("found");
        let text = &src[s..e];
        assert!(text.starts_with("fn beta"));
        assert!(text.contains("let _ = 1"));
    }

    #[test]
    fn find_symbol_miss_is_none() {
        assert!(find_symbol("fn a() {}", "nope").is_none());
    }

    #[test]
    fn trait_impl_methods_are_disambiguated_and_old_form_resolves() {
        let src = "\
struct S;
impl From<u8> for S { fn from(x: u8) -> S { S } }
impl From<u16> for S { fn from(x: u16) -> S { let _ = x; S } }
impl S { fn from(x: bool) -> S { let _ = (x, x); S } }
";
        let syms = analyze(Lang::Rust, src);
        let text = |name: &str| {
            let s = resolve(&syms, name).expect(name);
            &src[s.start..s.end]
        };
        assert!(text("<S as From<u8>>::from").contains("u8"));
        assert!(text("<S as From<u16>>::from").contains("u16"));
        // The exact inherent method wins over trait impl aliases...
        assert!(text("S::from").contains("bool"));
        // ...and without one, the old form falls back to the first trait impl.
        let only_traits = analyze(Lang::Rust, &src[..src.find("impl S {").unwrap()]);
        let s = resolve(&only_traits, "S::from").expect("alias");
        assert_eq!(s.name, "<S as From<u8>>::from");
    }

    #[test]
    fn typescript_symbols() {
        let src = "\
export function top(a: number): number { return a; }
export const arrow = (x: number) => x * 2;
let a = 1, b = 2;
export interface Shape { area(): number }
type Id = string;
enum Color { Red }
export default class Calc extends Base {
  private total = 0;
  add(x: number): number { return x; }
  static make = () => new Calc();
}
namespace NS { export function inner() {} }
";
        let got = names(Lang::TypeScript, src);
        for want in [
            "top",
            "arrow",
            "a",
            "b",
            "Shape",
            "Id",
            "Color",
            "Calc",
            "Calc::total",
            "Calc::add",
            "Calc::make",
            "NS",
            "NS::inner",
        ] {
            assert!(got.contains(&want.to_string()), "missing {want} in {got:?}");
        }
        // TSX grammar handles JSX and plain JS.
        let tsx = "export function View() { return <div>hi</div>; }\nclass K { m() {} }\n";
        let got = names(Lang::Tsx, tsx);
        assert_eq!(got, ["View", "K", "K::m"]);
    }

    #[test]
    fn python_symbols() {
        let src = "\
def top(a):
    def nested():
        pass
    return a

@decorator
class Calc(Base):
    @staticmethod
    def make():
        return Calc()

    def add(self, x):
        return x

    class Inner:
        def deep(self):
            pass
";
        assert_eq!(
            names(Lang::Python, src),
            [
                "top",
                "Calc",
                "Calc::make",
                "Calc::add",
                "Calc::Inner",
                "Calc::Inner::deep"
            ]
        );
        let syms = analyze(Lang::Python, src);
        let make = resolve(&syms, "Calc.make").expect("dotted form resolves");
        assert!(src[make.start..make.end].starts_with("@staticmethod"));
    }

    #[test]
    fn go_symbols() {
        let src = "\
package calc

type Calc struct{ total int }

type (
	A int
	B = string
)

func New() *Calc { return &Calc{} }

func (c *Calc) Add(x int) int { return x }

func (s Stack[T]) Len() int { return 0 }
";
        assert_eq!(
            names(Lang::Go, src),
            ["Calc", "A", "B", "New", "Calc::Add", "Stack::Len"]
        );
        let syms = analyze(Lang::Go, src);
        let calc = resolve(&syms, "Calc").unwrap();
        assert!(src[calc.start..calc.end].starts_with("type Calc"));
    }
}
