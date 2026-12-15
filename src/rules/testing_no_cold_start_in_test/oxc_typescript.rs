//! testing-no-cold-start-in-test — OXC backend.

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::{byte_offset_to_line_col, resolves_to_import_from};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{BindingPattern, Expression};
use oxc_semantic::{AstNode, NodeId, Semantic};
use std::sync::Arc;

pub struct Check;

/// Packages whose exports' `.launch()` starts a browser.
const BROWSER_LAUNCHERS: &[&str] = &["playwright", "@playwright/test", "puppeteer"];
const CHILD_PROCESS: &[&str] = &["child_process", "node:child_process"];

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
        if ![
            "launch",
            "Miniflare",
            "unstable_dev",
            "spawn",
            "fork",
            "execa",
        ]
        .iter()
        .any(|needle| ctx.source_contains(needle))
        {
            return;
        }
        let (callee, start) = match node.kind() {
            AstKind::CallExpression(call) => (&call.callee, call.span.start),
            AstKind::NewExpression(new) => (&new.callee, new.span.start),
            _ => return,
        };
        let is_cold_start = match callee {
            Expression::StaticMemberExpression(member) => {
                member.property.name == "launch"
                    && matches!(&member.object, Expression::Identifier(object)
                        if resolves_to_import_from(object, semantic, BROWSER_LAUNCHERS))
            }
            Expression::Identifier(id) => match id.name.as_str() {
                "Miniflare" => resolves_to_import_from(id, semantic, &["miniflare"]),
                "unstable_dev" => resolves_to_import_from(id, semantic, &["wrangler"]),
                "spawn" | "fork" => {
                    resolves_to_import_from(id, semantic, CHILD_PROCESS)
                        && handle_is_killed(node.id(), semantic)
                }
                "execa" => {
                    resolves_to_import_from(id, semantic, &["execa"])
                        && handle_is_killed(node.id(), semantic)
                }
                _ => false,
            },
            _ => false,
        };
        if !is_cold_start || !runs_in_test_body(node.id(), semantic) {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "Runtime started per test: start it once in `beforeAll` \
                      or global setup and share it."
                .into(),
            severity: super::META.severity,
            span: None,
        });
    }
}

/// The call binds a handle that is later killed. A CLI run is never killed.
fn handle_is_killed(call: NodeId, semantic: &Semantic) -> bool {
    let nodes = semantic.nodes();
    let AstKind::VariableDeclarator(declarator) = nodes.parent_kind(call) else {
        return false;
    };
    let BindingPattern::BindingIdentifier(binding) = &declarator.id else {
        return false;
    };
    let Some(symbol) = binding.symbol_id.get() else {
        return false;
    };
    semantic
        .scoping()
        .get_resolved_references(symbol)
        .any(|reference| {
            matches!(nodes.parent_kind(reference.node_id()),
                AstKind::StaticMemberExpression(member) if member.property.name == "kill")
        })
}

/// The nearest enclosing function is an `it` / `test` callback.
/// A modifier like `test.only` counts. Hooks and groups do not.
fn runs_in_test_body(node: NodeId, semantic: &Semantic) -> bool {
    let nodes = semantic.nodes();
    let Some(function) = nodes.ancestors(node).find(|ancestor| {
        matches!(
            ancestor.kind(),
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
        )
    }) else {
        return false;
    };
    let AstKind::CallExpression(call) = nodes.parent_kind(function.id()) else {
        return false;
    };
    let root = match &call.callee {
        Expression::StaticMemberExpression(member)
            if matches!(
                member.property.name.as_str(),
                "only" | "skip" | "concurrent" | "fixme" | "fail" | "slow"
            ) =>
        {
            &member.object
        }
        other => other,
    };
    matches!(root, Expression::Identifier(id) if matches!(id.name.as_str(), "it" | "test"))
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
