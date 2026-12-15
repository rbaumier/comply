use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::{byte_offset_to_line_col, resolves_to_import_from};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    Expression, IdentifierReference, JSXAttributeItem, JSXAttributeValue, JSXElementName,
    JSXOpeningElement,
};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXElement]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["isValid"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::JSXElement(element) = node.kind() else {
            return;
        };
        let opening = &element.opening_element;
        if !is_submit_button(node, opening, semantic) {
            return;
        }
        let Some(JSXAttributeValue::ExpressionContainer(container)) =
            find_attr(opening, "disabled").and_then(|attr| attr.value.as_ref())
        else {
            return;
        };
        let Some(disabled) = container.expression.as_expression() else {
            return;
        };
        if !reads_library_is_valid(disabled, semantic) {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, opening.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "This submit button stays disabled until the form is valid, so users never \
                      see which field blocks them."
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

fn is_submit_button<'a>(
    node: &oxc_semantic::AstNode<'a>,
    opening: &JSXOpeningElement<'a>,
    semantic: &'a oxc_semantic::Semantic<'a>,
) -> bool {
    if !is_tag(opening, "button") {
        return false;
    }
    match find_attr(opening, "type") {
        Some(attr) => matches!(
            &attr.value,
            Some(JSXAttributeValue::StringLiteral(literal)) if literal.value == "submit"
        ),
        None => semantic.nodes().ancestor_kinds(node.id()).any(
            |kind| matches!(kind, AstKind::JSXElement(form) if is_tag(&form.opening_element, "form")),
        ),
    }
}

fn reads_library_is_valid(expr: &Expression, semantic: &oxc_semantic::Semantic) -> bool {
    match expr.without_parentheses() {
        Expression::Identifier(id) => id.name == "isValid" && is_form_library_binding(id, semantic),
        Expression::StaticMemberExpression(member) => {
            member.property.name == "isValid"
                && root_identifier(&member.object)
                    .is_some_and(|root| is_form_library_binding(root, semantic))
        }
        Expression::UnaryExpression(unary) => reads_library_is_valid(&unary.argument, semantic),
        Expression::LogicalExpression(logical) => {
            reads_library_is_valid(&logical.left, semantic)
                || reads_library_is_valid(&logical.right, semantic)
        }
        Expression::BinaryExpression(binary) => {
            reads_library_is_valid(&binary.left, semantic)
                || reads_library_is_valid(&binary.right, semantic)
        }
        Expression::ConditionalExpression(conditional) => {
            reads_library_is_valid(&conditional.test, semantic)
                || reads_library_is_valid(&conditional.consequent, semantic)
                || reads_library_is_valid(&conditional.alternate, semantic)
        }
        _ => false,
    }
}

fn root_identifier<'b, 'a>(mut expr: &'b Expression<'a>) -> Option<&'b IdentifierReference<'a>> {
    loop {
        match expr {
            Expression::StaticMemberExpression(member) => expr = &member.object,
            Expression::Identifier(id) => return Some(id),
            _ => return None,
        }
    }
}

/// True when `id` binds a react-hook-form or Formik call result.
/// A `<Formik>` render-prop parameter counts too.
fn is_form_library_binding(id: &IdentifierReference, semantic: &oxc_semantic::Semantic) -> bool {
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
    match nodes.kind(declaration) {
        AstKind::VariableDeclarator(declarator) => matches!(
            &declarator.init,
            Some(Expression::CallExpression(call)) if matches!(
                &call.callee,
                Expression::Identifier(callee)
                    if resolves_to_import_from(callee, semantic, &["react-hook-form", "formik"])
            )
        ),
        AstKind::FormalParameter(_) => {
            // Skip `FormalParameters` and the function owning them.
            let mut outer = nodes
                .ancestor_kinds(declaration)
                .skip(2)
                .filter(|kind| !matches!(kind, AstKind::ParenthesizedExpression(_)));
            matches!(outer.next(), Some(AstKind::JSXExpressionContainer(_)))
                && matches!(
                    outer.next(),
                    Some(AstKind::JSXElement(parent)) if matches!(
                        &parent.opening_element.name,
                        JSXElementName::IdentifierReference(tag)
                            if resolves_to_import_from(tag, semantic, &["formik"])
                    )
                )
        }
        _ => false,
    }
}

fn is_tag(opening: &JSXOpeningElement, tag: &str) -> bool {
    matches!(&opening.name, JSXElementName::Identifier(name) if name.name == tag)
}

fn find_attr<'a>(
    opening: &'a JSXOpeningElement<'a>,
    name: &str,
) -> Option<&'a oxc_ast::ast::JSXAttribute<'a>> {
    opening
        .attributes
        .iter()
        .filter_map(JSXAttributeItem::as_attribute)
        .find(|attr| attr.is_identifier(name))
}
