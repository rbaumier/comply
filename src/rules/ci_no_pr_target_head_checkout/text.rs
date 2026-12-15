//! Flags PR-head `ref:` values in `pull_request_target` workflows.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers::{pair_key_text, pair_scalar_value};

const PR_HEAD_REFS: &[&str] = &[
    "github.event.pull_request.head.sha",
    "github.event.pull_request.head.ref",
    "github.head_ref",
    "refs/pull/",
];

crate::ast_check! { on ["block_mapping_pair"] prefilter = ["pull_request_target"] => |node, source, ctx, diagnostics|
    if pair_key_text(node, source).as_deref() != Some("ref") { return; }
    let Some(value) = pair_scalar_value(node, source) else { return; };
    if !PR_HEAD_REFS.iter().any(|marker| value.contains(marker)) { return; }
    // Unit tests skip the engine prefilter.
    if !ctx.source_contains("pull_request_target") { return; }
    let Some(value_node) = node.named_child(1) else { return; };
    let pos = value_node.start_position();
    diagnostics.push(Diagnostic {
        path: std::sync::Arc::clone(&ctx.path_arc),
        line: pos.row.saturating_add(1),
        column: pos.column.saturating_add(1),
        rule_id: "ci-no-pr-target-head-checkout".into(),
        message: format!(
            "`ref: {value}` checks out the pull request's head in a `pull_request_target` workflow — fork code runs with secrets."
        ),
        severity: Severity::Error,
        span: Some((value_node.byte_range().start, value_node.byte_range().len())),
    });
}

#[cfg(test)]
impl crate::rules::test_helpers::RunRule for Check {
    fn meta(&self) -> &'static crate::rules::meta::RuleMeta {
        &super::META
    }
    fn execute_with_ctx(
        &self,
        src: &str,
        path: &std::path::Path,
        project: &crate::project::ProjectCtx,
        file: &crate::rules::file_ctx::FileCtx,
    ) -> Vec<crate::diagnostic::Diagnostic> {
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, ".github/workflows/ci.yml")
    }

    #[test]
    fn flags_head_sha_checkout_under_scalar_trigger() {
        let yaml = "on: pull_request_target\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          ref: ${{ github.event.pull_request.head.sha }}\n";
        let diagnostics = run(yaml);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "ci-no-pr-target-head-checkout");
        assert_eq!(diagnostics[0].line, 8);
        let remediation = super::super::META.remediation;
        assert!(remediation.contains("`pull_request`") && remediation.contains("`workflow_run`"));
    }

    #[test]
    fn flags_head_ref_under_list_trigger() {
        let yaml = "on: [push, pull_request_target]\njobs:\n  build:\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          ref: ${{ github.head_ref }}\n";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_each_pr_head_checkout_under_map_trigger() {
        let yaml = "on:\n  pull_request_target:\n    types: [opened]\njobs:\n  build:\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          ref: ${{ github.event.pull_request.head.ref }}\n      - uses: actions/checkout@v4\n        with:\n          ref: refs/pull/${{ github.event.number }}/merge\n      - uses: actions/checkout@v4\n        with:\n          ref: refs/pull/${{ github.event.number }}/head\n";
        assert_eq!(run(yaml).len(), 3);
    }

    #[test]
    fn silent_under_pull_request_trigger() {
        let yaml = "on: pull_request\njobs:\n  build:\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          ref: ${{ github.event.pull_request.head.sha }}\n";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn silent_on_checkout_without_ref() {
        let yaml = "on: pull_request_target\njobs:\n  build:\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          fetch-depth: 0\n";
        assert!(run(yaml).is_empty());
    }
}
