use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_constant_layout_id_on_every_item() {
    let src = r#"
import { motion } from "motion/react";
import * as m from "motion/react-m";
const prefix = "card";
export const A = ({ items }) => items.map((it) => <motion.li key={it.id} layoutId="card" />);
export const B = ({ items }) => items.map((it) => <m.li key={it.id} layoutId={prefix} />);
export const C = ({ items }) =>
  items.map((it) => {
    return <motion.li key={it.id} layoutId={"card"} />;
  });
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [5, 6, 9], "{diagnostics:?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.rule_id == "ui-no-constant-layout-id-in-map")
    );
}

#[test]
fn ignores_per_item_conditional_and_non_motion() {
    let src = r#"
import { motion } from "framer-motion";
export const Silent = ({ items, tabs, active, sel }) => (
  <ul>
    {items.map((it) => <motion.li key={it.id} layoutId={`card-${it.id}`} />)}
    {items.map((it, i) => <motion.li key={it.id} layoutId={i} />)}
    {items.map((it) => {
      const key = it.id;
      return <motion.li key={key} layoutId={key} />;
    })}
    {tabs.map((t) => <button key={t}>{t}{active === t && <motion.div layoutId="underline" />}</button>)}
    {tabs.map((t) => (active === t ? <motion.div key={t} layoutId="underline" /> : null))}
    {tabs.map((t) => {
      if (sel) return <motion.div key={t} layoutId="u" />;
      return null;
    })}
    {items.forEach((it) => <motion.li layoutId="card" />)}
    {items.map((it) => <List key={it.id} render={() => <motion.li layoutId="card" />} />)}
    <motion.div layoutId="card" />
  </ul>
);
"#;
    let local_motion = r#"
const motion = { li: "li" };
export const Local = ({ items }) => items.map((it) => <motion.li layoutId="card" />);
"#;
    for source in [src, local_motion] {
        let diagnostics = run_rule(&Check, source, "x.tsx");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }
}
