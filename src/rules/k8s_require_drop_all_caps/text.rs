//! k8s-require-drop-all-caps tree-sitter backend (YAML AST).
//!
//! Each container must include `ALL` in
//! `securityContext.capabilities.drop` (either block list or flow list).

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) {
        return;
    }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    let Some(pod_spec) = y::pod_spec_mapping(node, source, &kind) else { return; };
    for container in y::containers_of_pod_spec(pod_spec, source, true) {
        let path = ["securityContext", "capabilities", "drop"];
        if !drop_includes_all(container, source) && !y::is_omitted_by_patch(node, container, &path, ctx) {
            diagnostics.push(Diagnostic::at_node(
                ctx.path,
                &container,
                super::META.id,
                "Container must drop ALL capabilities via securityContext.capabilities.drop.".into(),
                Severity::Error,
            ));
        }
    }
}

fn drop_includes_all(container: tree_sitter::Node, source: &[u8]) -> bool {
    let drop_pair = find_drop_pair(container, source);
    drop_pair.is_some_and(|pair| y::sequence_holds(pair, source, "ALL"))
}

fn find_drop_pair<'t>(
    container: tree_sitter::Node<'t>,
    source: &[u8],
) -> Option<tree_sitter::Node<'t>> {
    let caps = y::descend_mapping(container, source, &["securityContext", "capabilities"])?;
    y::find_pair(caps, source, "drop")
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
        crate::rules::test_helpers::run_rule(&Check, source, "manifest.yaml")
    }

    #[test]
    fn flags_missing_drop_all() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_block_style_all() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        securityContext:\n          capabilities:\n            drop:\n              - ALL";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn allows_flow_style_all() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        securityContext:\n          capabilities:\n            drop: [\"ALL\"]";
        assert!(run(yaml).is_empty());
    }
}
