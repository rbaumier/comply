//! a11y-label-has-associated-control oxc backend.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXChild, JSXElement, JSXElementName,
    JSXOpeningElement,
};
use oxc_span::{GetSpan, Span};
use std::sync::Arc;

pub struct Check;

/// True for a native control or a possible wrapper.
fn tag_is_form_control_candidate(tag: &str) -> bool {
    if matches!(tag, "input" | "select" | "textarea" | "button") {
        return true;
    }
    // A wrapped component is deliberate implicit association (Base UI Radio).
    tag.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

/// True when a label descendant is a control candidate.
fn label_wraps_form_control<'a>(element: &'a JSXElement<'a>) -> bool {
    element
        .children
        .iter()
        .any(jsx_child_contains_form_control)
}

fn jsx_child_contains_form_control(child: &JSXChild<'_>) -> bool {
    match child {
        JSXChild::Element(elem) => {
            let tag = match &elem.opening_element.name {
                JSXElementName::Identifier(id) => Some(id.name.as_str()),
                JSXElementName::IdentifierReference(id) => Some(id.name.as_str()),
                JSXElementName::MemberExpression(m) => Some(m.property.name.as_str()),
                _ => None,
            };
            if let Some(t) = tag
                && tag_is_form_control_candidate(t)
            {
                return true;
            }
            elem.children.iter().any(jsx_child_contains_form_control)
        }
        JSXChild::Fragment(frag) => frag
            .children
            .iter()
            .any(jsx_child_contains_form_control),
        _ => false,
    }
}

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::JSXOpeningElement]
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

        let tag = match &opening.name {
            JSXElementName::Identifier(ident) => ident.name.as_str(),
            _ => return,
        };

        if tag != "label" {
            return;
        }

        let html_for = opening.attributes.iter().find_map(|attr_item| {
            let JSXAttributeItem::Attribute(attr) = attr_item else {
                return None;
            };
            let JSXAttributeName::Identifier(name_ident) = &attr.name else {
                return None;
            };
            matches!(name_ident.name.as_str(), "htmlFor" | "for").then_some(attr)
        });

        if let Some(attr) = html_for {
            if let Some(JSXAttributeValue::StringLiteral(target)) = &attr.value
                && dangling_html_for(target.value.as_str(), component_span(node, semantic), semantic)
            {
                let message = format!(
                    "`<label htmlFor=\"{}\">` names no `id` rendered in this component.",
                    target.value
                );
                report(ctx, opening.span.start, message, diagnostics);
            }
            return;
        }

        // The first `JSXElement` ancestor owns this label's children.
        for ancestor in semantic.nodes().ancestors(node.id()) {
            if let AstKind::JSXElement(element) = ancestor.kind() {
                if label_wraps_form_control(element) {
                    return;
                }
                break;
            }
        }

        report(
            ctx,
            opening.span.start,
            "`<label>` is missing `htmlFor` — associate it with a form control.".into(),
            diagnostics,
        );
    }
}

fn report(ctx: &CheckCtx, offset: u32, message: String, diagnostics: &mut Vec<Diagnostic>) {
    let (line, column) = byte_offset_to_line_col(ctx.source, offset as usize);
    diagnostics.push(Diagnostic {
        path: Arc::clone(&ctx.path_arc),
        line,
        column,
        rule_id: super::META.id.into(),
        message,
        severity: Severity::Error,
        span: None,
    });
}

/// The outermost enclosing function's span, else the whole file.
fn component_span(node: &oxc_semantic::AstNode<'_>, semantic: &oxc_semantic::Semantic<'_>) -> Span {
    semantic
        .nodes()
        .ancestors(node.id())
        .filter_map(|ancestor| match ancestor.kind() {
            AstKind::Function(function) => Some(function.span),
            AstKind::ArrowFunctionExpression(arrow) => Some(arrow.span),
            _ => None,
        })
        .last()
        .unwrap_or(Span::new(0, u32::MAX))
}

/// Whether a literal `id` equals `value`. `None` when unknowable.
fn literal_id_equals(opening: &JSXOpeningElement<'_>, value: &str) -> Option<bool> {
    opening.attributes.iter().try_fold(false, |is_equal, attribute_item| {
        let JSXAttributeItem::Attribute(attr) = attribute_item else {
            return None;
        };
        if !matches!(&attr.name, JSXAttributeName::Identifier(name) if name.name == "id") {
            return Some(is_equal);
        }
        let Some(JSXAttributeValue::StringLiteral(id)) = &attr.value else {
            return None;
        };
        Some(is_equal || id.value == value)
    })
}

fn has_expression_child(children: &[JSXChild<'_>]) -> bool {
    children
        .iter()
        .any(|child| matches!(child, JSXChild::ExpressionContainer(_)))
}

/// True when `scope` has a control but no `id == value`.
/// Components, spreads, dynamic ids and expression children answer false.
fn dangling_html_for(value: &str, scope: Span, semantic: &oxc_semantic::Semantic<'_>) -> bool {
    let mut has_control = false;
    let mut has_matching_id = false;
    let in_scope = semantic
        .nodes()
        .iter()
        .filter(|node| scope.contains_inclusive(node.kind().span()));
    for node in in_scope {
        match node.kind() {
            AstKind::JSXElement(element) if has_expression_child(&element.children) => return false,
            AstKind::JSXFragment(fragment) if has_expression_child(&fragment.children) => {
                return false;
            }
            AstKind::JSXOpeningElement(opening) => {
                let JSXElementName::Identifier(tag) = &opening.name else {
                    return false;
                };
                has_control |= matches!(
                    tag.name.as_str(),
                    "input" | "select" | "textarea" | "button" | "meter" | "output" | "progress"
                );
                let Some(is_equal) = literal_id_equals(opening, value) else {
                    return false;
                };
                has_matching_id |= is_equal;
            }
            _ => {}
        }
    }
    has_control && !has_matching_id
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
#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, src, "t.tsx")
    }

    #[test]
    fn flags_label_without_for_and_without_descendant_control() {
        let src = r#"const x = <label>Pick one</label>;"#;
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn allows_label_with_html_for() {
        let src = r#"const x = <label htmlFor="email">Email</label>;"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn allows_label_wrapping_native_input() {
        let src = r#"const x = <label><input type="email" /><span>Email</span></label>;"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn allows_label_wrapping_nested_native_input() {
        let src = r#"const x = <label><span><input /></span></label>;"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn allows_label_wrapping_capitalised_component() {
        // Regression for rbaumier/comply#12 — implicit association via
        // a descendant component (Base UI Radio, Checkbox, Switch, …).
        let src = r#"
            const x = <label className="...">
                <Radio value="a" />
                <span>{children}</span>
            </label>;
        "#;
        assert!(run(src).is_empty());
    }
}
