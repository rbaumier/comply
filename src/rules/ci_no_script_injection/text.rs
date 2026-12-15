//! Flag attacker-controlled `${{ github.* }}` expressions inside a `run:` script.

use crate::diagnostic::Diagnostic;
use crate::rules::yaml_k8s_helpers::{pair_key_text, pair_value_node};

/// `github.event.*` field endings GitHub documents as attacker-controlled.
const UNTRUSTED_SUFFIXES: &[&str] = &[
    ".title",
    ".body",
    ".message",
    ".page_name",
    ".head.ref",
    ".head.label",
    ".head.repo.default_branch",
    ".author.email",
    ".author.name",
];

fn is_untrusted_context(token: &str) -> bool {
    token == "github.head_ref"
        || token
            .strip_prefix("github.event.")
            .is_some_and(|field| UNTRUSTED_SUFFIXES.iter().any(|s| field.ends_with(s)))
}

fn is_untrusted_expression(expression: &str) -> bool {
    expression
        .split(|c: char| !c.is_ascii_alphanumeric() && !"._[]*".contains(c))
        .any(is_untrusted_context)
}

crate::ast_check! { on ["block_mapping_pair"] prefilter = ["github."] => |node, source, ctx, diagnostics|
    if pair_key_text(node, source).as_deref() != Some("run") { return; }
    let Some(value) = pair_value_node(node) else { return; };
    let is_scalar = match value.kind() {
        "flow_node" => true,
        "block_node" => value.named_child(0).is_some_and(|c| c.kind() == "block_scalar"),
        _ => false,
    };
    if !is_scalar { return; }
    let Ok(script) = value.utf8_text(source) else { return; };
    for (open, _) in script.match_indices("${{") {
        let Some(expression) = script[open..].split_inclusive("}}").next().filter(|e| e.ends_with("}}")) else { break; };
        if !is_untrusted_expression(expression) { continue; }
        diagnostics.push(Diagnostic::at_offset(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            (value.start_byte().saturating_add(open), expression.len()),
            super::META.id,
            format!(
                "`{expression}` is expanded into the `run:` script — a crafted value runs as shell code."
            ),
            super::META.severity,
        ));
    }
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
    use crate::rules::test_helpers::{run_rule, run_rule_gated};

    const WORKFLOW: &str = ".github/workflows/ci.yml";

    fn run(source: &str) -> Vec<Diagnostic> {
        run_rule(&Check, source, WORKFLOW)
    }

    const ISSUE_TITLE_STEP: &str = "on: issues\njobs:\n  build:\n    steps:\n      - run: echo \"${{ github.event.issue.title }}\"\n";

    #[test]
    fn flags_issue_title_in_single_line_run() {
        let diagnostics = run(ISSUE_TITLE_STEP);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "ci-no-script-injection");
        assert_eq!(diagnostics[0].line, 5);
        assert!(super::super::META.remediation.contains("`env:`"));
        assert!(super::super::META.remediation.contains("\"$TITLE\""));
    }

    #[test]
    fn flags_head_ref_on_its_line_in_block_scalars() {
        let yaml = "on: pull_request_target\njobs:\n  build:\n    steps:\n      - run: |\n          git fetch\n          git switch ${{ github.head_ref }}\n      - run: >\n          echo ${{ github.event.pull_request.body }}\n";
        let lines: Vec<usize> = run(yaml).iter().map(|d| d.line).collect();
        assert_eq!(lines, vec![7, 9]);
    }

    #[test]
    fn one_diagnostic_per_untrusted_expression() {
        let yaml = "on: push\njobs:\n  build:\n    steps:\n      - run: |\n          echo ${{github.head_ref}} ${{ github.event.commits[0].message }}\n          echo ${{ github.event.pages[*].page_name }} ${{ github.event.comment.body || 'none' }}\n          echo ${{ github.sha }}\n";
        assert_eq!(run(yaml).len(), 4);
    }

    #[test]
    fn silent_when_value_goes_through_env() {
        let yaml = "on: issues\njobs:\n  build:\n    steps:\n      - env:\n          TITLE: ${{ github.event.issue.title }}\n        run: echo \"$TITLE\"\n";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn silent_on_server_generated_fields() {
        let yaml = "on: pull_request\njobs:\n  build:\n    steps:\n      - run: echo ${{ github.event.pull_request.number }} ${{ github.event.repository.id }} ${{ github.sha }} ${{ github.event.pull_request.head.sha }} ${{ github.event.repository.default_branch }}\n";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn silent_outside_ci_config() {
        assert!(run_rule_gated(&Check, ISSUE_TITLE_STEP, "config/app.yml").is_empty());
        assert_eq!(run_rule_gated(&Check, ISSUE_TITLE_STEP, WORKFLOW).len(), 1);
    }
}
