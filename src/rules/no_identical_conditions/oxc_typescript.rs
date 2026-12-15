//! no-identical-conditions oxc backend — flag duplicate conditions in
//! if/else-if chains.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::Statement;
use oxc_span::{GetSpan, Span};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::IfStatement]
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        for span in duplicate_condition_spans(node, semantic, ctx.source) {
            let (line, column) = byte_offset_to_line_col(ctx.source, span.start as usize);
            let trimmed = span
                .source_text(ctx.source)
                .trim_start_matches('(')
                .trim_end_matches(')');
            diagnostics.push(Diagnostic {
                path: Arc::clone(&ctx.path_arc),
                line,
                column,
                rule_id: super::META.id.into(),
                message: format!("Duplicate condition `{}` in if/else-if chain.", trimmed),
                severity: Severity::Error,
                span: None,
            });
        }
    }
}

/// Spans of the conditions repeating an earlier one.
///
/// Only a chain-head `if` yields spans.
pub(crate) fn duplicate_condition_spans(
    node: &oxc_semantic::AstNode<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    source: &str,
) -> Vec<Span> {
    let AstKind::IfStatement(stmt) = node.kind() else {
        return Vec::new();
    };
    if let AstKind::IfStatement(_) = semantic.nodes().parent_node(node.id()).kind() {
        return Vec::new();
    }

    let mut conditions: Vec<&str> = Vec::new();
    let mut duplicates = Vec::new();
    let mut current = Some(stmt);
    while let Some(if_node) = current {
        let span = if_node.test.span();
        let cond_text = span.source_text(source);
        if conditions.contains(&cond_text) {
            duplicates.push(span);
        }
        conditions.push(cond_text);
        current = match &if_node.alternate {
            Some(Statement::IfStatement(next_if)) => Some(next_if),
            _ => None,
        };
    }
    duplicates
}
