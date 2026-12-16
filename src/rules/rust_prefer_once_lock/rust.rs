//! rust-prefer-once-lock backend.
//!
//! Matches `lazy_static!` macro invocations and the `once_cell` crate's
//! `Lazy` / `OnceCell` generic type annotations via tree-sitter. `LazyLock` /
//! `OnceLock` from `std::sync` are the supported replacements since Rust 1.70
//! and carry none of the third-party weight.
//!
//! A bare `OnceCell` / `Lazy` is attributed to its import: it is flagged only
//! when the file brings it into scope from `once_cell::sync` / `once_cell::unsync`.
//! `tokio::sync::OnceCell` (async-aware, no synchronous `OnceLock` equivalent),
//! `std::cell::OnceCell`, and any other once-cell type are left alone. A
//! fully-qualified annotation is matched on its path: only `once_cell::...`
//! is flagged. A bare type with no resolvable `once_cell` import is not flagged.
//!
//! ## no_std exemption
//!
//! `std::sync::OnceLock` / `LazyLock` live in `std`, so the suggested
//! replacement does not compile in a `#![no_std]` crate — there `once_cell`
//! (and `lazy_static!`) are the portable fallbacks. Both arms are silenced
//! when the file declares `#![no_std]` itself or its crate root does (the
//! attribute usually lives in `lib.rs`/`main.rs`, not the flagged file).
//!
//! ## MSRV exemption
//!
//! `std::sync::OnceLock` stabilized in Rust 1.70. A crate whose declared
//! `[package].rust-version` (MSRV) is below 1.70 cannot adopt the suggestion,
//! so `once_cell` / `lazy_static!` is the correct choice. Both arms are
//! silenced when the nearest `Cargo.toml` declares an MSRV below 1.70
//! (`rust-version.workspace = true` is resolved against the workspace root).
//! No declared `rust-version` keeps the rule firing (assume a recent toolchain).

use crate::diagnostic::{Diagnostic, Severity};

/// Rust version that stabilized the suggested replacement (`std::sync::OnceLock`).
/// `LazyLock` only arrived in 1.80, but the message offers `OnceLock` too, so
/// 1.70 is the floor below which the whole suggestion is unavailable.
const ONCE_LOCK_STABILIZED: (u32, u32) = (1, 70);

// Every flagged shape spells out `lazy_static` or `once_cell`.
crate::ast_check! { on ["macro_invocation", "generic_type"] prefilter = ["lazy_static", "once_cell"] => |node, source, ctx, diagnostics|
    if !is_flagged_shape(node, source) || std_replacement_unavailable(ctx) {
        return;
    }
    diagnostics.push(Diagnostic::at_node(
        ctx.path,
        &node,
        super::META.id,
        "Use `std::sync::LazyLock` or `OnceLock` (stable since Rust 1.70) instead of `lazy_static!` or `once_cell`.".into(),
        Severity::Error,
    ));
}

/// True for `lazy_static!` or a `once_cell` `Lazy`/`OnceCell` type.
fn is_flagged_shape(node: tree_sitter::Node, source: &[u8]) -> bool {
    if node.kind() == "macro_invocation" {
        return node
            .child_by_field_name("macro")
            .is_some_and(|name| name.utf8_text(source) == Ok("lazy_static"));
    }
    node.child_by_field_name("type")
        .is_some_and(|ty| is_once_cell_type(ty.utf8_text(source).unwrap_or(""), node, source))
}

/// True when the crate cannot use `OnceLock`.
/// Causes: `#![no_std]` file or crate root, or MSRV below 1.70.
fn std_replacement_unavailable(ctx: &crate::rules::backend::CheckCtx) -> bool {
    crate::project::source_declares_no_std(ctx.source)
        || ctx.project.crate_root_is_no_std(ctx.path)
        || ctx
            .project
            .nearest_cargo_manifest(ctx.path)
            .is_some_and(|m| m.rust_version().is_below(ONCE_LOCK_STABILIZED.0, ONCE_LOCK_STABILIZED.1))
}

/// True when `type_text` (the `type` child of a `generic_type`) denotes the
/// `once_cell` crate's `Lazy` / `OnceCell`.
///
/// A fully-qualified path is matched on its crate root: only `once_cell::…`
/// counts (so `tokio::sync::OnceCell` / `std::cell::OnceCell` are excluded).
/// A bare `Lazy` / `OnceCell` is resolved against the file's `use`
/// declarations: it counts only when imported from `once_cell`. A bare type
/// with no resolvable `once_cell` import is not flagged.
fn is_once_cell_type(type_text: &str, node: tree_sitter::Node, source: &[u8]) -> bool {
    if type_text.contains("::") {
        return is_once_cell_path(type_text);
    }
    if type_text != "Lazy" && type_text != "OnceCell" {
        return false;
    }
    bare_type_imported_from_once_cell(type_text, node, source)
}

/// True for a fully-qualified `once_cell` path: `once_cell::sync::OnceCell`,
/// `once_cell::unsync::Lazy`, etc. The crate root is the first segment.
fn is_once_cell_path(path: &str) -> bool {
    let leaf = path.rsplit("::").next().unwrap_or("");
    if leaf != "Lazy" && leaf != "OnceCell" {
        return false;
    }
    path.split("::").next() == Some("once_cell")
}

/// Resolve a bare `Lazy` / `OnceCell` against the file's `use` declarations.
/// Returns true only when some `use` brings that identifier into scope from
/// the `once_cell` crate.
fn bare_type_imported_from_once_cell(name: &str, node: tree_sitter::Node, source: &[u8]) -> bool {
    let mut root = node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    find_once_cell_import(root, name, source)
}

fn find_once_cell_import(node: tree_sitter::Node, name: &str, source: &[u8]) -> bool {
    if node.kind() == "use_declaration"
        && let Ok(text) = node.utf8_text(source)
        && use_imports_name_from_once_cell(text, name)
    {
        return true;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if find_once_cell_import(child, name, source) {
            return true;
        }
    }
    false
}

/// True when a `use` declaration's text imports `name` (`OnceCell` / `Lazy`)
/// from the `once_cell` crate.
///
/// Handles single (`use once_cell::sync::OnceCell;`) and grouped
/// (`use once_cell::sync::{Lazy, OnceCell};`) imports. The crate root must be
/// `once_cell`; the imported leaf (or a member of the grouped list) must be
/// `name`. Aliased imports (`as`) rebind to a different identifier, so the
/// bare `name` no longer refers to them — they are not matched.
fn use_imports_name_from_once_cell(use_text: &str, name: &str) -> bool {
    let path = match strip_use_prefix(use_text) {
        Some(p) => p,
        None => return false,
    };
    if path.split("::").next() != Some("once_cell") {
        return false;
    }
    match path.split_once('{') {
        Some((_, group)) => group
            .trim_end_matches(['}', ';'])
            .split(',')
            .any(|member| member.rsplit("::").next().unwrap_or("").trim() == name),
        None => {
            // Single import: leaf is the last `::` segment. An `as` alias
            // rebinds, so the bare `name` no longer refers to this import.
            if path.contains(" as ") {
                return false;
            }
            path.rsplit("::").next().unwrap_or("").trim() == name
        }
    }
}

/// Strip a leading `pub`/`pub(...)` and `use`, plus a trailing `;`, returning
/// the import path (`once_cell::sync::OnceCell`). `None` if not a `use`.
fn strip_use_prefix(use_text: &str) -> Option<&str> {
    let trimmed = use_text.trim_start();
    let after_pub = trimmed
        .strip_prefix("pub(crate)")
        .or_else(|| trimmed.strip_prefix("pub(super)"))
        .or_else(|| trimmed.strip_prefix("pub"))
        .unwrap_or(trimmed)
        .trim_start();
    let rest = after_pub.strip_prefix("use")?;
    Some(rest.trim().trim_end_matches(';').trim())
}


#[cfg(test)]
impl crate::rules::test_helpers::RunRule for Check {
    fn meta(&self) -> &'static crate::rules::meta::RuleMeta {
        &super::META
    }
    fn execute_with_ctx(
        &self,
        src: &str,
        path: &std::path::Path,
        project: &crate::project::ProjectCtx,
        file: &crate::rules::file_ctx::FileCtx,
    ) -> Vec<crate::diagnostic::Diagnostic> {
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}
#[cfg(test)]
mod tests {
    use super::Check;
    use crate::diagnostic::Diagnostic;
    use std::fs;
    use tempfile::TempDir;

    fn run(s: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, s, "t.rs")
    }

    /// Build a crate on disk so the `no_std` exemption resolves against real
    /// files: `Cargo.toml`, a crate root (`src/lib.rs`), and `src/foo.rs`
    /// holding the source under test. The rule runs on `foo.rs`.
    fn run_in_crate(crate_root: &str, foo_src: &str) -> Vec<Diagnostic> {
        run_with_manifest(
            "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            crate_root,
            foo_src,
        )
    }

    /// Like [`run_in_crate`] but with a caller-supplied `Cargo.toml`, so the
    /// MSRV gate resolves a real `[package].rust-version` from disk via
    /// `ProjectCtx::nearest_cargo_manifest`.
    fn run_with_manifest(cargo_toml: &str, crate_root: &str, foo_src: &str) -> Vec<Diagnostic> {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Cargo.toml"), cargo_toml).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), crate_root).unwrap();
        let foo_path = dir.path().join("src/foo.rs");
        fs::write(&foo_path, foo_src).unwrap();
        crate::rules::test_helpers::run_rule(&Check, foo_src, &foo_path)
    }

    #[test]
    fn flags_lazy_static_macro() {
        assert_eq!(
            run("lazy_static! { static ref FOO: String = String::new(); }").len(),
            1
        );
    }

    #[test]
    fn flags_once_cell_lazy() {
        assert_eq!(run("static FOO: once_cell::sync::Lazy<String> = once_cell::sync::Lazy::new(|| compute());").len(), 1);
    }

    #[test]
    fn allows_std_once_lock() {
        assert!(
            run("static FOO: std::sync::OnceLock<String> = std::sync::OnceLock::new();").is_empty()
        );
    }

    #[test]
    fn allows_lazy_lock() {
        assert!(
            run(
                "static FOO: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| compute());"
            )
            .is_empty()
        );
    }

    // ── Import-origin regression tests (Closes #1446) ───────────────────

    /// #1446: `tokio::sync::OnceCell` is async-aware and has no synchronous
    /// `std::sync::OnceLock` equivalent — a bare `OnceCell` imported from
    /// tokio must not be flagged.
    #[test]
    fn allows_tokio_once_cell_via_use() {
        let src = "use tokio::sync::OnceCell;\nstatic ONCE: OnceCell<u32> = OnceCell::const_new();";
        assert!(run(src).is_empty(), "{:?}", run(src));
    }

    /// #1446: fully-qualified `tokio::sync::OnceCell` must not be flagged.
    #[test]
    fn allows_tokio_once_cell_fully_qualified() {
        let src = "static ONCE: tokio::sync::OnceCell<u32> = tokio::sync::OnceCell::const_new();";
        assert!(run(src).is_empty(), "{:?}", run(src));
    }

    /// A bare `OnceCell` imported from `std::cell` is std's, not once_cell's.
    #[test]
    fn allows_std_cell_once_cell_via_use() {
        let src = "use std::cell::OnceCell;\nfn f() { let c: OnceCell<u32> = OnceCell::new(); }";
        assert!(run(src).is_empty(), "{:?}", run(src));
    }

    /// A bare `OnceCell` with no resolvable import is not flagged (avoid FP).
    #[test]
    fn allows_bare_once_cell_without_import() {
        let src = "fn f() { let c: OnceCell<u32> = OnceCell::new(); }";
        assert!(run(src).is_empty(), "{:?}", run(src));
    }

    // ── Negative-space guards: the once_cell crate STILL fires ──────────

    /// A bare `OnceCell` imported from `once_cell::sync` is once_cell's → flag.
    #[test]
    fn still_flags_once_cell_via_use() {
        let src = "use once_cell::sync::OnceCell;\nstatic FOO: OnceCell<u32> = OnceCell::new();";
        assert_eq!(run(src).len(), 1, "{:?}", run(src));
    }

    /// `once_cell::unsync::OnceCell` imported bare is once_cell's → flag.
    #[test]
    fn still_flags_once_cell_unsync_via_use() {
        let src = "use once_cell::unsync::OnceCell;\nfn f() { let c: OnceCell<u32> = OnceCell::new(); }";
        assert_eq!(run(src).len(), 1, "{:?}", run(src));
    }

    /// Grouped `once_cell` import brings the type in → flag.
    #[test]
    fn still_flags_once_cell_via_grouped_use() {
        let src = "use once_cell::sync::{Lazy, OnceCell};\nstatic FOO: OnceCell<u32> = OnceCell::new();";
        assert_eq!(run(src).len(), 1, "{:?}", run(src));
    }

    /// Fully-qualified `once_cell::sync::OnceCell` → flag.
    #[test]
    fn still_flags_once_cell_once_cell_fully_qualified() {
        let src = "static FOO: once_cell::sync::OnceCell<u32> = once_cell::sync::OnceCell::new();";
        assert_eq!(run(src).len(), 1, "{:?}", run(src));
    }

    /// `lazy_static!` is genuinely replaceable and stays flagged regardless of
    /// any `OnceCell` import in the same file.
    #[test]
    fn still_flags_lazy_static_alongside_tokio_use() {
        let src = "use tokio::sync::OnceCell;\nlazy_static! { static ref FOO: String = String::new(); }";
        assert_eq!(run(src).len(), 1, "{:?}", run(src));
    }

    // ── no_std exemption regression tests (Closes #3989) ────────────────

    /// #3989: in a `#![no_std]` crate, `std::sync::OnceLock`/`LazyLock` are
    /// unavailable, so `once_cell` is the correct portable replacement. The
    /// crate root (`lib.rs`) declares `#![no_std]` even though the flagged file
    /// (`foo.rs`) does not — mirrors the wgpu-core `pool.rs` example.
    #[test]
    fn allows_once_cell_when_crate_root_is_no_std() {
        let src = "use once_cell::sync::OnceCell;\nstatic FOO: OnceCell<u32> = OnceCell::new();";
        assert!(
            run_in_crate("#![no_std]\n", src).is_empty(),
            "must not suggest std OnceLock in a #![no_std] crate"
        );
    }

    /// #3989: the conditional `#![cfg_attr(not(feature = "std"), no_std)]` form
    /// in the crate root — a crate that is structurally no_std-first.
    #[test]
    fn allows_once_cell_when_crate_root_is_conditionally_no_std() {
        let src = "use once_cell::sync::OnceCell;\nstatic FOO: OnceCell<u32> = OnceCell::new();";
        assert!(
            run_in_crate("#![cfg_attr(not(feature = \"std\"), no_std)]\n", src).is_empty(),
            "must not suggest std OnceLock under #![cfg_attr(..., no_std)]"
        );
    }

    /// #3989: the flagged file itself declares `#![no_std]`.
    #[test]
    fn allows_once_cell_in_no_std_source() {
        let src = "#![no_std]\nstatic FOO: once_cell::sync::OnceCell<u32> = once_cell::sync::OnceCell::new();";
        assert!(run(src).is_empty(), "{:?}", run(src));
    }

    /// #3989: `lazy_static!` is also a common no_std fallback — silence it too
    /// when the crate root is `#![no_std]`.
    #[test]
    fn allows_lazy_static_when_crate_root_is_no_std() {
        let src = "lazy_static! { static ref FOO: String = String::new(); }";
        assert!(
            run_in_crate("#![no_std]\n", src).is_empty(),
            "must not flag lazy_static! in a #![no_std] crate"
        );
    }

    /// #3989 negative space: a plain `std` crate root keeps firing — the
    /// remediation is valid there, so no over-suppression.
    #[test]
    fn still_flags_once_cell_when_crate_root_is_std() {
        let src = "use once_cell::sync::OnceCell;\nstatic FOO: OnceCell<u32> = OnceCell::new();";
        assert_eq!(
            run_in_crate("fn main() {}\n", src).len(),
            1,
            "must keep flagging once_cell in ordinary std crates"
        );
    }

    /// #3989 negative space: `lazy_static!` in a std crate stays flagged.
    #[test]
    fn still_flags_lazy_static_when_crate_root_is_std() {
        let src = "lazy_static! { static ref FOO: String = String::new(); }";
        assert_eq!(
            run_in_crate("fn main() {}\n", src).len(),
            1,
            "must keep flagging lazy_static! in ordinary std crates"
        );
    }

    /// #3989 negative space: the substring `no_std` in a comment/identifier
    /// must NOT silence the rule — only a real `#![no_std]` inner attribute or a
    /// no_std crate root exempts it. Guards against the over-suppression of a
    /// raw substring match (the file declares no `#![...]` attribute here).
    #[test]
    fn still_flags_once_cell_when_no_std_only_in_comment() {
        let src = "// also works in no_std environments\nstatic FOO: once_cell::sync::Lazy<String> = once_cell::sync::Lazy::new(|| compute());";
        assert_eq!(run(src).len(), 1, "{:?}", run(src));
    }

    // ── MSRV exemption regression tests (Closes #5166) ──────────────────

    const ONCE_CELL_SRC: &str =
        "use once_cell::sync::Lazy;\nstatic FOO: Lazy<String> = Lazy::new(|| compute());";

    fn cargo_toml_with_msrv(msrv: &str) -> String {
        format!("[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version = \"{msrv}\"\n")
    }

    /// #5166: a crate with `rust-version = "1.66.0"` (insta's MSRV) cannot use
    /// `std::sync::OnceLock` (stable 1.70), so `once_cell` is correct → no flag.
    #[test]
    fn allows_once_cell_when_msrv_below_once_lock() {
        assert!(
            run_with_manifest(&cargo_toml_with_msrv("1.66.0"), "fn main() {}\n", ONCE_CELL_SRC)
                .is_empty(),
            "must not suggest std OnceLock when MSRV is below 1.70"
        );
    }

    /// #5166: `lazy_static!` is also a sub-1.70 fallback — silence it too.
    #[test]
    fn allows_lazy_static_when_msrv_below_once_lock() {
        let src = "lazy_static! { static ref FOO: String = String::new(); }";
        assert!(
            run_with_manifest(&cargo_toml_with_msrv("1.66"), "fn main() {}\n", src).is_empty(),
            "must not flag lazy_static! when MSRV is below 1.70"
        );
    }

    /// #5166: numeric comparison — `1.69` < `1.70` (must not lexically compare
    /// "1.7" vs "1.69"). MSRV just below the floor is still exempt.
    #[test]
    fn allows_once_cell_when_msrv_is_1_69() {
        assert!(
            run_with_manifest(&cargo_toml_with_msrv("1.69"), "fn main() {}\n", ONCE_CELL_SRC)
                .is_empty(),
            "1.69 < 1.70 must exempt"
        );
    }

    /// #5166 negative space: MSRV exactly 1.70 permits `OnceLock` → still flags.
    #[test]
    fn still_flags_once_cell_when_msrv_is_1_70() {
        assert_eq!(
            run_with_manifest(&cargo_toml_with_msrv("1.70"), "fn main() {}\n", ONCE_CELL_SRC).len(),
            1,
            "MSRV 1.70 permits OnceLock — must keep flagging"
        );
    }

    /// #5166 negative space: MSRV 1.80 permits both `OnceLock` and `LazyLock`.
    #[test]
    fn still_flags_once_cell_when_msrv_is_1_80() {
        assert_eq!(
            run_with_manifest(&cargo_toml_with_msrv("1.80"), "fn main() {}\n", ONCE_CELL_SRC).len(),
            1,
            "MSRV 1.80 permits OnceLock and LazyLock — must keep flagging"
        );
    }

    /// #5166 negative space: no `rust-version` keeps the rule firing (assume a
    /// recent toolchain).
    #[test]
    fn still_flags_once_cell_when_msrv_unspecified() {
        assert_eq!(
            run_in_crate("fn main() {}\n", ONCE_CELL_SRC).len(),
            1,
            "no rust-version must keep flagging"
        );
    }

    /// #5166: workspace-inherited MSRV (`rust-version.workspace = true`) below
    /// 1.70 must resolve against the workspace root and exempt the crate.
    #[test]
    fn allows_once_cell_when_workspace_msrv_below_once_lock() {
        let dir = TempDir::new().unwrap();
        // Workspace root declares the MSRV.
        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/c\"]\n\n[workspace.package]\nrust-version = \"1.66.0\"\n",
        )
        .unwrap();
        let member = dir.path().join("crates/c");
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version.workspace = true\n",
        )
        .unwrap();
        fs::write(member.join("src/lib.rs"), "fn main() {}\n").unwrap();
        let foo_path = member.join("src/foo.rs");
        fs::write(&foo_path, ONCE_CELL_SRC).unwrap();
        assert!(
            crate::rules::test_helpers::run_rule(&Check, ONCE_CELL_SRC, &foo_path).is_empty(),
            "workspace-inherited MSRV below 1.70 must exempt"
        );
    }

    // Tests bypass the engine prefilter. Pin its soundness here.
    #[test]
    fn prefilter_covers_flagged_shapes() {
        use crate::rules::backend::AstCheck;
        let tokens = Check.prefilter().expect("rule defines a prefilter");
        let flagged = [
            "lazy_static! { static ref FOO: String = String::new(); }",
            "static FOO: once_cell::sync::Lazy<String> = once_cell::sync::Lazy::new(String::new);",
            "use once_cell::sync::OnceCell;\nfn f() { let c: OnceCell<u32> = OnceCell::new(); }",
            "use once_cell::sync::{Lazy, OnceCell};\nfn f() { let c: OnceCell<u32> = OnceCell::new(); }",
            "use once_cell::unsync::OnceCell;\nfn f() { let c: OnceCell<u32> = OnceCell::new(); }",
        ];
        for src in flagged {
            assert!(!run(src).is_empty(), "fixture must be flagged: {src}");
            assert!(
                tokens.iter().any(|token| src.contains(token)),
                "prefilter would skip a flagged file: {src}"
            );
        }
    }

    #[test]
    fn gates_apply_only_to_flagged_nodes() {
        let src = "fn f(v: Vec<Option<u8>>) -> Option<Vec<u8>> { None }\n\
                   lazy_static! { static ref FOO: Vec<u8> = Vec::new(); }\n";
        assert_eq!(run_in_crate("fn main() {}\n", src).len(), 1, "std crate flags only lazy_static!");
        assert!(run_in_crate("#![no_std]\n", src).is_empty(), "no_std crate root exempts");
    }
}
