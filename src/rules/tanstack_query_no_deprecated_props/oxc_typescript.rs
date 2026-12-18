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
//! Detection: walk plain `key: value` properties of object literals looking
//! for the deprecated key names, matched on the unquoted key text. We fire
//! only inside a call whose callee text is a known query hook (useQuery /
//! useSuspenseQuery / useInfiniteQuery) to avoid false positives on
//! unrelated objects.

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::plain_object_property;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_span::GetSpan;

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

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::ObjectProperty]
    }

    /// A finding needs an ancestor callee whose text equals a hook name
    /// exactly, so a file without any hook name cannot produce one.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(QUERY_HOOKS)
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Some(prop) = plain_object_property(node.kind()) else {
            return;
        };
        let key = prop.key.span().source_text(ctx.source);
        let Some((_, reason)) = DEPRECATED.iter().find(|(k, _)| *k == key) else {
            return;
        };
        // The ancestor walk runs only for deprecated keys: most properties miss above.
        let inside_query_hook = semantic.nodes().ancestors(node.id()).any(|ancestor| {
            matches!(
                ancestor.kind(),
                AstKind::CallExpression(call)
                    if QUERY_HOOKS.contains(&call.callee.span().source_text(ctx.source))
            )
        });
        if !inside_query_hook {
            return;
        }
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            prop.span.start,
            super::META.id,
            format!("`{key}` is deprecated — {reason}."),
        ));
    }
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
        crate::rules::test_helpers::run_oxc_check(self, src, path, project, file)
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
    fn ignores_quoted_computed_shorthand_and_method_keys() {
        let src = "useQuery({ 'cacheTime': 1, ['onError']: f, onSettled, onSuccess() {} });";
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn reports_the_byte_column_after_a_multibyte_character() {
        let diags = run_on("useQuery({ é: 1, cacheTime: 5 });");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].column, 19);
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
        let diagnostics = crate::rules::test_helpers::engine_diagnostics_of(
            super::super::META.id,
            "useSuspenseInfiniteQuery({ cacheTime: 1 });\n",
            "src/hooks.ts",
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }
}
