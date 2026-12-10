// Cheap necessary-condition check: can this file contain a symbol definition?
// Tree-sitter error recovery on invalid input costs ~10x/byte vs valid code, so parsing every file unconditionally made `ffs index` never finish on 20k word-salad files (#137).
// Each rule is *necessary* for some definition kind: a real definition passes (except the documented Go bare-var gap), so a file failing every rule has no valid definition and is skipped.
// False positives are harmless (the file is just parsed); false negatives would drop real symbols, so un-audited languages return true.

use crate::types::Lang;

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn skip_ident(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && is_ident_byte(b[i]) {
        i += 1;
    }
    i
}

// Skip a balanced `<...>` / `(...)` / `[...]` starting at `i`; None if
// unbalanced or `b[i]` is not the opening byte.
fn skip_balanced(b: &[u8], mut i: usize, open: u8, close: u8) -> Option<usize> {
    if i >= b.len() || b[i] != open {
        return None;
    }
    let mut depth = 0usize;
    while i < b.len() {
        if b[i] == open {
            depth += 1;
        } else if b[i] == close {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

// Positions just past each occurrence of `kw` in `b`.
fn keyword_ends<'a>(b: &'a [u8], kw: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    memchr::memmem::find_iter(b, kw).map(move |pos| pos + kw.len())
}

// Accept if `{` appears within `window` bytes before `}` or `;`.
fn brace_window(b: &[u8], i: usize, window: usize) -> bool {
    let end = (i + window).min(b.len());
    let mut j = i;
    while j < end {
        if b[j] == b'{' {
            return true;
        }
        if b[j] == b'}' || b[j] == b';' {
            return false;
        }
        j += 1;
    }
    false
}

// Accept if `target` appears within `window` bytes before `;`.
fn scan_for(b: &[u8], i: usize, window: usize, target: u8) -> bool {
    let end = (i + window).min(b.len());
    let mut j = i;
    while j < end {
        if b[j] == target {
            return true;
        }
        if b[j] == b';' {
            return false;
        }
        j += 1;
    }
    false
}

// Accept if `{` appears within `window` bytes before `;`.
fn scan_for_brace(b: &[u8], i: usize, window: usize) -> bool {
    scan_for(b, i, window, b'{')
}

// Object-literal / bare-method fallback: a `{` plus an identifier directly
// before `(` — `f({ foo() {} })` defines `foo` with no introducing keyword.
fn has_brace_and_ident_paren(b: &[u8]) -> bool {
    let mut seen_brace = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'{' => seen_brace = true,
            b'(' if seen_brace => {
                let mut j = i.saturating_sub(1);
                while b[j] == b' ' || b[j] == b'\t' || b[j] == b'\r' || b[j] == b'\n' {
                    if j == 0 {
                        break;
                    }
                    j -= 1;
                }
                if is_ident_byte(b[j]) {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

// C/C++ fallback: `(` ... `)` then `{` (definition) or `;` (prototype).
fn has_paren_close_then(b: &[u8], targets: &[u8]) -> bool {
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'(' {
            if let Some(after) = skip_balanced(b, i, b'(', b')') {
                let k = skip_ws(b, after);
                if k < b.len() && targets.contains(&b[k]) {
                    return true;
                }
                i = after;
                continue;
            }
        }
        i += 1;
    }
    false
}

// `kw` + name + one of `follows` (e.g. `struct S {`, `const X:`).
fn keyword_name_then(b: &[u8], kw: &[u8], follows: &[u8]) -> bool {
    for i in keyword_ends(b, kw) {
        let mut j = skip_ws(b, i);
        if j < b.len() && b[j] == b'{' {
            return true;
        }
        j = skip_ident(b, j);
        j = skip_ws(b, j);
        if j < b.len() && follows.contains(&b[j]) {
            return true;
        }
    }
    false
}

fn rust_markers(b: &[u8]) -> bool {
    for i in keyword_ends(b, b"fn") {
        let mut j = skip_ws(b, i);
        if j < b.len() && b[j] == b'(' {
            return true;
        }
        j = skip_ident(b, j);
        j = skip_ws(b, j);
        if j < b.len() && (b[j] == b'(' || b[j] == b'<') {
            return true;
        }
    }
    if keyword_name_then(b, b"struct", b"{(;<")
        || keyword_name_then(b, b"enum", b"{<")
        || keyword_name_then(b, b"trait", b"{<:+=")
        || keyword_name_then(b, b"mod", b";{")
        || keyword_name_then(b, b"type", b"=<")
        || keyword_name_then(b, b"const", b":=")
    {
        return true;
    }
    for i in keyword_ends(b, b"static") {
        let mut j = skip_ws(b, i);
        if b[j..].starts_with(b"mut") {
            j = skip_ws(b, j + 3);
        }
        j = skip_ident(b, j);
        j = skip_ws(b, j);
        if j < b.len() && (b[j] == b':' || b[j] == b'=') {
            return true;
        }
    }
    // `impl` headers end at `{` (generics / where clauses can be long).
    keyword_ends(b, b"impl").any(|i| scan_for_brace(b, i, 1024))
}

fn js_markers(b: &[u8]) -> bool {
    for i in keyword_ends(b, b"function") {
        let mut j = skip_ws(b, i);
        if j < b.len() && b[j] == b'*' {
            j = skip_ws(b, j + 1);
        }
        j = skip_ident(b, j);
        j = skip_ws(b, j);
        if j < b.len() && b[j] == b'(' {
            return true;
        }
    }
    for kw in [b"class".as_slice(), b"interface", b"enum", b"namespace"] {
        if keyword_ends(b, kw).any(|i| brace_window(b, i, 256)) {
            return true;
        }
    }
    for i in keyword_ends(b, b"type") {
        let mut j = skip_ws(b, i);
        j = skip_ident(b, j);
        j = skip_ws(b, j);
        if j < b.len() && b[j] == b'=' {
            return true;
        }
        if j < b.len() && b[j] == b'<' {
            if let Some(k) = skip_balanced(b, j, b'<', b'>') {
                let k = skip_ws(b, k);
                if k < b.len() && b[k] == b'=' {
                    return true;
                }
            }
        }
    }
    for kw in [b"const".as_slice(), b"let", b"var"] {
        for i in keyword_ends(b, kw) {
            let mut j = skip_ws(b, i);
            if j < b.len() && (b[j] == b'{' || b[j] == b'[') {
                return true;
            }
            j = skip_ident(b, j);
            j = skip_ws(b, j);
            if j < b.len() && matches!(b[j], b'=' | b':' | b',' | b';') {
                return true;
            }
        }
    }
    if keyword_ends(b, b"export").any(|i| scan_for_brace(b, i, 128)) {
        return true;
    }
    has_brace_and_ident_paren(b)
}

const GO_BUILTINS: &[&[u8]] = &[
    b"int",
    b"int8",
    b"int16",
    b"int32",
    b"int64",
    b"uint",
    b"uint8",
    b"uint16",
    b"uint32",
    b"uint64",
    b"uintptr",
    b"float32",
    b"float64",
    b"complex64",
    b"complex128",
    b"string",
    b"bool",
    b"byte",
    b"rune",
    b"error",
    b"map",
    b"chan",
    b"func",
    b"interface",
    b"struct",
];

// Known gap: bare `var x localType` / `const x localType` (lowercase local
// type, no `=`, non-builtin, unqualified) is skipped with no other marker.
fn go_markers(b: &[u8]) -> bool {
    for i in keyword_ends(b, b"func") {
        let mut j = skip_ws(b, i);
        if j < b.len() && b[j] == b'(' {
            let Some(k) = skip_balanced(b, j, b'(', b')') else {
                continue;
            };
            j = skip_ws(b, k);
        }
        j = skip_ident(b, j);
        j = skip_ws(b, j);
        if j < b.len() && b[j] == b'[' {
            let Some(k) = skip_balanced(b, j, b'[', b']') else {
                continue;
            };
            j = skip_ws(b, k);
        }
        if j < b.len() && b[j] == b'(' {
            return true;
        }
    }
    for i in keyword_ends(b, b"type") {
        let j = skip_ws(b, i);
        if j < b.len() && b[j] == b'(' {
            return true;
        }
        if skip_ident(b, j) > j {
            return true;
        }
    }
    for kw in [b"var".as_slice(), b"const"] {
        for i in keyword_ends(b, kw) {
            let mut j = skip_ws(b, i);
            if j < b.len() && b[j] == b'(' {
                return true;
            }
            let name_end = skip_ident(b, j);
            if name_end == j {
                continue;
            }
            j = skip_ws(b, name_end);
            if j < b.len() && matches!(b[j], b'=' | b'(' | b'{' | b'[' | b'*' | b'&') {
                return true;
            }
            let type_end = skip_ident(b, j);
            if type_end > j {
                // Exported type (`var cfg Config`): second ident
                // uppercase. A bare word after the type (`var cfg
                // Config TODO`) is word salad, not a declaration, so
                // require a terminator (`=`, `{`, `[`, `;`, `)`,
                // comment, newline, EOF) after it. `var x Pkg.Type`
                // still passes via the `.` check below.
                if b[j].is_ascii_uppercase() {
                    let k = skip_ws(b, type_end);
                    if k >= b.len()
                        || matches!(
                            b[k],
                            b'=' | b'{' | b'[' | b';' | b')' | b'/' | b'\n' | b'\r'
                        )
                    {
                        return true;
                    }
                } else if GO_BUILTINS.contains(&&b[j..type_end]) {
                    // Composite types need their opener: `struct`/`interface`
                    // take `{`, `map` takes `[`, `func` takes `(`. Without
                    // it the declaration is invalid, so salad like
                    // `const x struct y` is skipped. Other builtins are
                    // complete type names on their own.
                    let ok = match &b[j..type_end] {
                        b"struct" | b"interface" => scan_for(b, type_end, 128, b'{'),
                        b"map" => scan_for(b, type_end, 128, b'['),
                        b"func" => scan_for(b, type_end, 128, b'('),
                        _ => true,
                    };
                    if ok {
                        return true;
                    }
                }
                let k = skip_ws(b, type_end);
                if k < b.len() && (b[k] == b'=' || b[k] == b'.') {
                    return true;
                }
            }
        }
    }
    false
}

fn class_like_markers(b: &[u8], kws: &[&[u8]]) -> bool {
    for kw in kws {
        if keyword_ends(b, kw).any(|i| brace_window(b, i, 256)) {
            return true;
        }
    }
    has_brace_and_ident_paren(b)
}

// True when the file may contain an indexable definition; false only when
// no definition node kind for `lang` can occur in `content`.
#[must_use]
pub(crate) fn may_contain_definitions(lang: Lang, content: &str) -> bool {
    let b = content.as_bytes();
    match lang {
        // Every Python definition is `def`/`class` (decorators wrap those).
        Lang::Python => {
            memchr::memmem::find(b, b"def").is_some() || memchr::memmem::find(b, b"class").is_some()
        }
        Lang::Rust => rust_markers(b),
        Lang::JavaScript | Lang::TypeScript | Lang::Tsx => js_markers(b),
        Lang::Go => go_markers(b),
        Lang::Java => class_like_markers(b, &[b"class", b"interface", b"enum", b"record"]),
        // C: only `typedef` (type_definition) and functions are indexed;
        // struct/enum specifiers alone yield no symbols.
        Lang::C => memchr::memmem::find(b, b"typedef").is_some() || has_paren_close_then(b, b"{;"),
        Lang::Cpp => {
            memchr::memmem::find(b, b"typedef").is_some()
                || memchr::memmem::find(b, b"using").is_some()
                || keyword_ends(b, b"class").any(|i| brace_window(b, i, 256))
                || keyword_ends(b, b"namespace").any(|i| brace_window(b, i, 256))
                || has_paren_close_then(b, b"{;")
        }
        Lang::CSharp => class_like_markers(b, &[b"class", b"interface", b"enum"]),
        // Unaudited grammars: always parse, current behavior.
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Word salad from the #137 benchmark corpus: random words, no
    // punctuation. Must skip in every filtered language.
    const SALAD: &str = "request variable zeta iota router use token middleware kappa phi \
        thread router upsilon nu psi request thread enum search phi runtime token queue \
        const omicron mod token sigma channel scheduler mutex theta kappa mu runtime tau \
        index iota trait beta response channel middleware search enum rho lambda impl \
        buffer queue cache token delta scheduler static writer impl worker impl mod \
        lexer alpha compiler function eta use xi return lexer match response token \
        variable mut struct index return socket server const router function theta mutex \
        struct response pi epsilon xi beta let beta server response variable request";

    #[test]
    fn python_markers() {
        assert!(may_contain_definitions(
            Lang::Python,
            "def foo():\n    pass\n"
        ));
        assert!(may_contain_definitions(
            Lang::Python,
            "class C:\n    pass\n"
        ));
        assert!(may_contain_definitions(
            Lang::Python,
            "@dec\nasync def f(): ..."
        ));
        assert!(!may_contain_definitions(Lang::Python, SALAD));
        assert!(!may_contain_definitions(Lang::Python, "x = 1\nprint(x)\n"));
    }

    #[test]
    fn rust_markers() {
        for src in [
            "fn alpha() {}",
            "pub(crate) async fn foo<T: Clone>(x: T) {}",
            "fn foo<T>() {}",
            "struct S;",
            "struct S(i32);",
            "struct S<T> { x: T }",
            "enum E { A, B }",
            "trait T: Clone { fn f(&self); }",
            "impl Foo {}",
            "impl<T> Trait for Type where T: Clone {}",
            "mod foo;",
            "mod foo {}",
            "type A = B;",
            "const X: i32 = 1;",
            "const X = 1;",
            "static mut X: i32 = 0;",
        ] {
            assert!(may_contain_definitions(Lang::Rust, src), "{src}");
        }
        assert!(!may_contain_definitions(Lang::Rust, SALAD));
        assert!(!may_contain_definitions(Lang::Rust, "let x = 1;\n"));
    }

    #[test]
    fn js_markers() {
        for src in [
            "function foo() {}",
            "function* gen() {}",
            "const f = function() {}",
            "const x = 1;",
            "let x;",
            "var x = 1, y = 2;",
            "const { a } = obj;",
            "class C {}",
            "class C extends B {}",
            "export default { foo() {} }",
            "f({ foo() {} })",
            "interface I { x: string }",
            "type T = string;",
            "type T<X> = X[];",
            "enum E { A }",
            "namespace N { export const x = 1; }",
        ] {
            assert!(may_contain_definitions(Lang::JavaScript, src), "{src}");
        }
        assert!(!may_contain_definitions(Lang::JavaScript, SALAD));
        assert!(!may_contain_definitions(
            Lang::JavaScript,
            "x = { a: 1 };\n"
        ));
    }

    #[test]
    fn go_markers() {
        for src in [
            "func foo() {}",
            "func (r R) Foo() {}",
            "func Map[T any](s []T) []T { return s }",
            "type T struct{}",
            "type ( A int\n B string )",
            "var x int",
            "var cfg Config",
            "var s struct { A int }",
            "var s struct{}",
            "var i interface { M() }",
            "var m map[string]int",
            "var f func() int",
            "var f func(a int) string",
            "var buf bytes.Buffer",
            "var db *sql.DB",
            "var x []byte",
            "var x = 1",
            "const x = 1",
            "var ( a int\n b string )",
            // Uppercase type needs a terminator after it.
            "var cfg Config\nvar other int",
            "var cfg Config = load()",
            "var cfg Config // comment",
            "var cfg Config{ A: 1 }",
            "var x Pkg.Type",
            "const c HTTPServer = srv",
        ] {
            assert!(may_contain_definitions(Lang::Go, src), "{src}");
        }
        assert!(!may_contain_definitions(Lang::Go, SALAD));
        // Bare composite type with no opener is not a valid declaration.
        for src in ["var x struct", "var x interface", "var x map", "var x func"] {
            assert!(!may_contain_definitions(Lang::Go, src), "{src}");
        }
        // Uppercase word after the type is word salad, not a declaration.
        // (A bare `const channel TODO` at EOF still passes: the EOF
        // terminator cannot tell it from `var cfg Config`. Tolerable:
        // the corpus leak is mid-line `var|const <name> <UPPER> <word>`.)
        for src in [
            "var cfg Config TODO",
            "const channel TODO router",
            "const parser TODO router",
            "request variable zeta const channel TODO router",
        ] {
            assert!(!may_contain_definitions(Lang::Go, src), "{src}");
        }
    }

    #[test]
    fn java_c_markers() {
        assert!(may_contain_definitions(Lang::Java, "class Foo {}"));
        assert!(may_contain_definitions(Lang::Java, "public interface I {}"));
        assert!(!may_contain_definitions(Lang::Java, SALAD));
        assert!(may_contain_definitions(Lang::C, "int foo() { return 1; }"));
        assert!(may_contain_definitions(Lang::C, "int foo();"));
        assert!(may_contain_definitions(Lang::C, "typedef int X;"));
        assert!(!may_contain_definitions(Lang::C, "struct S { int x; };"));
        assert!(!may_contain_definitions(Lang::C, SALAD));
        assert!(may_contain_definitions(Lang::Cpp, "class C {};"));
        assert!(may_contain_definitions(Lang::Cpp, "void Foo::bar() {}"));
        assert!(may_contain_definitions(Lang::CSharp, "class C {}"));
        assert!(!may_contain_definitions(Lang::CSharp, SALAD));
    }

    #[test]
    fn unfiltered_languages_always_parse() {
        assert!(may_contain_definitions(Lang::Kotlin, SALAD));
        assert!(may_contain_definitions(Lang::Ruby, SALAD));
    }
}
