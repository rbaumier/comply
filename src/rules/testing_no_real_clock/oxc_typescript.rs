//! testing-no-real-clock — OXC backend.

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::{byte_offset_to_line_col, runs_under_fake_timers};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    AssignmentTarget, BinaryExpression, BinaryOperator, BindingPattern, Expression,
};
use oxc_semantic::{AstNode, NodeId, Semantic};
use oxc_span::GetSpan;
use std::sync::Arc;

const TEST_CALLEES: &[&str] = &[
    "it",
    "test",
    "beforeEach",
    "afterEach",
    "beforeAll",
    "afterAll",
];

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::CallExpression, AstType::NewExpression]
    }

    fn run<'a>(
        &self,
        node: &AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let is_dated_test_file = ctx.file.path_segments.in_test_dir
            && !ctx.file.in_benchmark_dir()
            && ctx.source_contains("Date");
        if !is_dated_test_file || !is_clock_read(node.kind(), semantic) {
            return;
        }
        let is_exempt = is_string_fragment_or_delta(node.id(), semantic)
            || is_delta_binding(node.id(), semantic)
            || !runs_in_test_body(node.id(), semantic)
            || runs_under_fake_timers(node.id(), semantic);
        if is_exempt {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, node.kind().span().start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "Real clock read in a test: drive time with fake timers or pass a fixed date."
                .into(),
            severity: super::META.severity,
            span: None,
        });
    }
}

/// Global `Date.now()` or argument-less `new Date()`.
fn is_clock_read(kind: AstKind, semantic: &Semantic) -> bool {
    match kind {
        AstKind::CallExpression(call) => {
            let Expression::StaticMemberExpression(member) = &call.callee else {
                return false;
            };
            member.property.name == "now" && is_global_date(&member.object, semantic)
        }
        AstKind::NewExpression(new) => {
            new.arguments.is_empty() && is_global_date(&new.callee, semantic)
        }
        _ => false,
    }
}

fn is_global_date(expr: &Expression, semantic: &Semantic) -> bool {
    matches!(expr, Expression::Identifier(id)
        if id.name == "Date" && semantic.is_reference_to_global_variable(id))
}

/// Parent of `node_id`, parentheses skipped.
fn parent_kind<'a>(node_id: NodeId, semantic: &Semantic<'a>) -> Option<AstKind<'a>> {
    semantic
        .nodes()
        .ancestor_kinds(node_id)
        .find(|kind| !matches!(kind, AstKind::ParenthesizedExpression(_)))
}

/// Inside a template, string concatenation or subtraction.
fn is_string_fragment_or_delta(node_id: NodeId, semantic: &Semantic) -> bool {
    match parent_kind(node_id, semantic) {
        Some(AstKind::TemplateLiteral(_)) => true,
        Some(AstKind::BinaryExpression(binary)) => {
            binary.operator == BinaryOperator::Subtraction || is_string_concat(binary)
        }
        _ => false,
    }
}

fn is_string_concat(binary: &BinaryExpression) -> bool {
    let is_string = |operand: &Expression| {
        matches!(
            operand.without_parentheses(),
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_)
        )
    };
    binary.operator == BinaryOperator::Addition
        && (is_string(&binary.left) || is_string(&binary.right))
}

/// `start = Date.now()` with `start` used in a subtraction.
fn is_delta_binding(node_id: NodeId, semantic: &Semantic) -> bool {
    let symbol_id = match parent_kind(node_id, semantic) {
        Some(AstKind::VariableDeclarator(declarator)) => match &declarator.id {
            BindingPattern::BindingIdentifier(binding) => binding.symbol_id.get(),
            _ => None,
        },
        Some(AstKind::AssignmentExpression(assign)) => match &assign.left {
            AssignmentTarget::AssignmentTargetIdentifier(target) => target
                .reference_id
                .get()
                .and_then(|id| semantic.scoping().get_reference(id).symbol_id()),
            _ => None,
        },
        _ => None,
    };
    symbol_id.is_some_and(|symbol_id| {
        semantic.symbol_references(symbol_id).any(|reference| {
            matches!(
                parent_kind(reference.node_id(), semantic),
                Some(AstKind::BinaryExpression(binary))
                    if binary.operator == BinaryOperator::Subtraction
            )
        })
    })
}

/// Some enclosing function is a test or hook callback.
fn runs_in_test_body(node_id: NodeId, semantic: &Semantic) -> bool {
    let nodes = semantic.nodes();
    nodes.ancestors(node_id).any(|ancestor| {
        matches!(
            ancestor.kind(),
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
        ) && matches!(
            nodes.parent_kind(ancestor.id()),
            AstKind::CallExpression(call) if is_test_callee(&call.callee)
        )
    })
}

/// `it`, `it.only`, `it.each(table)` and the hooks.
fn is_test_callee(callee: &Expression) -> bool {
    match callee {
        Expression::Identifier(id) => TEST_CALLEES.contains(&id.name.as_str()),
        Expression::StaticMemberExpression(member) => is_test_callee(&member.object),
        Expression::CallExpression(call) => is_test_callee(&call.callee),
        _ => false,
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
    use crate::rules::test_helpers::run_rule_gated;

    const TEST_PATH: &str = "src/clock.test.ts";
    const TODAY: &str = "it('x', () => { const d = new Date(); expect(fmt(d)).toBe('Today') })";

    #[test]
    fn flags_reads_in_test_and_hook_bodies_only() {
        assert_eq!(run_rule_gated(&Check, TODAY, TEST_PATH).len(), 1);
        for read in ["new Date()", "new Date", "Date.now()"] {
            for callee in ["it('x', ", "beforeEach(", "it.each([1])('x', "] {
                let src = format!("{callee}() => {{ use({read}) }})");
                assert_eq!(run_rule_gated(&Check, &src, TEST_PATH).len(), 1, "{src}");
            }
        }
        let module_scope = "const NOW = new Date();\nit('x', () => expect(NOW).toBeDefined())";
        let factory = "function make() { return { at: Date.now() } }\nit('x', () => make())";
        assert_eq!(run_rule_gated(&Check, module_scope, TEST_PATH).len(), 0);
        assert_eq!(run_rule_gated(&Check, factory, TEST_PATH).len(), 0);
    }

    #[test]
    fn fake_timer_scopes_silence_only_their_scope() {
        let silenced = [
            format!(
                "describe('d', () => {{ beforeEach(() => {{ vi.useFakeTimers() }}); {TODAY} }})"
            ),
            format!("jest.useFakeTimers();\n{TODAY}"),
            "it('x', () => { vi.setSystemTime(day); expect(fmt(new Date())).toBe('Today') })"
                .to_owned(),
            format!("beforeAll(() => vi.setSystemTime(day));\n{TODAY}"),
        ];
        for src in &silenced {
            assert_eq!(run_rule_gated(&Check, src, TEST_PATH).len(), 0, "{src}");
        }
        let siblings = format!(
            "describe('a', () => {{ beforeEach(() => vi.useFakeTimers()); {TODAY} }});\n\
             describe('b', () => {{ {TODAY} }})"
        );
        let diagnostics = run_rule_gated(&Check, &siblings, TEST_PATH);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].line, 2);
    }

    #[test]
    fn ignores_string_fragments_but_flags_arithmetic() {
        for (body, expected) in [
            ("const id = `u-${Date.now()}`", 0),
            ("const id = 'u-' + Date.now()", 0),
            ("const due = Date.now() + 1000", 1),
            ("const prefix = 'u-'; const id = prefix + Date.now()", 1),
        ] {
            let src = format!("it('x', () => {{ {body}; use(id ?? due) }})");
            assert_eq!(
                run_rule_gated(&Check, &src, TEST_PATH).len(),
                expected,
                "{body}"
            );
        }
    }

    #[test]
    fn ignores_dated_construction_and_shadowed_date() {
        for body in [
            "use(new Date('2024-01-01'))",
            "use(new Date(0))",
            "const Date = fake; use(Date.now())",
        ] {
            let src = format!("it('x', () => {{ {body} }})");
            assert_eq!(run_rule_gated(&Check, &src, TEST_PATH).len(), 0, "{body}");
        }
    }

    #[test]
    fn leaves_clock_deltas_to_elapsed_time_bound() {
        let assert_delta = "run(); expect(Date.now() - start).toBeLessThan(100)";
        for src in [
            format!("it('x', () => {{ const start = Date.now(); {assert_delta} }})"),
            format!("it('x', () => {{ let start = Date.now(); {assert_delta} }})"),
            format!(
                "let start: number;\nbeforeEach(() => {{ start = Date.now() }});\n\
                 it('x', () => {{ {assert_delta} }})"
            ),
        ] {
            assert_eq!(run_rule_gated(&Check, &src, TEST_PATH).len(), 0, "{src}");
        }
    }

    #[test]
    fn ignores_benchmark_and_non_test_files() {
        assert_eq!(
            run_rule_gated(&Check, TODAY, "tests/perf.bench.ts").len(),
            0
        );
        assert_eq!(run_rule_gated(&Check, TODAY, "src/clock.ts").len(), 0);
    }
}
