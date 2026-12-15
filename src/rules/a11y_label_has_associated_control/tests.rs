use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_html_for_naming_no_rendered_id() {
    let src = r#"export function Field() {
  return <div><label htmlFor="email">Email</label><input id="e-mail" /></div>;
}"#;
    let diagnostics = run_rule(&Check, src, "t.tsx");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0].message.contains("\"email\""),
        "{}",
        diagnostics[0].message
    );
}

fn assert_no_diagnostics(src: &str) {
    let diagnostics = run_rule(&Check, src, "t.tsx");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn allows_label_only_component_beside_literal_form() {
    assert_no_diagnostics(
        r#"export function EmailLabel() { return <label htmlFor="email">Email</label>; }
export function Other() { return <input id="x" />; }"#,
    );
}

#[test]
fn allows_html_for_matching_intrinsic_id() {
    assert_no_diagnostics(
        r#"export function F() {
  return <div><label htmlFor="email"/><input id="email"/></div>;
}"#,
    );
}

#[test]
fn allows_component_without_id_that_may_render_target() {
    assert_no_diagnostics(
        r#"export function F() {
  return <div><label htmlFor="email"/><input id="x"/><EmailField /></div>;
}"#,
    );
}

#[test]
fn allows_dynamic_id_on_any_element() {
    assert_no_diagnostics(
        r#"export function F() {
  return <div><label htmlFor="email"/><input id={fieldId}/></div>;
}"#,
    );
}

#[test]
fn allows_dynamic_html_for() {
    assert_no_diagnostics(
        r#"export function F() {
  return <div><label htmlFor={id}/><input /></div>;
}"#,
    );
}

#[test]
fn allows_label_only_component() {
    assert_no_diagnostics(
        r#"function EmailLabel() { return <label htmlFor="email">Email</label> }"#,
    );
}

#[test]
fn allows_spread_props_in_component() {
    assert_no_diagnostics(
        r#"export function F() {
  return <div><label htmlFor="email"/><input id="x"/><input {...rest}/></div>;
}"#,
    );
}

#[test]
fn allows_children_expression_in_component() {
    assert_no_diagnostics(
        r#"function F({children}) { return <div><label htmlFor="email"/><input id="x"/>{children}</div> }"#,
    );
}
