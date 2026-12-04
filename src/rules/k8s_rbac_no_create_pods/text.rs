//! k8s-rbac-no-create-pods tree-sitter backend (YAML AST).

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) { return; }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    if kind != "Role" && kind != "ClusterRole" { return; }
    let Some(rules_seq) = y::descend_sequence(node, source, &["rules"]) else { return; };
    for rule_map in y::sequence_item_mappings(rules_seq) {
        let Some(resources_pair) = y::find_pair(rule_map, source, "resources") else { continue; };
        let Some(verbs_pair) = y::find_pair(rule_map, source, "verbs") else { continue; };
        if y::sequence_holds(resources_pair, source, "pods")
            && y::sequence_holds(verbs_pair, source, "create")
        {
            diagnostics.push(Diagnostic::at_node(
                ctx.path,
                &rule_map,
                super::META.id,
                "RBAC rule grants `create` on `pods`; this enables privilege escalation.".into(),
                Severity::Error,
            ));
        }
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
    fn flags_create_pods() {
        let yaml = "apiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRole\nrules:\n- resources: [\"pods\"]\n  verbs: [\"create\"]";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_get_list_pods() {
        let yaml = "apiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRole\nrules:\n- resources: [\"pods\"]\n  verbs: [\"get\", \"list\"]";
        assert!(run(yaml).is_empty());
    }
}
