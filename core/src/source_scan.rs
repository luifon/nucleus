//! ADR-049 S3 fix round (S3-08, DG-4r): the production text of a Rust
//! source file by its parsed structure. Every item marked `#[cfg(test)]`, at
//! any depth (a module, a function, an impl item, an item in a block), is
//! blanked over its exact span; everything else stays as written (line
//! numbers kept). A file that does not parse is an error. Also the list of
//! every Rust source of the workspace's members, which the invariant scans
//! compare with what they scanned.

use std::path::{Path, PathBuf};

use syn::spanned::Spanned;

fn is_test_cfg(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg") && {
            let t = a.meta.require_list().map(|l| l.tokens.to_string()).unwrap_or_default();
            t.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == "test") && !t.contains("not")
        }
    })
}

fn item_attrs(i: &syn::Item) -> &[syn::Attribute] {
    use syn::Item::*;
    match i {
        Const(x) => &x.attrs,
        Enum(x) => &x.attrs,
        ExternCrate(x) => &x.attrs,
        Fn(x) => &x.attrs,
        ForeignMod(x) => &x.attrs,
        Impl(x) => &x.attrs,
        Macro(x) => &x.attrs,
        Mod(x) => &x.attrs,
        Static(x) => &x.attrs,
        Struct(x) => &x.attrs,
        Trait(x) => &x.attrs,
        TraitAlias(x) => &x.attrs,
        Type(x) => &x.attrs,
        Union(x) => &x.attrs,
        Use(x) => &x.attrs,
        _ => &[],
    }
}

struct Collect(Vec<proc_macro2::Span>);

impl<'a> syn::visit::Visit<'a> for Collect {
    fn visit_item(&mut self, i: &'a syn::Item) {
        if is_test_cfg(item_attrs(i)) {
            self.0.push(i.span());
            return;
        }
        syn::visit::visit_item(self, i);
    }
    fn visit_impl_item(&mut self, i: &'a syn::ImplItem) {
        let attrs = match i {
            syn::ImplItem::Fn(f) => &f.attrs,
            syn::ImplItem::Const(c) => &c.attrs,
            syn::ImplItem::Type(t) => &t.attrs,
            _ => return syn::visit::visit_impl_item(self, i),
        };
        if is_test_cfg(attrs) {
            self.0.push(i.span());
            return;
        }
        syn::visit::visit_impl_item(self, i);
    }
}

/// The production text of `text` (test items blanked; lines kept).
pub fn production(text: &str) -> Result<String, String> {
    let f = syn::parse_file(text).map_err(|e| format!("not parsed: {e}"))?;
    let mut c = Collect(Vec::new());
    syn::visit::Visit::visit_file(&mut c, &f);
    // Line starts in bytes; a span's column counts characters.
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let offset = |lc: proc_macro2::LineColumn| -> usize {
        let line_start = starts.get(lc.line.saturating_sub(1)).copied().unwrap_or(text.len());
        let line = &text[line_start..];
        line.char_indices().nth(lc.column).map(|(b, _)| line_start + b).unwrap_or(text.len().min(line_start + line.len()))
    };
    let mut bytes = text.as_bytes().to_vec();
    for s in c.0 {
        let (a, b) = (offset(s.start()), offset(s.end()));
        for x in bytes.iter_mut().take(b).skip(a) {
            if *x != b'\n' {
                *x = b' ';
            }
        }
    }
    // Blanking whole UTF-8 sequences keeps the text valid.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The code of one production line: the part before a `//` comment (a
/// gate named only in a comment does not count).
pub fn code_of(line: &str) -> &str {
    let mut in_str = false;
    let b = line.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'/' if !in_str && b[i + 1] == b'/' => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// Every Rust source file of the workspace's members (from the root
/// `Cargo.toml`), except integration tests (`tests/`), `tests.rs` and
/// `*_tests.rs` files, and build output.
pub fn workspace_sources(root: &Path) -> Vec<PathBuf> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let members: Vec<String> = manifest
        .split("members = [")
        .nth(1)
        .and_then(|r| r.split(']').next())
        .map(|m| m.split(',').map(|x| x.trim().trim_matches('"').to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for m in members {
        let mut stack = vec![root.join(&m)];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if p.is_dir() {
                    if !matches!(name.as_str(), "target" | "tests" | "node_modules" | "benches" | "examples") {
                        stack.push(p);
                    }
                } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test module in the middle of a file is blanked; the code after it
    /// is kept (S3-08, DG-4r).
    #[test]
    fn test_items_are_blanked_and_the_rest_kept() {
        let src = "fn a() { x(); }\n#[cfg(test)]\nmod t { fn b() { Command::new(\"hidden\"); } }\nfn c() { Command::new(\"kept\"); }\nimpl X {\n    #[cfg(test)]\n    fn d() { y(); }\n    fn e() {}\n}\n";
        let p = production(src).unwrap();
        assert!(!p.contains("hidden") && p.contains("kept") && !p.contains("y()") && p.contains("fn e"));
        assert_eq!(p.lines().count(), src.lines().count());
        assert_eq!(code_of("let x = 1; // gate::act("), "let x = 1; ");
        assert_eq!(code_of("let s = \"a // b\";"), "let s = \"a // b\";");
    }
}
