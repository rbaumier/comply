use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    Expression, JSXAttribute, JSXAttributeItem, JSXAttributeValue, JSXExpression,
    JSXOpeningElement, LogicalOperator, ObjectPropertyKind,
};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXElement]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["aria-live", "role="])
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
        let is_live_region = matches!(
            literal_attr(opening, "aria-live"),
            Some("polite" | "assertive")
        ) || matches!(literal_attr(opening, "role"), Some("status" | "log"));
        let is_unannounced = is_conditionally_mounted(node, semantic) || is_hidden(opening);
        if !is_live_region || !is_unannounced {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, opening.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "This live region is mounted conditionally or hidden, so screen readers \
                      miss its updates."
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

fn is_conditionally_mounted<'a>(
    node: &oxc_semantic::AstNode<'a>,
    semantic: &'a oxc_semantic::Semantic<'a>,
) -> bool {
    let nodes = semantic.nodes();
    let mut parent = nodes.parent_node(node.id());
    while matches!(parent.kind(), AstKind::ParenthesizedExpression(_)) {
        parent = nodes.parent_node(parent.id());
    }
    match parent.kind() {
        AstKind::LogicalExpression(logical) => logical.operator == LogicalOperator::And,
        AstKind::ConditionalExpression(_) => true,
        _ => false,
    }
}

fn is_hidden(opening: &JSXOpeningElement) -> bool {
    let has_hidden_class = literal_attr(opening, "className").is_some_and(|classes| {
        classes
            .split_whitespace()
            .any(|c| matches!(c, "hidden" | "invisible"))
    });
    // React renders no `hidden` attribute for `hidden={false}`.
    let has_hidden_attr = find_attr(opening, "hidden").is_some_and(|attr| {
        !matches!(
            &attr.value,
            Some(JSXAttributeValue::ExpressionContainer(container))
                if matches!(&container.expression, JSXExpression::BooleanLiteral(flag) if !flag.value)
        )
    });
    has_hidden_class || has_hidden_attr || has_hiding_style(opening)
}

fn has_hiding_style(opening: &JSXOpeningElement) -> bool {
    let Some(JSXAttributeValue::ExpressionContainer(container)) =
        find_attr(opening, "style").and_then(|attr| attr.value.as_ref())
    else {
        return false;
    };
    let JSXExpression::ObjectExpression(style) = &container.expression else {
        return false;
    };
    style.properties.iter().any(|prop| {
        let ObjectPropertyKind::ObjectProperty(prop) = prop else {
            return false;
        };
        let Expression::StringLiteral(value) = &prop.value else {
            return false;
        };
        (prop.key.is_specific_static_name("display") && value.value == "none")
            || (prop.key.is_specific_static_name("visibility") && value.value == "hidden")
    })
}

fn find_attr<'a>(opening: &'a JSXOpeningElement<'a>, name: &str) -> Option<&'a JSXAttribute<'a>> {
    opening
        .attributes
        .iter()
        .filter_map(JSXAttributeItem::as_attribute)
        .find(|attr| attr.is_identifier(name))
}

fn literal_attr<'a>(opening: &'a JSXOpeningElement<'a>, name: &str) -> Option<&'a str> {
    match &find_attr(opening, name)?.value {
        Some(JSXAttributeValue::StringLiteral(literal)) => Some(literal.value.as_str()),
        _ => None,
    }
}
