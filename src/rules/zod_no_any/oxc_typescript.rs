//! zod-no-any backend — flag `z.any()`.
//!
//! Why: `z.any()` accepts anything — it's a type escape hatch that
//! disables validation entirely. Use `z.unknown()` instead: the runtime
//! result is the same, but the TypeScript type is `unknown`, forcing
//! downstream code to narrow before using the value.
//!
//! The callee is matched on its source text: `z.any<T>()` is flagged,
//! `z?.any()` and a tagged template are not.

use crate::diagnostic::Diagnostic;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_span::GetSpan;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::CallExpression]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["z.any"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        _semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::CallExpression(call) = node.kind() else {
            return;
        };
        if call.callee.span().source_text(ctx.source) != "z.any" {
            return;
        }
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            call.span.start,
            super::META.id,
            "`z.any()` disables validation — use `z.unknown()` so the \
             TypeScript type forces downstream code to narrow before \
             using the value."
                .into(),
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
    fn flags_z_any() {
        assert_eq!(run_on("const s = z.any();").len(), 1);
    }

    #[test]
    fn allows_z_unknown() {
        assert!(run_on("const s = z.unknown();").is_empty());
    }

    #[test]
    fn flags_z_any_with_a_type_argument() {
        assert_eq!(run_on("const s = z.any<string>();").len(), 1);
    }

    #[test]
    fn ignores_an_optional_call_on_z() {
        assert!(run_on("const s = z?.any();").is_empty());
    }

    #[test]
    fn ignores_a_tagged_template() {
        assert!(run_on("const s = z.any`x`;").is_empty());
    }
}
