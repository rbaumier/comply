//! tanstack-query-array-key backend — flag `queryKey: 'some-string'`.
//!
//! Why: TanStack Query v5 requires query keys to be arrays. Strings
//! silently work in some versions and break in others. An array key is
//! also required for hierarchical invalidation: `['todos', id]` lets
//! `invalidateQueries({ queryKey: ['todos'] })` match everything.

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::plain_object_property;
use crate::rules::backend::{AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::Expression;
use oxc_span::GetSpan;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::ObjectProperty]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["queryKey", "mutationKey"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        _semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Some(prop) = plain_object_property(node.kind()) else {
            return;
        };
        let key = prop.key.span().source_text(ctx.source).trim_matches(|c| c == '"' || c == '\'');
        if key != "queryKey" && key != "mutationKey" {
            return;
        }
        if !matches!(prop.value, Expression::StringLiteral(_) | Expression::TemplateLiteral(_)) {
            return;
        }
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            prop.value.span().start,
            super::META.id,
            format!(
                "`{key}` must be an array. Wrap the string in brackets: `['todos']` \
                 instead of `'todos'`. Array keys enable hierarchical invalidation."
            ),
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
    fn flags_string_query_key() {
        assert_eq!(
            run_on("useQuery({ queryKey: 'todos', queryFn: f });").len(),
            1
        );
    }

    #[test]
    fn flags_quoted_mutation_key_holding_a_template() {
        let diags = run_on("useMutation({ 'mutationKey': `todos`, mutationFn: f });");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].column, 30);
    }

    #[test]
    fn ignores_computed_shorthand_and_method_keys() {
        let src = "const k = 'x'; const queryKey = 'y';\n\
                   useQuery({ ['queryKey']: 'a', queryKey, queryKey() { return 'b'; } });";
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn allows_array_query_key() {
        assert!(run_on("useQuery({ queryKey: ['todos'], queryFn: f });").is_empty());
    }
}
