//! Backend enum — how a rule is enforced for a given language.
//!
//! A rule can be enforced several different ways per language:
//! - **TreeSitter**: in-process AST walk via a tree-sitter grammar. Maximum
//!   control, zero-subprocess latency, works for any language comply bundles
//!   a grammar for.
//! - **Text**: plain-text / regex / filesystem check. No AST needed — used
//!   for line counts, TODO scans, filename conventions. // comply-ignore: todo-needs-issue-link — mention, not marker.
//! - **Oxlint**: delegation to an oxlint rule. Comply registers the oxlint
//!   rule-id in the runtime-generated oxlintrc, then remaps the resulting
//!   diagnostic's rule-id + message back to our RuleMeta. From the user's
//!   perspective the rule belongs to comply.
//! - **Clippy** (v2): delegation to a clippy lint, same remap pattern.
//! - **Tsc** (v1.2): shell out to `tsc --noEmit`, filter diagnostics by error
//!   code. Used for type-aware rules.
//!
//! The engine picks the backend for `(rule, language)` and invokes it once
//! per file. TreeSitter and Text backends produce diagnostics directly;
//! Oxlint/Clippy/Tsc backends don't produce anything at check-time — instead
//! they contribute their rule-id to the generated config for the external
//! tool, and their diagnostics are remapped post-hoc.

use crate::config::Config;
#[cfg(test)]
use crate::config::default_static_config;
use crate::diagnostic::Diagnostic;
use crate::files::Language;
use crate::project::ProjectCtx;
use crate::rules::file_ctx::FileCtx;
use crate::rules::rust_helpers::{RustImplItems, RustTestScopes};
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// Post-filter for a delegated rule's false-positive narrowing logic.
///
/// Implemented by rule-specific structs and attached to `Backend::Oxlint` /
/// `Backend::Tsgolint` variants. The dispatcher in `crate::oxlint` calls
/// `keep_with_project()` once per diagnostic; returning `false` drops the
/// diagnostic.
///
/// `source` is the full text of the file the diagnostic points to, loaded at
/// most once per file per `lint_files()` call. Rules that only need the path
/// or the diagnostic message can ignore `source`.
pub trait PostFilter: Send + Sync {
    fn keep(&self, diag: &Diagnostic, source: Option<&str>) -> bool;

    /// Project-aware variant. The default delegates to [`keep`], so filters
    /// that only need the path/source override nothing. Filters that need
    /// parsed-manifest context (e.g. the nearest `package.json`'s `bin` field)
    /// override this instead and read it from `project`.
    ///
    /// [`keep`]: PostFilter::keep
    fn keep_with_project(
        &self,
        diag: &Diagnostic,
        source: Option<&str>,
        project: &ProjectCtx,
    ) -> bool {
        let _ = project;
        self.keep(diag, source)
    }
}

/// Read-only context handed to in-process check implementations.
///
/// `config` carries the resolved per-project configuration (thresholds,
/// overrides). `project` exposes parsed manifests and framework detection
/// loaded once per run. `file` exposes per-file directives, RSC classification
/// and path-segment flags built per file in `dispatch_backends`.
///
/// `path_arc` is the same path as `path`, but reference-counted so rules can
/// hand it to `Diagnostic` without per-diagnostic `to_path_buf()` allocation.
/// The Arc is built once per file in `dispatch_with_lang`.
///
/// `memo` holds lazy per-file analyses.
/// It never outlives the `source` it reads.
#[derive(Debug)]
pub struct CheckCtx<'a> {
    pub path: &'a Path,
    pub path_arc: Arc<Path>,
    pub source: &'a str,
    pub config: &'a Config,
    pub project: &'a ProjectCtx,
    pub file: &'a FileCtx,
    pub lang: Language,
    pub memo: FileMemo,
}

/// Per-file answers memoized for one [`CheckCtx`].
/// The context borrows its source.
/// So a memo cannot outlive or mismatch that source.
#[derive(Debug, Default)]
pub struct FileMemo {
    rust_test_scopes: OnceLock<RustTestScopes>,
    rust_impl_items: OnceLock<RustImplItems>,
}

impl<'a> CheckCtx<'a> {
    /// The test-gated scopes of this file's Rust tree.
    /// The first call collects them from the tree of `node`.
    /// `node` must come from a parse of `self.source`.
    pub fn rust_test_scopes(&self, node: tree_sitter::Node) -> &RustTestScopes {
        self.memo
            .rust_test_scopes
            .get_or_init(|| RustTestScopes::collect(node, self.source.as_bytes()))
    }

    /// Every `impl_item` of this file's Rust tree.
    /// The first call collects them from the tree of `node`.
    /// `node` must come from a parse of `self.source`: the items hold byte
    /// ranges into it.
    pub fn rust_impl_items(&self, node: tree_sitter::Node) -> &RustImplItems {
        self.memo
            .rust_impl_items
            .get_or_init(|| RustImplItems::collect(node))
    }

    /// Memoized `self.source.contains(needle)` — see
    /// [`crate::oxc_helpers::source_contains`]. Use this instead of
    /// `self.source.contains(...)` inside per-node `OxcCheck::run` to avoid
    /// O(n²) on large files (the guard is file-constant but `run` is per-node).
    pub fn source_contains(&self, needle: &str) -> bool {
        crate::oxc_helpers::source_contains(self.source, needle)
    }
}

impl<'a> CheckCtx<'a> {
    /// Convenience constructor for unit tests. Uses the process-wide default
    /// config and empty `ProjectCtx` / `FileCtx` so rules that don't rely on
    /// project context pay nothing. Rules that *do* walk the filesystem via
    /// `ctx.project.nearest_*(path)` still work — the accessors walk disk
    /// themselves, they don't require a pre-loaded root.
    #[cfg(test)]
    pub fn for_test(path: &'a Path, source: &'a str) -> Self {
        let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
        Self {
            path,
            path_arc: Arc::from(path),
            source,
            config: default_static_config(),
            project: crate::project::default_static_project_ctx(),
            file: crate::rules::file_ctx::default_static_file_ctx(),
            lang,
            memo: FileMemo::default(),
        }
    }

    /// Same as `for_test` but with a caller-owned `ProjectCtx`. Use when a
    /// test needs to exercise framework-aware code paths (RSC detection,
    /// framework-scoped rules).
    #[cfg(test)]
    #[allow(dead_code)] // Chantier #2+ rules adopt this as they migrate.
    pub fn for_test_with_project(path: &'a Path, source: &'a str, project: &'a ProjectCtx) -> Self {
        let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
        Self {
            path,
            path_arc: Arc::from(path),
            source,
            config: default_static_config(),
            project,
            file: crate::rules::file_ctx::default_static_file_ctx(),
            lang,
            memo: FileMemo::default(),
        }
    }

    /// Same as `for_test` but with a caller-owned `FileCtx`. Use when a rule
    /// consumes `ctx.file.*` (RSC classification, directives, path segments).
    #[cfg(test)]
    pub fn for_test_with_file(
        path: &'a Path,
        source: &'a str,
        file: &'a crate::rules::file_ctx::FileCtx,
    ) -> Self {
        let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
        Self {
            path,
            path_arc: Arc::from(path),
            source,
            config: default_static_config(),
            project: crate::project::default_static_project_ctx(),
            file,
            lang,
            memo: Default::default(),
        }
    }

    /// Full-control variant for tests that need both a custom `ProjectCtx`
    /// and a custom `FileCtx`.
    #[cfg(test)]
    pub fn for_test_full(
        path: &'a Path,
        source: &'a str,
        project: &'a ProjectCtx,
        file: &'a crate::rules::file_ctx::FileCtx,
    ) -> Self {
        let lang = Language::from_path(path).unwrap_or(Language::TypeScript);
        Self {
            path,
            path_arc: Arc::from(path),
            source,
            config: default_static_config(),
            project,
            file,
            lang,
            memo: Default::default(),
        }
    }
}

/// Tree-sitter AST check. Rules implement either `check` (legacy full walk)
/// or `interested_kinds` + `visit_node` (multiplexed single walk).
pub trait AstCheck: Send + Sync {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// Optional list of literal substrings the rule needs in the source.
    ///
    /// When `Some(&[...])` the engine builds SIMD-accelerated searchers
    /// at startup and skips the rule on files where none match.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// Same as `prefilter`, matched ASCII-case-insensitively — for keywords
    /// the rule itself matches case-insensitively (SQL). A file passes when it
    /// contains any literal of either list.
    fn prefilter_ascii_case_insensitive(&self) -> Option<&'static [&'static str]> {
        None
    }

    // State must be 'static owned data — no Node<'tree> or &str into source.
    fn create_state(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        state: Option<&mut dyn std::any::Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let _ = (node, ctx, state, diagnostics);
    }

    fn finish(
        &self,
        ctx: &CheckCtx,
        state: Option<Box<dyn std::any::Any>>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let _ = (ctx, state, diagnostics);
    }

    fn check(&self, ctx: &CheckCtx, tree: &tree_sitter::Tree) -> Vec<Diagnostic> {
        if let Some(kinds) = self.interested_kinds() {
            let mut state = self.create_state();
            let mut diagnostics = Vec::new();
            crate::rules::walker::walk_tree(tree, |node| {
                if kinds.contains(&node.kind()) {
                    self.visit_node(node, ctx, state.as_deref_mut(), &mut diagnostics);
                }
            });
            self.finish(ctx, state, &mut diagnostics);
            return diagnostics;
        }
        Vec::new()
    }
}

/// Re-export so rules don't need to depend on oxc_ast directly.
pub use oxc_ast::AstKind;
pub use oxc_ast::AstType;

/// oxc-based AST check. Rules implement either `run` (per-node dispatch
/// via `interested_kinds`) or `run_on_semantic` (full-program analysis).
///
/// Unlike `AstCheck`, there is no `create_state`/`finish` lifecycle.
/// `AstNodes` iteration is linear — stateful rules use `run_on_semantic`.
pub trait OxcCheck: Send + Sync {
    /// Which `AstType` variants this rule cares about. The engine builds
    /// a dispatch table from these — only matching nodes are passed to
    /// `run`. `AstType` is `#[repr(u8)]` so lookup is O(1).
    ///
    /// Return an empty slice to opt out of per-node dispatch (use
    /// `run_on_semantic` instead).
    fn interested_kinds(&self) -> &'static [AstType] {
        &[]
    }

    /// Optional SIMD prefilter — same semantics as `AstCheck::prefilter`.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// Called once per matching `AstNode`. Most rules implement this.
    fn run<'a>(
        &self,
        _node: &oxc_semantic::AstNode<'a>,
        _ctx: &CheckCtx,
        _semantic: &'a oxc_semantic::Semantic<'a>,
        _diagnostics: &mut Vec<Diagnostic>,
    ) {
    }

    /// Called once per file with the full `Semantic`. Use for rules that
    /// need cross-node analysis (scope walking, symbol enumeration).
    /// Default: no-op.
    fn run_on_semantic<'a>(
        &self,
        _semantic: &'a oxc_semantic::Semantic<'a>,
        _ctx: &CheckCtx,
    ) -> Vec<Diagnostic> {
        Vec::new()
    }
}

/// A text-only check — no AST needed.
pub trait TextCheck: Send + Sync {
    /// Optional list of literal substrings the rule needs in the source.
    ///
    /// Same semantics as `AstCheck::prefilter`: when `Some(&[...])` the
    /// engine skips the check on files whose source contains none of the
    /// literals. Default `None` means "always run".
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        None
    }

    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic>;
}

/// How a rule is enforced for one language.
///
/// `Debug` is hand-written below rather than derived: the `TreeSitter`
/// and `Text` variants carry `Box<dyn AstCheck>` / `Box<dyn TextCheck>`
/// trait objects, and adding `Debug` to those traits would force every
/// concrete check struct to implement Debug AND thread the bound through
/// the trait surface. The manual impl labels the variant and elides the
/// inner check, which is enough for diagnostics + assert messages.
#[non_exhaustive]
#[allow(dead_code)] // Oxlint/Clippy/Tsc variants land in later steps.
pub enum Backend {
    /// In-process tree-sitter AST walk.
    TreeSitter(Box<dyn AstCheck>),
    /// Plain-text / regex / filesystem check.
    Text(Box<dyn TextCheck>),
    /// Delegate to an oxlint rule. Comply enables the rule in the generated
    /// oxlintrc and remaps oxlint's diagnostic back to our RuleMeta.
    Oxlint {
        rule: &'static str,
        post_filter: Option<Arc<dyn PostFilter>>,
    },
    /// (v2) Delegate to a clippy lint — same remap pattern as Oxlint.
    Clippy { lint: &'static str },
    /// (v1.2) Shell out to `tsc --noEmit` and filter by diagnostic code.
    Tsc { codes: &'static [u32] },
    /// Delegate to a tsgolint rule (type-aware linting via typescript-go).
    /// Runs only while the rule is enabled for the project.
    Tsgolint {
        rule: &'static str,
        post_filter: Option<Arc<dyn PostFilter>>,
    },
    /// A custom type-aware rule executed by comply's own typescript-go
    /// sidecar (not a typescript-eslint rule). The rule id in `RuleMeta`
    /// selects the implementation in `crate::typeaware`. Runs only while the
    /// rule is enabled for the project.
    TypeAware,
    /// In-process oxc AST walk — native Rust, no FFI.
    Oxc(Box<dyn OxcCheck>),
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TreeSitter(_) => f.write_str("Backend::TreeSitter(<dyn AstCheck>)"),
            Self::Text(_) => f.write_str("Backend::Text(<dyn TextCheck>)"),
            Self::Oxlint { rule, .. } => write!(f, "Backend::Oxlint {{ rule: {rule:?} }}"),
            Self::Clippy { lint } => write!(f, "Backend::Clippy {{ lint: {lint:?} }}"),
            Self::Tsc { codes } => write!(f, "Backend::Tsc {{ codes: {codes:?} }}"),
            Self::Tsgolint { rule, .. } => write!(f, "Backend::Tsgolint {{ rule: {rule:?} }}"),
            Self::TypeAware => f.write_str("Backend::TypeAware"),
            Self::Oxc(_) => f.write_str("Backend::Oxc(<dyn OxcCheck>)"),
        }
    }
}

#[cfg(test)]
mod backend_tests {
    use super::*;

    struct DefaultAst;
    impl AstCheck for DefaultAst {}

    struct DefaultText;
    impl TextCheck for DefaultText {
        fn check(&self, _ctx: &CheckCtx) -> Vec<Diagnostic> {
            Vec::new()
        }
    }

    struct AstWithPrefilter;
    impl AstCheck for AstWithPrefilter {
        fn prefilter(&self) -> Option<&'static [&'static str]> {
            Some(&["foo", "bar"])
        }
    }

    #[test]
    fn ast_check_default_prefilter_is_none() {
        assert!(DefaultAst.prefilter().is_none());
    }

    #[test]
    fn ast_check_default_prefilter_ascii_case_insensitive_is_none() {
        assert!(DefaultAst.prefilter_ascii_case_insensitive().is_none());
    }

    #[test]
    fn text_check_default_prefilter_is_none() {
        assert!(DefaultText.prefilter().is_none());
    }

    #[test]
    fn ast_check_can_override_prefilter() {
        assert_eq!(AstWithPrefilter.prefilter(), Some(&["foo", "bar"][..]));
    }

    struct DefaultOxc;
    impl OxcCheck for DefaultOxc {}

    #[test]
    fn oxc_check_default_prefilter_is_none() {
        assert!(DefaultOxc.prefilter().is_none());
    }

    #[test]
    fn oxc_check_default_interested_kinds_empty() {
        assert!(DefaultOxc.interested_kinds().is_empty());
    }
}
