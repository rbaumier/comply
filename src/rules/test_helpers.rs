//! Unified test harness for comply rules.
//!
//! Each rule's backend file implements `RunRule` once; test call sites call
//! `run_rule(&Check, src, "t.ts")` without knowing whether the backend is
//! tree-sitter or OXC.
//!
//! # Entry points
//!
//! - [`run_rule`] — default project + file context, language from path
//! - [`run_rule_with_ctx`] — explicit project + file context
//! - [`run_rule_in_split_module`] — two real files on disk, for a rule that
//!   resolves the Rust module graph
//! - [`run_rule_in_crate`] — one file beside a real `Cargo.toml`, for a rule
//!   that reads the manifest
//! - [`run_oxc_rule_with_toml`] — an oxc rule under a project `comply.toml`
//! - [`run_rule_gated`] — applies the production `applies_to_file` gate
//! - [`run_rule_by_id`] — look up rule by string ID (for integration tests)
//! - [`run_oxc_check_with_config`] — an OXC check under a project `comply.toml`

#![cfg(test)]

use std::path::Path;
use std::path::PathBuf;

use crate::diagnostic::{Diagnostic, Severity};
use crate::files::{Language, SourceFile};
use crate::project::ProjectCtx;
use crate::rules::RuleDef;
use crate::rules::backend::{AstCheck, Backend, CheckCtx, OxcCheck};
use crate::rules::file_ctx::FileCtx;
use crate::rules::meta::RuleMeta;
use oxc_allocator::Allocator;
use oxc_parser::Parser as OxcParser;
use oxc_semantic::SemanticBuilder;

// ── RunRule unified entry points ──────────────────────────────────────

/// Backend-agnostic test-dispatch trait. Each rule's backend file implements
/// this once; test call sites use `run_rule(&Check, src, "t.ts")` without
/// knowing whether the backend is tree-sitter or oxc.
pub trait RunRule: Send + Sync {
    fn meta(&self) -> &'static RuleMeta;
    fn execute_with_ctx(
        &self,
        src: &str,
        path: &Path,
        project: &ProjectCtx,
        file: &FileCtx,
    ) -> Vec<Diagnostic>;
}

/// Internal: run a tree-sitter AstCheck with explicit context.
pub(crate) fn run_ast_check(
    check: &dyn AstCheck,
    src: &str,
    path: &Path,
    project: &ProjectCtx,
    file: &FileCtx,
) -> Vec<Diagnostic> {
    let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
    let mut parser = tree_sitter::Parser::new();
    let Some(tree) = crate::parsing::parse_with_grammar(&mut parser, lang, src.as_bytes()) else {
        return vec![];
    };
    check.check(&CheckCtx::for_test_full(path, src, project, file), &tree)
}

/// Internal: run an OxcCheck with explicit context.
pub(crate) fn run_oxc_check(
    check: &dyn OxcCheck,
    src: &str,
    path: &Path,
    project: &ProjectCtx,
    file: &FileCtx,
) -> Vec<Diagnostic> {
    run_oxc_check_in(check, &CheckCtx::for_test_full(path, src, project, file))
}

/// Run an `OxcCheck` under a project whose `comply.toml` holds `toml`.
#[must_use]
pub fn run_oxc_rule_with_toml(
    check: &dyn OxcCheck,
    src: &str,
    path: impl AsRef<Path>,
    toml: &str,
) -> Vec<Diagnostic> {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("comply.toml"), toml).unwrap();
    let config = crate::config::Config::load_from(dir.path()).unwrap();
    let ctx = CheckCtx {
        config: &config,
        ..CheckCtx::for_test(path.as_ref(), src)
    };
    run_oxc_check_in(check, &ctx)
}

fn run_oxc_check_in(check: &dyn OxcCheck, ctx: &CheckCtx) -> Vec<Diagnostic> {
    crate::oxc_helpers::reset_file_caches();
    let source_type = crate::oxc_helpers::source_type_for_path(ctx.path);
    let allocator = Allocator::default();
    let parse_ret = OxcParser::new(&allocator, ctx.source, source_type).parse();
    let semantic = SemanticBuilder::new().build(&parse_ret.program).semantic;
    let kinds = check.interested_kinds();
    if kinds.is_empty() {
        return check.run_on_semantic(&semantic, ctx);
    }
    let mut diagnostics = Vec::new();
    for node in semantic.nodes().iter() {
        if kinds.contains(&node.kind().ty()) {
            check.run(node, ctx, &semantic, &mut diagnostics);
        }
    }
    diagnostics
}

/// Run an OxcCheck on TypeScript `src` under a project `comply.toml`.
#[must_use]
pub fn run_oxc_check_with_config(
    check: &dyn OxcCheck,
    src: &str,
    comply_toml: &str,
) -> Vec<Diagnostic> {
    let project_dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(project_dir.path().join("comply.toml"), comply_toml).expect("write cfg");
    let config = crate::config::Config::load_from(project_dir.path()).expect("load cfg");
    let path = Path::new("t.ts");
    let ctx = CheckCtx {
        path,
        path_arc: std::sync::Arc::from(path),
        source: src,
        config: &config,
        project: crate::project::default_static_project_ctx(),
        file: crate::rules::file_ctx::default_static_file_ctx(),
        lang: Language::TypeScript,
        memo: Default::default(),
    };
    run_oxc_check_in(check, &ctx)
}

/// Run a rule against `src`, using the language inferred from `path`.
/// Equivalent to the old `run_ts` / `run_oxc_ts` without explicit context.
#[must_use]
pub fn run_rule(check: &dyn RunRule, src: &str, path: impl AsRef<Path>) -> Vec<Diagnostic> {
    check.execute_with_ctx(
        src,
        path.as_ref(),
        crate::project::default_static_project_ctx(),
        crate::rules::file_ctx::default_static_file_ctx(),
    )
}

/// Write both files into a temporary crate, then run `check` on the child file.
/// A rule that resolves the module graph off disk — the visibility gate reads
/// the `mod` statement that declares the child — needs a real two-file layout,
/// which a single in-memory source cannot express. Each argument is a
/// `(path relative to the crate root, source)` pair.
#[must_use]
pub fn run_rule_in_split_module(
    check: &dyn RunRule,
    parent: (&str, &str),
    child: (&str, &str),
) -> Vec<Diagnostic> {
    run_rule_in_module_tree(check, &[parent, child])
}

/// Write every `(path relative to the crate root, source)` pair into a temporary
/// crate, then run `check` on the last one. A rule that walks the `mod` chain
/// from the crate root — the `#[cfg(test)]` gate can sit several files up — needs
/// every link of that chain present on disk, which the two-file
/// [`run_rule_in_split_module`] cannot express.
///
/// # Panics
///
/// Panics when `files` is empty: there is no file to run the rule on.
#[must_use]
pub fn run_rule_in_module_tree(check: &dyn RunRule, files: &[(&str, &str)]) -> Vec<Diagnostic> {
    let dir = tempfile::TempDir::new().unwrap();
    let mut leaf = None;
    for &(rel, src) in files {
        if let Some(dir_rel) = Path::new(rel).parent() {
            std::fs::create_dir_all(dir.path().join(dir_rel)).unwrap();
        }
        let path = dir.path().join(rel);
        std::fs::write(&path, src).unwrap();
        leaf = Some((path, src));
    }
    let (leaf_path, leaf_src) = leaf.expect("at least one file to run the rule on");
    run_rule(check, leaf_src, &leaf_path)
}

/// Manifest of a crate that exports procedural macros only.
pub const PROC_MACRO_CARGO_TOML: &str = "[package]\nname = \"derive-like\"\nversion = \"0.1.0\"\n\
    edition = \"2021\"\n\n[lib]\nproc-macro = true\n";

/// Manifest of a crate with no `[lib]` target, and no `src/lib.rs` beside it.
pub const BINARY_ONLY_CARGO_TOML: &str =
    "[package]\nname = \"cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

/// Manifest of an FFI bridge crate whose only library target is a C dynamic
/// library, so no Rust crate can depend on it.
pub const FFI_BRIDGE_CARGO_TOML: &str = "[package]\nname = \"bridge\"\nversion = \"0.1.0\"\n\
    edition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n";

/// Manifest of a crate shipping both a C dynamic library and an `rlib`: Rust
/// consumers can still depend on it, so it is the negative control for
/// [`FFI_BRIDGE_CARGO_TOML`].
pub const CDYLIB_PLUS_RLIB_CARGO_TOML: &str = "[package]\nname = \"mixed\"\nversion = \"0.1.0\"\n\
    edition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n";

/// Manifest of an ordinary library crate, the negative control for the three above.
pub const LIB_CARGO_TOML: &str = "[package]\nname = \"normal-lib\"\nversion = \"0.1.0\"\n\
    edition = \"2021\"\n\n[lib]\nname = \"normal_lib\"\n";

/// Write `source` to `src/x.rs` of a temporary crate carrying `cargo_toml`, then
/// run `check` on it. A rule that reads the manifest — the `proc-macro` and
/// binary-only exemptions do — resolves comply's own manifest instead when the
/// file under test has no crate of its own.
#[must_use]
pub fn run_rule_in_crate(check: &dyn RunRule, cargo_toml: &str, source: &str) -> Vec<Diagnostic> {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), cargo_toml).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let src_path = dir.path().join("src/x.rs");
    std::fs::write(&src_path, source).unwrap();
    run_rule(check, source, &src_path)
}

/// Run a rule with explicit project and file context.
#[must_use]
pub fn run_rule_with_ctx(
    check: &dyn RunRule,
    src: &str,
    path: impl AsRef<Path>,
    project: &ProjectCtx,
    file: &FileCtx,
) -> Vec<Diagnostic> {
    check.execute_with_ctx(src, path.as_ref(), project, file)
}

/// Run a rule on a file written next to a `Cargo.toml`, so manifest-aware
/// guards (e.g. the `proc-macro = true` exemption) resolve the temp crate's
/// manifest via `nearest_cargo_manifest`. Writes `cargo_toml` at the crate
/// root and `source` at `rel_src` (relative to that root), indexes both via
/// `ProjectCtx::for_test_with_files`, and runs `check` on the source file.
#[must_use]
pub fn run_rule_with_cargo(
    check: &dyn RunRule,
    cargo_toml: &str,
    source: &str,
    rel_src: &str,
) -> Vec<Diagnostic> {
    run_rule_in_indexed_files(check, &[("Cargo.toml", cargo_toml), (rel_src, source)])
}

/// Write every `(path relative to the temp root, source)` pair to disk, index
/// them all via `ProjectCtx::for_test_with_files`, then run `check` on the last
/// one. A rule that resolves a symbol across sibling files — a crate-scoped
/// index reading `indexed_paths()`, or the TS/JS `ImportIndex` reading another
/// module's export table — needs them indexed, which [`run_rule_in_module_tree`]
/// (default project context) does not do. Each file's language is inferred from
/// its extension.
///
/// # Panics
///
/// Panics when `files` is empty: there is no file to run the rule on.
#[must_use]
pub fn run_rule_in_indexed_files(check: &dyn RunRule, files: &[(&str, &str)]) -> Vec<Diagnostic> {
    use std::fs;
    use tempfile::TempDir;
    let dir = TempDir::new().expect("tempdir");
    let mut written = Vec::with_capacity(files.len());
    for &(rel, source) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().expect("file parent")).expect("create dir");
        fs::write(&path, source).expect("write file");
        let language = Language::from_path(&path).unwrap_or(Language::Rust);
        written.push((SourceFile { path, language }, source));
    }
    let (leaf, leaf_source) = written
        .last()
        .expect("at least one file to run the rule on");
    let leaf_path = leaf.path.clone();
    let refs: Vec<&SourceFile> = written.iter().map(|(file, _)| file).collect();
    let project = ProjectCtx::for_test_with_files(&refs);
    run_rule_with_ctx(
        check,
        leaf_source,
        &leaf_path,
        &project,
        crate::rules::file_ctx::default_static_file_ctx(),
    )
}

/// Run a rule through the production applicability gate (`applies_to_file`).
/// Returns `[]` when the rule would be skipped for the given path (e.g., when
/// `meta.skip_in_test_dir = true` and the path is inside `__tests__/`).
#[must_use]
pub fn run_rule_gated(check: &dyn RunRule, src: &str, path: impl AsRef<Path>) -> Vec<Diagnostic> {
    let path = path.as_ref();
    let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
    let project = crate::project::default_static_project_ctx();
    let file = FileCtx::build(path, src, lang, project);
    if !check.meta().applies_to_file(&file) {
        return vec![];
    }
    check.execute_with_ctx(src, path, project, &file)
}

/// Run a rule looked up by its string ID. Uses default project + file context.
/// Returns `[]` for backends that don't support in-process dispatch (Oxlint,
/// Clippy, Tsc, Tsgolint, TypeAware).
#[must_use]
pub fn run_rule_by_id(id: &str, src: &str, path: impl AsRef<Path>) -> Vec<Diagnostic> {
    let path = path.as_ref();
    let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
    let rule = crate::rules::all_rule_defs_static()
        .iter()
        .find(|r| r.meta.id == id)
        .unwrap_or_else(|| panic!("rule not found: {id}"));
    let Some((_, backend)) = rule.backends.iter().find(|(l, _)| *l == lang) else {
        return vec![];
    };
    let project = crate::project::default_static_project_ctx();
    let file = crate::rules::file_ctx::default_static_file_ctx();
    match backend {
        Backend::TreeSitter(check) => run_ast_check(check.as_ref(), src, path, project, file),
        Backend::Oxc(check) => run_oxc_check(check.as_ref(), src, path, project, file),
        Backend::Text(check) => check.check(&CheckCtx::for_test(path, src)),
        _ => vec![],
    }
}

/// Lint `source` at `path` through the production engine (prefilters,
/// framework gating, backend dispatch) on a project that reports every
/// framework as present, and keep the diagnostics of rule `id`. The language
/// comes from the path. `nearest_package_json` still reads disk, so a path
/// inside a temp project picks up that project's manifest.
#[must_use]
pub fn engine_diagnostics_of(id: &str, source: &str, path: impl AsRef<Path>) -> Vec<Diagnostic> {
    let path = path.as_ref();
    let language = Language::from_path(path).unwrap_or(Language::TypeScript);
    let mut project = ProjectCtx::empty();
    project.detected_frameworks = crate::frameworks::all();
    crate::engine::lint_in_memory(
        path,
        language,
        source,
        crate::config::default_static_config(),
        Some(&project),
    )
    .into_iter()
    .filter(|d| d.rule_id == id)
    .collect()
}

// ── Retained utility helpers ───────────────────────────────────────────

/// Build a temporary K8s project from in-memory YAML fixtures.
/// Returns `(tempdir, project, paths)` — drop `tempdir` last.
pub fn k8s_project_from_sources(
    sources: &[(&str, &str)],
) -> (tempfile::TempDir, ProjectCtx, Vec<PathBuf>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut paths = Vec::new();
    let mut files = Vec::new();
    for (name, source) in sources {
        let path = dir.path().join(name);
        std::fs::write(&path, source).expect("write yaml fixture");
        paths.push(path.clone());
        files.push(SourceFile {
            path,
            language: Language::Yaml,
        });
    }
    let refs: Vec<&SourceFile> = files.iter().collect();
    let project = ProjectCtx::for_test_with_files(&refs);
    (dir, project, paths)
}

/// Assert a Rust-only rule delegates to exact Clippy lint set.
pub fn assert_clippy_rule(rule: RuleDef, id: &str, severity: Severity, expected_lints: &[&str]) {
    assert_eq!(rule.meta.id, id);
    assert_eq!(rule.meta.severity, severity);
    assert_eq!(rule.backends.len(), expected_lints.len());
    let actual_lints: Vec<&str> = rule
        .backends
        .iter()
        .map(|(language, backend)| {
            assert_eq!(*language, Language::Rust);
            match backend {
                Backend::Clippy { lint } => *lint,
                other => panic!("expected Clippy backend, got {other:?}"),
            }
        })
        .collect();
    assert_eq!(actual_lints, expected_lints);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `run_rule_gated` must honour `skip_in_test_dir`.
    /// A rule with `skip_in_test_dir = true` should return no diagnostics for
    /// paths inside `__tests__/`, while the same rule does fire on normal paths.
    #[test]
    fn run_rule_gated_suppresses_in_test_dir() {
        // tailwind-no-arbitrary-z-index has skip_in_test_dir = true and a TSX backend.
        let src = r#"const X = () => <div className="z-[999]">hi</div>;"#;
        let rule = crate::rules::all_rule_defs_static()
            .iter()
            .find(|r| r.meta.id == "tailwind-no-arbitrary-z-index")
            .expect("rule should exist");
        // Verify the gate: applies_to_file must be false for __tests__/ paths.
        let lang = Language::Tsx;
        let project = crate::project::default_static_project_ctx();
        let test_file = FileCtx::build(
            std::path::Path::new("__tests__/page.tsx"),
            src,
            lang,
            project,
        );
        let normal_file = FileCtx::build(std::path::Path::new("app/page.tsx"), src, lang, project);
        assert!(
            rule.meta.applies_to_file(&normal_file),
            "rule must apply on a normal path"
        );
        assert!(
            !rule.meta.applies_to_file(&test_file),
            "skip_in_test_dir must suppress the rule inside __tests__/"
        );
    }
}
