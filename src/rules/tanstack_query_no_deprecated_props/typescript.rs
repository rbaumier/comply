//! tanstack-query-no-deprecated-props backend — flag v4-era props and names
//! removed or renamed in v5.
//!
//! The v5 renames are:
//! - `cacheTime` → `gcTime`
//! - `useErrorBoundary` → `throwOnError`
//! - `keepPreviousData: true` → `placeholderData: keepPreviousData`
//! - `onSuccess`/`onError`/`onSettled` on `useQuery` — removed entirely,
//!   use `useEffect` instead.
//!
//! Detection: walk pairs inside object literals looking for the deprecated
//! key names. We fire only inside a call whose function is a known query
//! hook (useQuery / useSuspenseQuery / useInfiniteQuery) to avoid false
//! positives on unrelated objects.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};

const QUERY_HOOKS: &[&str] = &[
    "useQuery",
    "useSuspenseQuery",
    "useInfiniteQuery",
    "useSuspenseInfiniteQuery",
    "useQueries",
];

const DEPRECATED: &[(&str, &str)] = &[
    ("cacheTime", "renamed to `gcTime` in v5"),
    ("useErrorBoundary", "renamed to `throwOnError` in v5"),
    ("onSuccess", "removed from useQuery in v5 — use useEffect"),
    ("onError", "removed from useQuery in v5 — use useEffect"),
    ("onSettled", "removed from useQuery in v5 — use useEffect"),
];

const KINDS: &[&str] = &["pair"];

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(KINDS)
    }

    /// A finding needs an ancestor callee whose text equals a hook name
    /// exactly, so a file without any hook name cannot produce one.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(QUERY_HOOKS)
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        _state: Option<&mut dyn std::any::Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let source_bytes = ctx.source.as_bytes();
        let Some(key) = node.child_by_field_name("key") else {
            return;
        };
        let Ok(key_text) = key.utf8_text(source_bytes) else {
            return;
        };
        let Some((_, reason)) = DEPRECATED.iter().find(|(k, _)| *k == key_text) else {
            return;
        };
        // The ancestor walk runs only for deprecated keys: most pairs miss above.
        if !inside_query_hook(node, source_bytes) {
            return;
        }
        let pos = node.start_position();
        diagnostics.push(Diagnostic {
            path: std::sync::Arc::clone(&ctx.path_arc),
            line: pos.row + 1,
            column: pos.column + 1,
            rule_id: "tanstack-query-no-deprecated-props".into(),
            message: format!("`{key_text}` is deprecated — {reason}."),
            severity: Severity::Error,
            span: None,
        });
    }
}

/// True when the pair lives inside a call expression whose callee is one
/// of the query hooks.
fn inside_query_hook(node: tree_sitter::Node, source: &[u8]) -> bool {
    let mut current = node;
    while let Some(parent) = current.parent() {
        if parent.kind() == "call_expression"
            && let Some(function) = parent.child_by_field_name("function")
            && let Ok(name) = function.utf8_text(source)
            && QUERY_HOOKS.contains(&name)
        {
            return true;
        }
        current = parent;
    }
    false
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
    use super::*;

    fn run_on(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "t.ts")
    }

    #[test]
    fn flags_cache_time() {
        assert_eq!(
            run_on("useQuery({ queryKey: ['x'], cacheTime: 5000 });").len(),
            1
        );
    }

    #[test]
    fn flags_on_success_on_use_query() {
        assert_eq!(
            run_on("useQuery({ queryKey: ['x'], onSuccess: () => {} });").len(),
            1
        );
    }

    #[test]
    fn allows_gc_time() {
        assert!(run_on("useQuery({ queryKey: ['x'], gcTime: 5000 });").is_empty());
    }

    #[test]
    fn does_not_flag_on_success_in_mutation() {
        // useMutation still supports onSuccess — don't flag it.
        assert!(run_on("useMutation({ onSuccess: () => {} });").is_empty());
    }

    #[test]
    fn flags_deprecated_key_nested_inside_hook_options() {
        assert_eq!(
            run_on("useInfiniteQuery({ nested: { deep: { onError: 1 } } });").len(),
            1
        );
    }

    #[test]
    fn ignores_deprecated_key_outside_any_hook() {
        assert!(run_on("const o = { cacheTime: 1 }; foo({ onSuccess: f });").is_empty());
    }

    #[test]
    fn member_callee_not_matched_current_behaviour() {
        assert!(run_on("RQ.useQuery({ cacheTime: 1 });").is_empty());
    }

    #[test]
    fn fires_through_the_engine_with_the_prefilter_active() {
        let mut project = crate::project::ProjectCtx::empty();
        project.detected_frameworks = crate::frameworks::all();
        let diagnostics = crate::engine::lint_in_memory(
            std::path::Path::new("src/hooks.ts"),
            crate::files::Language::TypeScript,
            "useSuspenseInfiniteQuery({ cacheTime: 1 });\n",
            crate::config::default_static_config(),
            Some(&project),
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.rule_id.as_ref() == "tanstack-query-no-deprecated-props"),
            "expected `cacheTime` to be flagged, got: {diagnostics:?}",
        );
    }
}
