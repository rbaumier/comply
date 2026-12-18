//! zod-no-empty-custom-schema backend — flag `z.custom()` with no arguments.
//!
//! `z.custom<T>()` without a validator function performs no runtime check —
//! it asserts the TypeScript type without verifying the value. Pass a
//! validator function (e.g. `z.custom<T>((v) => typeof v === "string")`)
//! so the schema actually validates at runtime. A comment inside the
//! parentheses is not a validator: `z.custom(/* todo */)` is flagged.

use crate::diagnostic::Diagnostic;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_span::GetSpan;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::CallExpression]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["z.custom", "zod.custom"])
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
        if !call.arguments.is_empty() {
            return;
        }
        let callee = call.callee.span().source_text(ctx.source);
        if callee != "z.custom" && callee != "zod.custom" {
            return;
        }
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            call.span.start,
            super::META.id,
            "`z.custom()` without a validator function performs no runtime check — provide a \
             validator function to z.custom()."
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
    fn flags_empty_z_custom() {
        assert_eq!(run_on("const s = z.custom();").len(), 1);
    }

    #[test]
    fn flags_empty_z_custom_with_type_arg() {
        assert_eq!(run_on("const s = z.custom<string>();").len(), 1);
    }

    #[test]
    fn flags_empty_zod_custom() {
        assert_eq!(run_on("const s = zod.custom();").len(), 1);
    }

    #[test]
    fn flags_z_custom_holding_only_a_comment() {
        assert_eq!(run_on("const s = z.custom(/* todo */);").len(), 1);
    }

    #[test]
    fn ignores_a_tagged_template() {
        assert!(run_on("const s = z.custom`x`;").is_empty());
    }

    #[test]
    fn allows_z_custom_with_validator() {
        assert!(run_on("const s = z.custom<string>((v) => typeof v === 'string');").is_empty());
    }

    #[test]
    fn allows_unrelated_calls() {
        assert!(run_on("const s = z.string();").is_empty());
        assert!(run_on("const s = custom();").is_empty());
    }
}
