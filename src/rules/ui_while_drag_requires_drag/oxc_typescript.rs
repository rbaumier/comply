use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::{byte_offset_to_line_col, is_motion_component};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{JSXAttributeItem, JSXAttributeValue, JSXExpression};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXOpeningElement]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["whileDrag"])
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
        if !is_motion_component(opening, semantic) {
            return;
        }
        // A spread may forward `drag`.
        if opening
            .attributes
            .iter()
            .any(|item| matches!(item, JSXAttributeItem::SpreadAttribute(_)))
        {
            return;
        }
        let mut attributes = opening
            .attributes
            .iter()
            .filter_map(JSXAttributeItem::as_attribute);
        let Some(while_drag) = attributes
            .clone()
            .find(|attr| attr.is_identifier("whileDrag"))
        else {
            return;
        };
        let is_drag_enabled = attributes
            .find(|attr| attr.is_identifier("drag"))
            .is_some_and(|drag| {
                !matches!(
                    &drag.value,
                    Some(JSXAttributeValue::ExpressionContainer(container))
                        if matches!(
                            &container.expression,
                            JSXExpression::BooleanLiteral(literal) if !literal.value
                        )
                )
            });
        if is_drag_enabled {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, while_drag.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: "`whileDrag` never applies: this element has no enabled `drag` prop.".into(),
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
