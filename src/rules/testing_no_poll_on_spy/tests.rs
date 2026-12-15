use super::oxc_typescript::Check;
use crate::diagnostic::Diagnostic;
use crate::rules::test_helpers::run_rule;

fn run(src: &str) -> Vec<Diagnostic> {
    run_rule(&Check, src, "x.test.ts")
}

#[test]
fn flags_wait_for_on_every_mock_form() {
    let src = r#"
const a = vi.fn();
const b = vi.spyOn(api, "save");
const c = jest.fn();
const d = vi.fn().mockResolvedValue(1);
let e;
beforeEach(() => { e = vi.fn(); });
it("saves", async () => {
  await vi.waitFor(() => expect(a).toHaveBeenCalled());
  await vi.waitFor(() => expect(b).toHaveBeenCalledOnce());
  await vi.waitUntil(() => expect(c).toHaveBeenCalled());
  await vi.waitFor(function () { expect(d).toHaveBeenCalled(); });
  await vi.waitFor(() => expect(e).toHaveBeenCalled());
});
"#;
    let diagnostics = run(src);
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [9, 10, 11, 12, 13], "{diagnostics:?}");
    assert!(diagnostics[0].message.contains("await"), "{diagnostics:?}");
}

#[test]
fn flags_expect_poll_on_mock_records() {
    for poll in [
        "await expect.poll(() => s.mock.calls.length).toBe(1);",
        "await expect.poll(() => s.mock.results[0]).toBeDefined();",
        "await expect.poll(() => s).toHaveBeenCalled();",
        "await vi.waitUntil(() => s.mock.calls.length > 0);",
    ] {
        let src = format!("const s = vi.fn();\nit('x', async () => {{ {poll} }});");
        assert_eq!(run(&src).len(), 1, "{poll}");
    }
}

#[test]
fn silent_on_real_state_polls() {
    let src = r#"
const s = vi.fn();
it("renders", async () => {
  await vi.waitFor(() => expect(screen.getByText("ok")).toBeTruthy());
  await expect.poll(() => store.count).toBe(1);
  await expect.poll(() => load()).toBe(1);
  await vi.waitFor(() => {
    expect(s).toHaveBeenCalled();
    expect(screen.getByText("ok")).toBeTruthy();
  });
});
"#;
    let diagnostics = run(src);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn silent_on_non_mock_bindings() {
    let non_mocks = r#"
import { waitFor } from "@testing-library/react";
import { imported } from "./api";
const spy = { calls: [] };
const m = vi.mocked(imported);
const s = vi.fn();
it("x", async () => {
  await vi.waitFor(() => expect(spy).toHaveBeenCalled());
  await expect.poll(() => spy.mock.calls.length).toBe(1);
  await vi.waitFor(() => expect(m).toHaveBeenCalled());
  await waitFor(() => expect(s).toHaveBeenCalled());
});
"#;
    let diagnostics = run(non_mocks);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let local_vi = r"
const vi = { waitFor, fn: () => 1 };
const s = vi.fn();
it('x', async () => { await vi.waitFor(() => expect(s).toHaveBeenCalled()); });
";
    let diagnostics = run(local_vi);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
