//! cyclomatic-complexity OXC backend — flag functions with complexity > threshold.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::{CyclomaticComplexity, byte_offset_to_line_col};
use crate::rules::backend::{AstKind, CheckCtx, OxcCheck};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn run_on_semantic<'a>(
        &self,
        semantic: &'a oxc_semantic::Semantic<'a>,
        ctx: &CheckCtx,
    ) -> Vec<Diagnostic> {
        let complexity_of = CyclomaticComplexity::of_file(semantic);
        let threshold = ctx.config.threshold("cyclomatic-complexity", "max", ctx.lang);
        let mut diagnostics = Vec::new();
        for node in semantic.nodes().iter() {
            let (span_start, name) = match node.kind() {
                AstKind::Function(func) if func.body.is_some() => (
                    func.span.start,
                    func.id.as_ref().map_or("<anonymous>", |id| id.name.as_str()),
                ),
                AstKind::ArrowFunctionExpression(arrow) if !arrow.expression => {
                    (arrow.span.start, "<anonymous>")
                }
                _ => continue,
            };
            let complexity = complexity_of.of(node.id());
            if complexity <= threshold {
                continue;
            }
            let (line, column) = byte_offset_to_line_col(ctx.source, span_start as usize);
            diagnostics.push(Diagnostic {
                path: Arc::clone(&ctx.path_arc),
                line,
                column,
                rule_id: super::META.id.into(),
                message: format!(
                    "Function `{name}` has a cyclomatic complexity of {complexity} (max: {threshold}).",
                ),
                severity: Severity::Error,
                span: None,
            });
        }
        diagnostics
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
    
    // Behaviour tests (nesting, arrows, methods, `??`, threshold) come
    // first; the comply-ignore tests check that the diagnostic line lands on
    // the function declaration, since suppression is keyed by line.

    /// `n` sequential `if (x > k) {}` lines.
    fn ifs(n: usize) -> String {
        (0..n).map(|k| format!("  if (x > {k}) {{}}\n")).collect()
    }

    fn run_on(src: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, src, "t.ts")
    }

    #[test]
    fn nested_function_counted_separately() {
        let src = format!(
            "function outer(x) {{\n{}  function inner(x) {{\n{}  }}\n}}\n",
            ifs(3),
            ifs(15)
        );
        let diags = run_on(&src);
        assert_eq!(diags.len(), 1, "{diags:#?}");
        assert!(diags[0].message.contains("`inner`") && diags[0].message.contains("16"));
    }

    #[test]
    fn expression_arrow_decisions_do_not_count_for_parent() {
        let arrows: String =
            (0..15).map(|k| format!("  const f{k} = (y) => y ? {k} : 0;\n")).collect();
        assert!(run_on(&format!("function host(x) {{\n{arrows}}}\n")).is_empty());
    }

    #[test]
    fn methods_are_reported_anonymous() {
        let src = format!(
            "class C {{\n  m(x) {{\n{0}  }}\n}}\nconst o = {{\n  m(x) {{\n{0}  }},\n}};\n",
            ifs(15)
        );
        let diags = run_on(&src);
        assert_eq!(diags.len(), 2, "{diags:#?}");
        assert!(diags.iter().all(|d| d.message.contains("`<anonymous>`")));
    }

    #[test]
    fn nullish_coalescing_counts() {
        let chain: String = (0..15).map(|k| format!("a{k} ?? ")).collect();
        let diags = run_on(&format!("function f() {{\n  return {chain}0;\n}}\n"));
        assert_eq!(diags.len(), 1, "{diags:#?}");
        assert!(diags[0].message.contains("16"));
    }

    #[test]
    fn max_zero_flags_branchless_function() {
        let diags = crate::rules::test_helpers::run_oxc_rule_with_toml(
            &Check,
            "function f() {\n  return 1;\n}\n",
            "t.ts",
            "[rules.cyclomatic-complexity]\nmax = 0\n",
        );
        assert_eq!(diags.len(), 1, "{diags:#?}");
        assert!(diags[0].message.contains("of 1 (max: 0)"));
    }

    // 16 if-branches → cyclomatic complexity 17 (threshold 15)
    const SIXTEEN_IF_BODY: &str = "    if (intent.kind === 'a') return 1;\n    \
        if (intent.kind === 'b') return 2;\n    \
        if (intent.kind === 'c') return 3;\n    \
        if (intent.kind === 'd') return 4;\n    \
        if (intent.kind === 'e') return 5;\n    \
        if (intent.kind === 'f') return 6;\n    \
        if (intent.kind === 'g') return 7;\n    \
        if (intent.kind === 'h') return 8;\n    \
        if (intent.kind === 'i') return 9;\n    \
        if (intent.kind === 'j') return 10;\n    \
        if (intent.kind === 'k') return 11;\n    \
        if (intent.kind === 'l') return 12;\n    \
        if (intent.kind === 'm') return 13;\n    \
        if (intent.kind === 'n') return 14;\n    \
        if (intent.kind === 'o') return 15;\n    \
        if (intent.kind === 'p') return 16;\n    \
        return 17;";

    fn fixture(prelude: &str) -> String {
        format!(
            "{prelude}export function authorize(intent: any) {{\n{SIXTEEN_IF_BODY}\n}}\n",
        )
    }

    /// Regression for rbaumier/comply#185 — the per-function `comply-ignore`
    /// marker must suppress the diagnostic even when a JSDoc block sits
    /// between it and the function declaration. Without the JSDoc-skip in
    /// the suppression resolver, the marker would target the JSDoc's first
    /// line and miss the function on the line below.
    #[test]
    fn comply_ignore_above_jsdoc_suppresses_function_below() {
        let src = fixture(
            "// comply-ignore: cyclomatic-complexity — exhaustive dispatch.\n\
             /**\n * JSDoc.\n */\n",
        );
        let diags = crate::rules::test_helpers::run_rule(&Check, &src, "t.ts");
        assert_eq!(diags.len(), 1, "rule should flag the function pre-suppression");
        let kept = crate::ignore_comments::apply_suppressions(
            diags,
            std::path::Path::new("t.ts"),
            &src,
        );
        assert!(kept.is_empty(), "comply-ignore above JSDoc must suppress; kept = {kept:?}");
    }

    /// Sibling case from the same issue — marker between JSDoc and the
    /// declaration. Documented in the bug report as already working; kept
    /// here as a guard against regression of the pre-existing behaviour.
    #[test]
    fn comply_ignore_between_jsdoc_and_function_suppresses() {
        let src = fixture(
            "/**\n * JSDoc.\n */\n\
             // comply-ignore: cyclomatic-complexity — exhaustive dispatch.\n",
        );
        let diags = crate::rules::test_helpers::run_rule(&Check, &src, "t.ts");
        assert_eq!(diags.len(), 1);
        let kept = crate::ignore_comments::apply_suppressions(
            diags,
            std::path::Path::new("t.ts"),
            &src,
        );
        assert!(kept.is_empty());
    }

    /// Without any comply-ignore the rule must still flag the high-complexity
    /// function. Guards against an over-broad JSDoc-skip silently dropping
    /// real diagnostics.
    #[test]
    fn high_complexity_function_with_jsdoc_still_flagged() {
        let src = fixture("/**\n * JSDoc.\n */\n");
        let diags = crate::rules::test_helpers::run_rule(&Check, &src, "t.ts");
        assert_eq!(diags.len(), 1, "no ignore → diagnostic must remain");
        assert!(diags[0].message.contains("authorize"));
    }
}
