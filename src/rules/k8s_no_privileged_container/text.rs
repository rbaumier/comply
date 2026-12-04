//! k8s-no-privileged-container tree-sitter backend (YAML AST).

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) { return; }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    let Some(pod_spec) = y::pod_spec_mapping(node, source, &kind) else { return; };
    let is_privileged = |is_true: bool| {
        is_true.then(|| "Container runs as privileged; this disables container isolation.".to_owned())
    };
    for container in y::containers_of_pod_spec(pod_spec, source, true) {
        let sc = y::descend_mapping(container, source, &["securityContext"]);
        let pair = sc.and_then(|sc| y::find_pair(sc, source, "privileged"));
        let fault = y::pair_fault(pair, |pair| y::bool_fault(pair, source, "privileged", is_privileged));
        let Some((pair, message)) = fault else { continue; };
        diagnostics.push(Diagnostic::at_node(ctx.path, &pair, super::META.id, message, Severity::Error));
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
    
    fn run(s: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, s, "manifest.yaml")
    }

    #[test]
    fn flags_privileged_true() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        securityContext:\n          privileged: true";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_privileged_false() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        securityContext:\n          privileged: false";
        assert!(run(yaml).is_empty());
    }
}
