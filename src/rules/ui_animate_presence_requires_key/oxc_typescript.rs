//! OXC backend for ui-animate-presence-requires-key.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{Expression, JSXAttributeItem, JSXAttributeName, JSXChild, JSXElement};
use std::sync::Arc;

pub struct Check;

fn as_element<'b, 'a>(expr: &'b Expression<'a>) -> Option<&'b JSXElement<'a>> {
    match expr.without_parentheses() {
        Expression::JSXElement(element) => Some(element),
        _ => None,
    }
}

/// The elements a direct child can render; `.map(...)` and the rest yield none.
fn rendered<'b, 'a>(child: &'b JSXChild<'a>) -> Vec<&'b JSXElement<'a>> {
    let expr = match child {
        JSXChild::Element(element) => return vec![element],
        JSXChild::ExpressionContainer(container) => container.expression.as_expression(),
        _ => None,
    };
    match expr.map(Expression::without_parentheses) {
        Some(Expression::JSXElement(element)) => vec![element],
        Some(Expression::LogicalExpression(logical)) => {
            as_element(&logical.right).into_iter().collect()
        }
        Some(Expression::ConditionalExpression(cond)) => [&cond.consequent, &cond.alternate]
            .into_iter()
            .filter_map(as_element)
            .collect(),
        _ => Vec::new(),
    }
}

fn has_key(element: &JSXElement) -> bool {
    element.opening_element.attributes.iter().any(|attr| {
        matches!(attr, JSXAttributeItem::Attribute(a)
            if matches!(&a.name, JSXAttributeName::Identifier(name) if name.name == "key"))
    })
}

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXElement]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["AnimatePresence"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        _semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::JSXElement(presence) = node.kind() else {
            return;
        };
        if presence
            .opening_element
            .name
            .get_identifier_name()
            .as_deref()
            != Some("AnimatePresence")
        {
            return;
        }
        let slots: Vec<_> = presence
            .children
            .iter()
            .map(rendered)
            .filter(|slot| !slot.is_empty())
            .collect();
        let has_siblings = slots.len() >= 2;
        for slot in &slots {
            if !has_siblings && slot.len() < 2 {
                continue;
            }
            for element in slot.iter().filter(|element| !has_key(element)) {
                let (line, column) = byte_offset_to_line_col(
                    ctx.source,
                    element.opening_element.span.start as usize,
                );
                diagnostics.push(Diagnostic {
                    path: Arc::clone(&ctx.path_arc),
                    line,
                    column,
                    rule_id: super::META.id.into(),
                    message: "Direct child of <AnimatePresence> with siblings or swapped \
                              branches has no `key` — its exit animation will not run."
                        .into(),
                    severity: Severity::Error,
                    span: None,
                });
            }
        }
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
