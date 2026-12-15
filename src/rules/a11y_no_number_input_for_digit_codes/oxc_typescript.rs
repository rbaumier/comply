//! a11y-no-number-input-for-digit-codes oxc backend.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXElementName};
use std::sync::Arc;

/// Autocomplete tokens naming a digit string, not a quantity.
const DIGIT_AUTOCOMPLETE_TOKENS: &[&str] = &[
    "one-time-code",
    "cc-number",
    "cc-csc",
    "cc-exp",
    "cc-exp-month",
    "cc-exp-year",
    "postal-code",
    "tel",
    "tel-national",
    "tel-local",
];

/// Attributes browsers ignore on a number input.
const STRING_ONLY_ATTRIBUTES: &[&str] = &["maxLength", "minLength", "pattern"];

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXOpeningElement]
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        _semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::JSXOpeningElement(opening) = node.kind() else {
            return;
        };
        let JSXElementName::Identifier(tag) = &opening.name else {
            return;
        };
        if tag.name.as_str() != "input" {
            return;
        }

        let mut is_number = false;
        let mut trigger = None;
        let named_attributes = opening.attributes.iter().filter_map(|attribute_item| {
            let JSXAttributeItem::Attribute(attr) = attribute_item else {
                return None;
            };
            let JSXAttributeName::Identifier(name) = &attr.name else {
                return None;
            };
            let literal = match &attr.value {
                Some(JSXAttributeValue::StringLiteral(lit)) => Some(lit.value.as_str()),
                _ => None,
            };
            Some((name.name.as_str(), literal))
        });
        for (name, literal) in named_attributes {
            if name == "type" {
                is_number = literal.is_some_and(|value| value.eq_ignore_ascii_case("number"));
            } else if STRING_ONLY_ATTRIBUTES
                .iter()
                .any(|attribute| name.eq_ignore_ascii_case(attribute))
            {
                trigger.get_or_insert_with(|| format!("`{name}`"));
            } else if name.eq_ignore_ascii_case("autoComplete")
                && let Some(token) = literal.and_then(|value| {
                    value.split_whitespace().find(|token| {
                        DIGIT_AUTOCOMPLETE_TOKENS
                            .iter()
                            .any(|digit| token.eq_ignore_ascii_case(digit))
                    })
                })
            {
                trigger.get_or_insert_with(|| format!("`{name}=\"{token}\"`"));
            }
        }

        let Some(trigger) = trigger.filter(|_| is_number) else {
            return;
        };
        let (line, column) = byte_offset_to_line_col(ctx.source, opening.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: format!(
                "`<input type=\"number\">` with {trigger} holds a digit string; \
                 use `type=\"text\" inputMode=\"numeric\"`."
            ),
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
