use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_while_drag_without_enabled_drag() {
    let src = r#"
import { motion } from "framer-motion";
import * as m from "motion/react-m";

export function Cards() {
  return (
    <>
      <motion.div whileDrag={{ scale: 1.1 }} />
      <motion.div drag={false} whileDrag={{ scale: 1.1 }} />
      <m.div whileDrag={{ scale: 1.1 }} />
    </>
  );
}
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [8, 9, 10], "{diagnostics:?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.rule_id == "ui-while-drag-requires-drag")
    );
}

#[test]
fn ignores_enabled_drag_spread_and_non_motion() {
    let enabled_or_spread = r#"
import { motion } from "motion/react";

export function Cards({ axis, locked, ...rest }) {
  return (
    <>
      <motion.div drag whileDrag={{ scale: 1.1 }} />
      <motion.div drag="x" whileDrag={{ scale: 1.1 }} />
      <motion.div drag="y" whileDrag={{ scale: 1.1 }} />
      <motion.div drag={"x"} whileDrag={{ scale: 1.1 }} />
      <motion.div drag={axis} whileDrag={{ scale: 1.1 }} />
      <motion.div drag={!locked} whileDrag={{ scale: 1.1 }} />
      <motion.div {...rest} whileDrag={{ scale: 1.1 }} />
      <motion.div whileDrag={{ scale: 1.1 }} {...rest} />
      <div whileDrag={{}} />
    </>
  );
}
"#;
    let local_motion = r#"
const motion = { div: "div" };
export const Card = () => <motion.div whileDrag={{}} />;
"#;
    let other_module = r#"
import { motion } from "./my-motion";
export const Card = () => <motion.div whileDrag={{}} />;
"#;
    for src in [enabled_or_spread, local_motion, other_module] {
        let diagnostics = run_rule(&Check, src, "x.tsx");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }
}
