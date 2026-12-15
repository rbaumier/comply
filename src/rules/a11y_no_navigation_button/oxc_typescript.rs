use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::{
    byte_offset_to_line_col, const_init, ident_is_named_import_from,
    reference_resolves_to_no_local_binding,
};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    Argument, AssignmentTarget, Expression, IdentifierReference, JSXAttribute, JSXAttributeItem,
    JSXAttributeName, JSXAttributeValue, JSXElementName, JSXExpression, JSXOpeningElement,
    Statement, UnaryOperator,
};
use std::sync::Arc;

/// Modules whose `useRouter()` result navigates via `.push`/`.replace`.
const USE_ROUTER_MODULES: &[&str] = &["next/navigation", "next/router"];

/// Modules whose `useNavigate()` result navigates when called.
const USE_NAVIGATE_MODULES: &[&str] =
    &["react-router", "react-router-dom", "@tanstack/react-router"];

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXOpeningElement]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["<button"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::JSXOpeningElement(opening) = node.kind() else {
            return;
        };
        let JSXElementName::Identifier(tag) = &opening.name else {
            return;
        };
        if tag.name != "button" {
            return;
        }
        let is_submit = match attribute(opening, "type").and_then(|attr| attr.value.as_ref()) {
            Some(JSXAttributeValue::StringLiteral(lit)) => lit.value == "submit",
            Some(JSXAttributeValue::ExpressionContainer(container)) => matches!(
                &container.expression,
                JSXExpression::StringLiteral(lit) if lit.value == "submit"
            ),
            _ => false,
        };
        if is_submit {
            return;
        }
        let Some(JSXAttributeValue::ExpressionContainer(container)) =
            attribute(opening, "onClick").and_then(|attr| attr.value.as_ref())
        else {
            return;
        };
        let body = match &container.expression {
            JSXExpression::ArrowFunctionExpression(arrow) => &*arrow.body,
            JSXExpression::FunctionExpression(func) => {
                let Some(body) = &func.body else { return };
                &**body
            }
            _ => return,
        };
        let [Statement::ExpressionStatement(stmt)] = body.statements.as_slice() else {
            return;
        };
        if !navigates(&stmt.expression, semantic) {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, opening.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "This `<button>` only navigates; use a link styled as a button.".into(),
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

fn attribute<'b, 'a>(
    opening: &'b JSXOpeningElement<'a>,
    name: &str,
) -> Option<&'b JSXAttribute<'a>> {
    opening.attributes.iter().find_map(|item| match item {
        JSXAttributeItem::Attribute(attr)
            if matches!(&attr.name, JSXAttributeName::Identifier(id) if id.name == name) =>
        {
            Some(&**attr)
        }
        _ => None,
    })
}

/// True for `nav(…)`, `router.push|replace(…)`, `location.assign(…)` or `location.href = …`.
fn navigates(expr: &Expression, semantic: &oxc_semantic::Semantic) -> bool {
    match expr {
        Expression::CallExpression(call) => match &call.callee {
            // `nav(-1)` walks history: no URL a link could carry.
            Expression::Identifier(callee) => {
                is_hook_result(callee, semantic, "useNavigate", USE_NAVIGATE_MODULES)
                    && !call.arguments.first().is_some_and(is_history_delta)
            }
            Expression::StaticMemberExpression(member) => match member.property.name.as_str() {
                "push" | "replace" => matches!(
                    &member.object,
                    Expression::Identifier(router)
                        if is_hook_result(router, semantic, "useRouter", USE_ROUTER_MODULES)
                ),
                "assign" => is_global_location(&member.object, semantic),
                _ => false,
            },
            _ => false,
        },
        Expression::AssignmentExpression(assign) => matches!(
            &assign.left,
            AssignmentTarget::StaticMemberExpression(member)
                if member.property.name == "href" && is_global_location(&member.object, semantic)
        ),
        _ => false,
    }
}

/// True for a `const` set by calling `hook` from `modules`.
fn is_hook_result(
    ident: &IdentifierReference,
    semantic: &oxc_semantic::Semantic,
    hook: &str,
    modules: &[&str],
) -> bool {
    matches!(
        const_init(ident, semantic),
        Some(Expression::CallExpression(call))
            if matches!(
                &call.callee,
                Expression::Identifier(callee) if modules
                    .iter()
                    .any(|module| ident_is_named_import_from(callee, semantic, hook, module))
            )
    )
}

/// True for a numeric literal, negated or not.
fn is_history_delta(arg: &Argument) -> bool {
    match arg {
        Argument::NumericLiteral(_) => true,
        Argument::UnaryExpression(unary) => {
            unary.operator == UnaryOperator::UnaryNegation
                && matches!(unary.argument, Expression::NumericLiteral(_))
        }
        _ => false,
    }
}

/// True for the global `location` or `window.location`.
fn is_global_location(expr: &Expression, semantic: &oxc_semantic::Semantic) -> bool {
    let is_global = |id: &IdentifierReference, name: &str| {
        id.name == name && reference_resolves_to_no_local_binding(id, semantic)
    };
    match expr {
        Expression::Identifier(id) => is_global(id, "location"),
        Expression::StaticMemberExpression(member) => {
            member.property.name == "location"
                && matches!(&member.object, Expression::Identifier(id) if is_global(id, "window"))
        }
        _ => false,
    }
}
