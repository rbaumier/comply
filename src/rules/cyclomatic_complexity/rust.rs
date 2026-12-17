//! cyclomatic-complexity Rust backend.
//!
//! Count decision points inside each `function_item`: if, match expression,
//! for, while, loop, &&, ||. Decision points inside a nested `fn` belong to
//! that `fn`; those inside a closure count for no function.
//!
//! The rule rides the engine's shared walk: it subscribes to functions,
//! closures and decision nodes, and keeps a stack of the open scopes.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};

const SCOPE_KINDS: &[&str] = &["function_item", "closure_expression"];
const INTERESTED: &[&str] = &[
    "function_item",
    "closure_expression",
    "if_expression",
    "for_expression",
    "while_expression",
    "loop_expression",
    "match_expression",
    "binary_expression",
];
const LOGICAL_OPS: &[&str] = &["&&", "||"];

#[derive(Debug)]
struct Scope {
    end_byte: usize,
    /// `None` for a closure: its decision points count for no function.
    function: Option<OpenFunction>,
}

#[derive(Debug)]
struct OpenFunction {
    row: usize,
    column: usize,
    name: Option<(usize, usize)>,
    decisions: usize,
}

#[derive(Debug, Default)]
struct Scopes(Vec<Scope>);

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(INTERESTED)
    }

    fn create_state(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(Scopes::default()))
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        state: Option<&mut dyn std::any::Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Some(scopes) = state.and_then(|s| s.downcast_mut::<Scopes>()) else { return };
        let start = node.start_byte();
        while scopes.0.last().is_some_and(|s| start >= s.end_byte) {
            let scope = scopes.0.pop().expect("checked non-empty");
            close(scope, ctx, diagnostics);
        }
        let kind = node.kind();
        if SCOPE_KINDS.contains(&kind) {
            let function = (kind == "function_item").then(|| {
                let pos = node.start_position();
                OpenFunction {
                    row: pos.row,
                    column: pos.column,
                    name: node.child_by_field_name("name").map(|n| (n.start_byte(), n.end_byte())),
                    decisions: 0,
                }
            });
            scopes.0.push(Scope { end_byte: node.end_byte(), function });
            return;
        }
        let Some(function) = scopes.0.last_mut().and_then(|s| s.function.as_mut()) else { return };
        if kind == "binary_expression" {
            let is_logical = node
                .child_by_field_name("operator")
                .and_then(|op| op.utf8_text(ctx.source.as_bytes()).ok())
                .is_some_and(|op| LOGICAL_OPS.contains(&op));
            if !is_logical {
                return;
            }
        }
        function.decisions += 1;
    }

    fn finish(
        &self,
        ctx: &CheckCtx,
        state: Option<Box<dyn std::any::Any>>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Some(scopes) = state.and_then(|s| s.downcast::<Scopes>().ok()) else { return };
        for scope in scopes.0.into_iter().rev() {
            close(scope, ctx, diagnostics);
        }
    }
}

fn close(scope: Scope, ctx: &CheckCtx, diagnostics: &mut Vec<Diagnostic>) {
    let Some(function) = scope.function else { return };
    let complexity = 1 + function.decisions;
    let threshold = ctx.config.threshold("cyclomatic-complexity", "max", ctx.lang);
    if complexity <= threshold {
        return;
    }
    let name = function
        .name
        .and_then(|(s, e)| ctx.source.get(s..e))
        .unwrap_or("<anonymous>");
    diagnostics.push(Diagnostic {
        path: std::sync::Arc::clone(&ctx.path_arc),
        line: function.row + 1,
        column: function.column + 1,
        rule_id: "cyclomatic-complexity".into(),
        message: format!(
            "Function `{name}` has a cyclomatic complexity of {complexity} (max: {threshold}).",
        ),
        severity: Severity::Error,
        span: None,
    });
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
        crate::rules::test_helpers::run_rule(&Check, source, "t.rs")
    }

    #[test]
    fn allows_simple_function() {
        let src = r#"
fn simple(a: bool) -> i32 {
    if a {
        return 1;
    }
    2
}
"#;
        assert!(run_on(src).is_empty());
    }

    #[test]
    fn flags_complex_function() {
        // 1 base + 16 if = 17 complexity (threshold 15)
        let src = r#"
fn complex(x: i32) {
    if x > 0 {}
    if x > 1 {}
    if x > 2 {}
    if x > 3 {}
    if x > 4 {}
    if x > 5 {}
    if x > 6 {}
    if x > 7 {}
    if x > 8 {}
    if x > 9 {}
    if x > 10 {}
    if x > 11 {}
    if x > 12 {}
    if x > 13 {}
    if x > 14 {}
    if x > 15 {}
}
"#;
        let diags = run_on(src);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("17"));
    }

    #[test]
    fn counts_logical_operators() {
        let src = r#"
fn check(a: bool, b: bool, c: bool, d: bool, e: bool) -> bool {
    if a && b && c && d && e {
        return true;
    }
    false
}
"#;
        assert!(run_on(src).is_empty());
    }

    /// `n` sequential `if x > k {}` lines.
    fn ifs(n: usize) -> String {
        (0..n).map(|k| format!("    if x > {k} {{}}\n")).collect()
    }

    #[test]
    fn nested_fn_counted_separately() {
        let src = format!(
            "fn outer(x: i32) {{\n{}    fn inner(x: i32) {{\n{}    }}\n}}\n",
            ifs(3),
            ifs(15)
        );
        let diags = run_on(&src);
        assert_eq!(diags.len(), 1, "{diags:#?}");
        assert!(diags[0].message.contains("`inner`") && diags[0].message.contains("16"));
        assert_eq!(diags[0].line, 5);
    }

    #[test]
    fn closure_decisions_count_for_no_function() {
        let src = format!("fn host(x: i32) {{\n    let f = || {{\n{}    }};\n}}\n", ifs(15));
        assert!(run_on(&src).is_empty());
    }

    #[test]
    fn fn_inside_closure_counted_on_its_own() {
        let src = format!(
            "fn host(x: i32) {{\n    let f = || {{\n        fn deep(x: i32) {{\n{}        }}\n    }};\n}}\n",
            ifs(15)
        );
        let diags = run_on(&src);
        assert_eq!(diags.len(), 1, "{diags:#?}");
        assert!(diags[0].message.contains("`deep`"));
    }

    #[test]
    fn sibling_after_nested_fn_is_not_inflated() {
        let src = format!(
            "fn a(x: i32) {{\n    fn inner(x: i32) {{\n{}    }}\n    if x > 0 {{}}\n}}\nfn b(x: i32) {{\n{}}}\n",
            ifs(10),
            ifs(15)
        );
        let diags = run_on(&src);
        assert_eq!(diags.len(), 1, "{diags:#?}");
        assert!(diags[0].message.contains("`b`") && diags[0].message.contains("16"));
    }

    #[test]
    fn impl_inside_fn_methods_counted_separately() {
        // The method holds 15 ifs (flagged on its own); the outer fn holds
        // 14 ifs plus the `if` in the impl's const (15 decisions → 16).
        let src = format!(
            "fn outer(x: i32) {{\n{}    struct S;\n    impl S {{\n        const C: i32 = if true {{ 1 }} else {{ 2 }};\n        fn m(&self, x: i32) {{\n{}        }}\n    }}\n}}\n",
            ifs(14),
            ifs(15)
        );
        let mut names: Vec<String> = run_on(&src).into_iter().map(|d| d.message).collect();
        names.sort();
        assert_eq!(names.len(), 2, "{names:#?}");
        assert!(names[0].contains("`m`") && names[0].contains("16"));
        assert!(names[1].contains("`outer`") && names[1].contains("16"));
    }

    #[test]
    fn two_functions_over_threshold_both_flagged() {
        let src = format!("fn a(x: i32) {{\n{}}}\nfn b(x: i32) {{\n{}}}\n", ifs(15), ifs(16));
        let diags = run_on(&src);
        assert_eq!(diags.len(), 2, "{diags:#?}");
    }
}
