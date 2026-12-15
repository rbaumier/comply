use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::{byte_offset_to_line_col, local_callee_body};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    Expression, FunctionBody, JSXAttributeName, JSXAttributeValue, JSXExpression, Statement,
};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXAttribute]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["onPaste"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::JSXAttribute(attr) = node.kind() else { return };
        let JSXAttributeName::Identifier(name) = &attr.name else { return };
        if name.name != "onPaste" {
            return;
        }
        let Some(JSXAttributeValue::ExpressionContainer(container)) = &attr.value else {
            return;
        };
        let body = match &container.expression {
            JSXExpression::ArrowFunctionExpression(arrow) => &*arrow.body,
            JSXExpression::FunctionExpression(func) => {
                let Some(body) = &func.body else { return };
                &**body
            }
            JSXExpression::Identifier(ident) => {
                let Some((body, _, _)) = local_callee_body(ident, semantic) else { return };
                body
            }
            _ => return,
        };
        if !only_blocks_paste(body, semantic) {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, attr.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "This `onPaste` handler only calls `preventDefault()`, which blocks pasting."
                .into(),
            severity: Severity::Error,
            span: None,
        });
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

/// True for `e.preventDefault()` on a parameter, optionally then `return false`.
fn only_blocks_paste(body: &FunctionBody, semantic: &oxc_semantic::Semantic) -> bool {
    let first = match body.statements.as_slice() {
        [first] => first,
        [first, Statement::ReturnStatement(ret)]
            if matches!(&ret.argument, Some(Expression::BooleanLiteral(lit)) if !lit.value) =>
        {
            first
        }
        _ => return false,
    };
    let Statement::ExpressionStatement(stmt) = first else { return false };
    let Expression::CallExpression(call) = &stmt.expression else { return false };
    let Expression::StaticMemberExpression(member) = &call.callee else { return false };
    if member.property.name != "preventDefault" {
        return false;
    }
    let Expression::Identifier(receiver) = &member.object else { return false };
    let scoping = semantic.scoping();
    let Some(sym_id) = receiver
        .reference_id
        .get()
        .and_then(|ref_id| scoping.get_reference(ref_id).symbol_id())
    else {
        return false;
    };
    matches!(
        semantic.nodes().kind(scoping.symbol_declaration(sym_id)),
        AstKind::FormalParameter(_)
    )
}
