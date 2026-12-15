use super::META;
use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_destructured_use_form_is_valid() {
    let src = r#"
import { useForm } from "react-hook-form";

export function Signup() {
  const { formState: { isValid } } = useForm();
  return (
    <form>
      <button type="submit" disabled={!isValid}>Save</button>
    </form>
  );
}
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [8], "{diagnostics:?}");
    assert_eq!(diagnostics[0].rule_id, "ui-no-submit-disabled-until-valid");
    assert!(
        META.remediation.contains("enabled")
            && META.remediation.contains("submit")
            && META.remediation.contains("first error")
    );
}

fn flagged_lines(src: &str) -> Vec<usize> {
    run_rule(&Check, src, "x.tsx")
        .iter()
        .map(|d| d.line)
        .collect()
}

#[test]
fn flags_form_state_member_chain_mixed_with_pending() {
    let src = r#"
import { useForm } from "react-hook-form";

export function Signup({ isPending }) {
  const form = useForm();
  return (
    <form>
      <button type="submit" disabled={!form.formState.isValid || isPending}>Save</button>
    </form>
  );
}
"#;
    assert_eq!(flagged_lines(src), [8]);
}

#[test]
fn flags_formik_hook_context_and_render_prop() {
    let src = r#"
import { Formik, useFormik, useFormikContext } from "formik";

export function A() {
  const formik = useFormik({});
  return (
    <form>
      <button type="submit" disabled={!formik.isValid}>Save</button>
    </form>
  );
}

export function B() {
  const { isValid } = useFormikContext();
  return (
    <form>
      <button type="submit" disabled={!isValid}>Save</button>
    </form>
  );
}

export function C() {
  return (
    <Formik>
      {({ isValid }) => <form><button type="submit" disabled={!isValid}>Save</button></form>}
    </Formik>
  );
}

export function D() {
  return (
    <Formik>
      {(bag) => <form><button type="submit" disabled={!bag.isValid}>Save</button></form>}
    </Formik>
  );
}
"#;
    assert_eq!(flagged_lines(src), [8, 17, 25, 33]);
}

#[test]
fn ignores_submission_state_only() {
    let src = r#"
import { useForm } from "react-hook-form";
import { useFormik } from "formik";

const isValid = true;

export function A() {
  const { formState } = useForm();
  return (
    <form>
      <button type="submit" disabled={formState.isSubmitting}>Save</button>
    </form>
  );
}

export function B() {
  const formik = useFormik({});
  return (
    <form>
      <button type="submit" disabled={formik.isSubmitting}>Save</button>
    </form>
  );
}

export function C({ isPending }) {
  return (
    <form>
      <button type="submit" disabled={isPending}>Save</button>
    </form>
  );
}
"#;
    assert_eq!(flagged_lines(src), Vec::<usize>::new());
}

#[test]
fn ignores_is_valid_not_from_a_form_library() {
    let src = r#"
import { useForm } from "@tanstack/react-form";

export function A({ x }) {
  const isValid = check(x);
  return (
    <form>
      <button type="submit" disabled={!isValid}>Save</button>
    </form>
  );
}

export function B() {
  const form = useForm();
  return (
    <form>
      <button type="submit" disabled={!form.formState.isValid}>Save</button>
    </form>
  );
}

export function C({ isValid }) {
  return (
    <form>
      <button type="submit" disabled={!isValid}>Save</button>
    </form>
  );
}
"#;
    assert_eq!(flagged_lines(src), Vec::<usize>::new());
    let never_imported = r#"
export function D() {
  const { formState: { isValid } } = useForm();
  return (
    <form>
      <button type="submit" disabled={!isValid}>Save</button>
    </form>
  );
}
"#;
    assert_eq!(flagged_lines(never_imported), Vec::<usize>::new());
}

#[test]
fn judges_only_submit_buttons() {
    let src = r#"
import { useForm } from "react-hook-form";

export function A({ t }) {
  const { formState: { isValid } } = useForm();
  return (
    <div>
      <form>
        <button type="button" disabled={!isValid}>A</button>
        <Button type="submit" disabled={!isValid}>B</Button>
        <button type={t} disabled={!isValid}>C</button>
        <button disabled={!isValid}>D</button>
      </form>
      <button disabled={!isValid}>E</button>
    </div>
  );
}
"#;
    assert_eq!(flagged_lines(src), [12]);
}
