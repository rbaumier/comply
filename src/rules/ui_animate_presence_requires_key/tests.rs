use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn ternary_branches_need_keys() {
    let keyless = r#"
export const Steps = ({ step }) => (
  <AnimatePresence>
    {step === 1 ? (
      <motion.div exit={{ opacity: 0 }} />
    ) : <motion.div exit={{ opacity: 0 }} />}
  </AnimatePresence>
);
"#;
    let diagnostics = run_rule(&Check, keyless, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [5, 6], "{diagnostics:?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.rule_id == "ui-animate-presence-requires-key")
    );

    let keyed = keyless
        .replacen("<motion.div", "<motion.div key=\"a\"", 1)
        .replacen(") : <motion.div", ") : <motion.div key=\"b\"", 1);
    let keyed_diagnostics = run_rule(&Check, &keyed, "x.tsx");
    assert!(keyed_diagnostics.is_empty(), "{keyed_diagnostics:?}");
}

#[test]
fn flags_keyless_sibling_slots() {
    let src = r#"
export const Panels = ({ a, b }) => (
  <AnimatePresence>
    {a && <motion.div />}
    {b && <motion.p />}
  </AnimatePresence>
);
"#;
    let lines: Vec<usize> = run_rule(&Check, src, "x.tsx")
        .iter()
        .map(|d| d.line)
        .collect();
    assert_eq!(lines, [4, 5]);
}

#[test]
fn ignores_lone_mapped_and_nested_children() {
    let src = r#"
export const Quiet = ({ open, items, step }) => (
  <>
    <AnimatePresence>{open && <motion.div />}</AnimatePresence>
    <AnimatePresence>{open ? <motion.div /> : null}</AnimatePresence>
    <AnimatePresence>
      {items.map((i) => <motion.li />)}
      <motion.div />
    </AnimatePresence>
    <AnimatePresence>
      <div>{step ? <motion.div /> : <motion.p />}</div>
    </AnimatePresence>
    <div>{step ? <motion.div /> : <motion.p />}</div>
  </>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
