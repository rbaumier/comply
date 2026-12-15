use super::META;
use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_conditionally_mounted_live_regions() {
    let src = r#"
export const Feedback = ({ err, ok, msg, items }) => (
  <form>
    {err && <div aria-live="polite">{err}</div>}
    {err && (<div aria-live="assertive">{err}</div>)}
    {ok ? <p role="status">{msg}</p> : null}
    {ok ? null : <ul role="log">{items}</ul>}
  </form>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [4, 5, 6, 7], "{diagnostics:?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.rule_id == "a11y-live-region-always-rendered")
    );
    assert!(META.remediation.contains("mounted") && META.remediation.contains("sr-only"));
}

#[test]
fn flags_hidden_live_regions() {
    let src = r#"
export const Feedback = ({ err, msg }) => (
  <form>
    <p role="status" className="hidden">{msg}</p>
    <div aria-live="polite" hidden>{msg}</div>
    <div aria-live="polite" hidden={true}>{msg}</div>
    <div aria-live="polite" style={{ display: "none" }}>{msg}</div>
    <div aria-live="polite" style={{ visibility: "hidden" }}>{msg}</div>
    <div aria-live="polite" className="text-sm invisible">{msg}</div>
    {err && <div aria-live="polite" hidden>{err}</div>}
  </form>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [4, 5, 6, 7, 8, 9, 10], "{diagnostics:?}");
}

#[test]
fn ignores_always_mounted_and_out_of_scope_regions() {
    let src = r#"
export const Feedback = ({ err, msg, cond }) => (
  <form>
    <div aria-live="polite" className="sr-only">{msg}</div>
    <div aria-live="polite">{err && <span>{err}</span>}</div>
    {err && <div role="alert">{err}</div>}
    {err && <div aria-live="off">{err}</div>}
    <div aria-live="polite" className={clsx("hidden")}>{msg}</div>
    <div aria-live="polite" hidden={false}>{msg}</div>
    {cond && <div className="hidden">x</div>}
  </form>
);
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
