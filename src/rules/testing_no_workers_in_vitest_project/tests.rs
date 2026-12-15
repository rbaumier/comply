use super::oxc_typescript::Check;
use crate::rules::test_helpers::{run_rule, run_rule_in_indexed_files};

const PROJECT_WORKERS: &str = r#"import { defineConfig } from "vitest/config";
export default defineConfig({
  test: {
    projects: [{ test: { name: "unit", maxWorkers: 2 } }],
  },
});
"#;

#[test]
fn flags_max_workers_in_projects_entry() {
    let diagnostics = run_rule(&Check, PROJECT_WORKERS, "vitest.config.ts");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].line, 4);
    assert!(diagnostics[0].message.contains("root config"));
    assert!(diagnostics[0].message.contains("separate Vitest"));
}

#[test]
fn flags_min_workers_in_define_workspace_entry() {
    let src = r#"import { defineWorkspace } from "vitest/config";
export default defineWorkspace([
  { test: { name: "a", minWorkers: 1 } },
]);
"#;
    let diagnostics = run_rule(&Check, src, "vitest.workspace.ts");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [3], "{diagnostics:?}");
}

#[test]
fn root_test_workers_stay_silent() {
    let src = r#"export default defineConfig({
  test: { maxWorkers: 2, minWorkers: 1, projects: [{ test: { name: "u" } }] },
});
"#;
    assert!(run_rule(&Check, src, "vitest.config.ts").is_empty());
}

#[test]
fn both_keys_in_one_entry_flag_once_each() {
    let src = r#"export default defineConfig({
  test: {
    projects: [{
      test: {
        maxWorkers: 4,
        minWorkers: 1,
      },
    }],
  },
});
"#;
    let diagnostics = run_rule(&Check, src, "vitest.config.ts");
    let lines: Vec<usize> = diagnostics.iter().map(|d| d.line).collect();
    assert_eq!(lines, [5, 6], "{diagnostics:?}");
}

#[test]
fn vitest_4_project_workers_stay_silent() {
    let diagnostics = run_rule_in_indexed_files(
        &Check,
        &[
            ("package.json", r#"{"devDependencies":{"vitest":"^4.0.0"}}"#),
            ("vitest.config.ts", PROJECT_WORKERS),
        ],
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
