use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::{byte_offset_to_line_col, resolves_to_import_from, span_contains};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    Expression, JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXElementName,
    JSXExpression, JSXMemberExpressionObject,
};
use std::sync::Arc;

/// Modules exporting the `motion` / `m` component factories.
const MOTION_MODULES: &[&str] = &[
    "framer-motion",
    "motion/react",
    "motion/react-client",
    "motion/react-m",
];

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXOpeningElement]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["layoutId"])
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
        let JSXElementName::MemberExpression(tag) = &opening.name else {
            return;
        };
        let JSXMemberExpressionObject::IdentifierReference(factory) = &tag.object else {
            return;
        };
        if !resolves_to_import_from(factory, semantic, MOTION_MODULES) {
            return;
        }
        let Some(value) = opening.attributes.iter().find_map(|item| match item {
            JSXAttributeItem::Attribute(attr)
                if matches!(&attr.name, JSXAttributeName::Identifier(id) if id.name == "layoutId") =>
            {
                attr.value.as_ref()
            }
            _ => None,
        }) else {
            return;
        };
        let mut ancestors = semantic.nodes().ancestor_kinds(node.id());
        let callback_span = loop {
            let Some(kind) = ancestors.next() else { return };
            match kind {
                // A conditional render keeps one instance alive at a time.
                AstKind::ConditionalExpression(_)
                | AstKind::LogicalExpression(_)
                | AstKind::IfStatement(_)
                | AstKind::SwitchCase(_) => return,
                AstKind::ArrowFunctionExpression(arrow) => break arrow.span,
                AstKind::Function(func) => break func.span,
                _ => {}
            }
        };
        let Some(AstKind::CallExpression(call)) = ancestors.next() else {
            return;
        };
        if !matches!(&call.callee, Expression::StaticMemberExpression(member) if member.property.name == "map")
        {
            return;
        }
        let is_constant = match value {
            JSXAttributeValue::StringLiteral(_) => true,
            JSXAttributeValue::ExpressionContainer(container) => match &container.expression {
                JSXExpression::StringLiteral(_) => true,
                JSXExpression::Identifier(id) => id.reference_id.get().is_some_and(|ref_id| {
                    let scoping = semantic.scoping();
                    scoping
                        .get_reference(ref_id)
                        .symbol_id()
                        .is_some_and(|sym| !span_contains(callback_span, scoping.symbol_span(sym)))
                }),
                _ => false,
            },
            _ => false,
        };
        if !is_constant {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, opening.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "Every item of this `.map()` shares one `layoutId`; derive it from the item."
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
