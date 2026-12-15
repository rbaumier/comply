//! testing-no-poll-on-spy — OXC backend.

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::{
    byte_offset_to_line_col, is_plain_assignment_target, reference_resolves_to_no_local_binding,
    resolves_to_import_from,
};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{Argument, BindingPattern, CallExpression, Expression, IdentifierReference};
use oxc_semantic::{AstNode, Semantic};
use oxc_span::Span;
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::CallExpression]
    }

    fn run<'a>(
        &self,
        node: &AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        if !["waitFor", "waitUntil", "poll"]
            .iter()
            .any(|needle| ctx.source_contains(needle))
        {
            return;
        }
        let AstKind::CallExpression(call) = node.kind() else {
            return;
        };
        if !poll_callback(call, semantic)
            .is_some_and(|callback| polls_only_mocks(callback, semantic))
        {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, call.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "Polling a mock: await the promise the code under test returns, \
                      or expose one (a deferred, an event) and await it."
                .into(),
            severity: super::META.severity,
            span: None,
        });
    }
}

/// Span of the callback of vitest's `vi.waitFor`, `vi.waitUntil` or `expect.poll`.
fn poll_callback(call: &CallExpression, semantic: &Semantic) -> Option<Span> {
    let Expression::StaticMemberExpression(member) = &call.callee else {
        return None;
    };
    let Expression::Identifier(object) = &member.object else {
        return None;
    };
    let is_poll = matches!(
        (object.name.as_str(), member.property.name.as_str()),
        ("vi", "waitFor" | "waitUntil") | ("expect", "poll")
    );
    if !is_poll || !is_vitest_global(object, semantic) {
        return None;
    }
    match call.arguments.first()? {
        Argument::ArrowFunctionExpression(callback) => Some(callback.span),
        Argument::FunctionExpression(callback) => Some(callback.span),
        _ => None,
    }
}

/// The callback reads only mocks and `expect`. It reads a mock.
fn polls_only_mocks(callback: Span, semantic: &Semantic) -> bool {
    let mut has_mock = false;
    let references = semantic
        .nodes()
        .iter()
        .filter_map(|node| match node.kind() {
            AstKind::IdentifierReference(id) if callback.contains_inclusive(id.span) => Some(id),
            _ => None,
        });
    for id in references {
        if is_mock(id, semantic) {
            has_mock = true;
        } else if id.name != "expect" || !is_vitest_global(id, semantic) {
            return false;
        }
    }
    has_mock
}

fn is_vitest_global(id: &IdentifierReference, semantic: &Semantic) -> bool {
    reference_resolves_to_no_local_binding(id, semantic)
        || resolves_to_import_from(id, semantic, &["vitest"])
}

/// The binding of `id` holds a `vi`/`jest` mock.
fn is_mock(id: &IdentifierReference, semantic: &Semantic) -> bool {
    let scoping = semantic.scoping();
    let Some(symbol) = id
        .reference_id
        .get()
        .and_then(|reference| scoping.get_reference(reference).symbol_id())
    else {
        return false;
    };
    let nodes = semantic.nodes();
    let declaration = scoping.symbol_declaration(symbol);
    let declared_mock = matches!(nodes.kind(declaration), AstKind::VariableDeclarator(declarator)
        if matches!(declarator.id, BindingPattern::BindingIdentifier(_))
            && declarator.init.as_ref().is_some_and(creates_mock));
    declared_mock
        || scoping.get_resolved_references(symbol).any(|reference| {
            let target = nodes.get_node(reference.node_id());
            is_plain_assignment_target(target, semantic)
                && matches!(nodes.parent_kind(target.id()),
                        AstKind::AssignmentExpression(assign) if creates_mock(&assign.right))
        })
}

/// `vi|jest.fn|spyOn(…)`, through any trailing `.mockX(…)` configuration calls.
fn creates_mock(expr: &Expression) -> bool {
    let mut expr = expr.without_parentheses();
    while let Expression::CallExpression(call) = expr {
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return false;
        };
        let method = member.property.name.as_str();
        if let Expression::Identifier(object) = &member.object
            && matches!(object.name.as_str(), "vi" | "jest")
        {
            return matches!(method, "fn" | "spyOn");
        }
        if !method.starts_with("mock") {
            return false;
        }
        expr = member.object.without_parentheses();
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
        crate::rules::test_helpers::run_oxc_check(self, src, path, project, file)
    }
}
