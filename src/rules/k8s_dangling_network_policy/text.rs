//! k8s-dangling-network-policy tree-sitter backend (YAML AST).

use crate::diagnostic::{Diagnostic, Severity};
use crate::project::k8s_index::namespace_of;
use crate::rules::yaml_k8s_helpers as y;
use rustc_hash::FxHashMap;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) { return; }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    if kind != "NetworkPolicy" { return; }

    let k8s_index = ctx.project.k8s_index();
    if k8s_index.is_empty() { return; }

    let Some(pod_selector) = y::descend_mapping(node, source, &["spec", "podSelector"])
    else { return; };

    let Some(match_labels) = y::descend_mapping(pod_selector, source, &["matchLabels"])
    else { return; };

    let labels = y::scalar_pairs(match_labels, source).into_iter().collect::<FxHashMap<_, _>>();
    if labels.is_empty() { return; }

    let namespace = namespace_of(node, source);

    if !k8s_index.has_pods_matching(&namespace, &labels) {
        diagnostics.push(Diagnostic::at_node(
            ctx.path,
            &pod_selector,
            super::META.id,
            format!(
                "NetworkPolicy podSelector does not match any workload's pod template labels in namespace {namespace}; the policy applies to no pods."
            ),
            Severity::Error,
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
    use crate::rules::test_helpers::{k8s_project_from_sources};

    fn run(s: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, s, "manifest.yaml")
    }

    #[test]
    fn skips_when_index_empty_single_file() {
        let yaml = "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: deny\nspec:\n  podSelector:\n    matchLabels:\n      app: web";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn ignores_non_network_policy_kinds() {
        let yaml =
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\nspec:\n  replicas: 1";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn ignores_empty_match_labels() {
        let yaml = "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: deny-all\nspec:\n  podSelector: {}";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn flags_policy_selector_without_matching_pods_in_project() {
        let policy = "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: deny\nspec:\n  podSelector:\n    matchLabels:\n      app: web";
        let (_dir, project, paths) = k8s_project_from_sources(&[("policy.yaml", policy)]);
        let diags = crate::rules::test_helpers::run_rule_with_ctx(&Check, policy, &paths[0], &project, crate::rules::file_ctx::default_static_file_ctx());
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn allows_policy_selector_matching_workload_in_project() {
        let policy = "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: deny\nspec:\n  podSelector:\n    matchLabels:\n      app: web";
        let deployment = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\nspec:\n  template:\n    metadata:\n      labels:\n        app: web\n    spec:\n      containers:\n      - name: app\n        image: nginx";
        let (_dir, project, paths) =
            k8s_project_from_sources(&[("policy.yaml", policy), ("deploy.yaml", deployment)]);
        let diags = crate::rules::test_helpers::run_rule_with_ctx(&Check, policy, &paths[0], &project, crate::rules::file_ctx::default_static_file_ctx());
        assert!(diags.is_empty());
    }
}
