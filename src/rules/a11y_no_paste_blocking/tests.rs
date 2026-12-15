use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_handlers_that_only_block_paste() {
    let src = r#"
const block = (e) => e.preventDefault();
function stop(e) { e.preventDefault() }
export const Form = () => (
  <form>
    <input onPaste={(e) => e.preventDefault()} />
    <textarea onPaste={(e) => { e.preventDefault(); return false; }} />
    <OtpField onPaste={block} />
    <input onPaste={stop} />
  </form>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [6, 7, 8, 9], "{diagnostics:?}");
    assert!(diagnostics.iter().all(|d| d.rule_id == "a11y-no-paste-blocking"));
}

#[test]
fn ignores_handlers_that_use_the_paste() {
    let src = r#"
export const Otp = () => (
  <form>
    <input onPaste={(e) => { e.preventDefault(); fill(e.clipboardData.getData("text")) }} />
    <input onPaste={(e) => { e.preventDefault(); setValue(x) }} />
  </form>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn ignores_out_of_scope_shapes() {
    let src = r#"
import { block } from "./h";
export const Form = () => (
  <form>
    <input onCopy={(e) => e.preventDefault()} />
    <input onCut={(e) => e.preventDefault()} />
    <input onPaste={block} />
    <input onPaste={(e) => other.preventDefault()} />
  </form>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
