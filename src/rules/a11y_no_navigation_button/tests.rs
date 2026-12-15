use super::oxc_typescript::Check;
use crate::rules::test_helpers::run_rule;

#[test]
fn flags_buttons_that_only_navigate() {
    let src = r#"
import { useRouter } from "next/navigation";
import { useRouter as usePagesRouter } from "next/router";
import { useNavigate } from "react-router-dom";
import { useNavigate as useTanstackNavigate } from "@tanstack/react-router";
export const Nav = () => {
  const router = useRouter();
  const pages = usePagesRouter();
  const nav = useNavigate();
  const navigate = useTanstackNavigate();
  return (
    <div>
      <button type="button" onClick={() => router.push("/a")}>A</button>
      <button type="button" onClick={() => pages.replace("/a")}>A</button>
      <button type="button" onClick={() => nav("/a")}>A</button>
      <button type="button" onClick={() => navigate({ to: "/a" })}>A</button>
      <button type="button" onClick={() => { window.location.href = "/h" }}>H</button>
      <button type="button" onClick={function () { location.assign("/h") }}>H</button>
    </div>
  );
};
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [13, 14, 15, 16, 17, 18], "{diagnostics:?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.rule_id == "a11y-no-navigation-button")
    );
}

#[test]
fn ignores_non_navigation_buttons() {
    let src = r#"
import { useRouter } from "next/navigation";
import { useNavigate, useSubmit, useSearchParams } from "react-router-dom";
import { useRouter as useVueRouter } from "vue-router";
function push(p) {}
function useLocalNavigate() { return (p) => p; }
export const Nav = ({ location }) => {
  const router = useRouter();
  const nav = useNavigate();
  const submit = useSubmit();
  const [params, setParams] = useSearchParams();
  const vue = useVueRouter();
  const local = useLocalNavigate();
  return (
    <div>
      <button onClick={async () => { await save(); router.push("/a") }}>A</button>
      <button onClick={() => { track("x"); nav("/a") }}>A</button>
      <button onClick={() => confirm("?") && router.push("/a")}>A</button>
      <button onClick={() => push("/a")}>A</button>
      <button onClick={() => vue.push("/a")}>A</button>
      <button onClick={() => local("/a")}>A</button>
      <button onClick={() => location.assign("/a")}>A</button>
      <button type="submit" onClick={() => router.push("/a")}>A</button>
      <button type={"submit"} onClick={() => router.push("/a")}>A</button>
      <button onClick={() => submit(params, { method: "post" })}>A</button>
      <button onClick={() => setParams({ q: "x" })}>A</button>
      <button onClick={() => nav(-1)}>Back</button>
      <Button onClick={() => router.push("/a")}>A</Button>
    </div>
  );
};
"#;
    let diagnostics = run_rule(&Check, src, "x.tsx");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
