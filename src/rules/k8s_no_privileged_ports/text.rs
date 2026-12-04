//! k8s-no-privileged-ports tree-sitter backend (YAML AST).

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) { return; }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    let Some(pod_spec) = y::pod_spec_mapping(node, source, &kind) else { return; };
    let is_privileged = |port: i64| {
        (port < 1024).then(|| "Container binds a privileged port (<1024); use a high port and expose via a Service.".to_owned())
    };
    for container in y::containers_of_pod_spec(pod_spec, source, true) {
        let Some(ports) = y::descend_sequence(container, source, &["ports"]) else { continue; };
        for port_map in y::sequence_item_mappings(ports) {
            let cp_pair = y::find_pair(port_map, source, "containerPort");
            let fault = y::pair_fault(cp_pair, |pair| y::int_fault(pair, source, "containerPort", is_privileged));
            let Some((cp_pair, message)) = fault else { continue; };
            diagnostics.push(Diagnostic::at_node(ctx.path, &cp_pair, super::META.id, message, Severity::Error));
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
    fn flags_port_80() {
        let yaml = "apiVersion: v1\nkind: Pod\nspec:\n  containers:\n  - name: app\n    image: nginx:1.0\n    ports:\n    - containerPort: 80";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_a_port_written_in_hexadecimal() {
        let yaml = "apiVersion: v1\nkind: Pod\nspec:\n  containers:\n  - name: app\n    image: nginx:1.0\n    ports:\n    - containerPort: 0x50";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_an_unreadable_port() {
        let yaml = "apiVersion: v1\nkind: Pod\nspec:\n  containers:\n  - name: app\n    image: nginx:1.0\n    ports:\n    - containerPort: 80.0";
        let found: Vec<String> = run(yaml).into_iter().map(|diag| diag.message).collect();
        assert_eq!(found, ["containerPort is unreadable; write a plain integer."]);
    }

    #[test]
    fn allows_high_port() {
        let yaml = "apiVersion: v1\nkind: Pod\nspec:\n  containers:\n  - name: app\n    image: nginx:1.0\n    ports:\n    - containerPort: 8080";
        assert!(run(yaml).is_empty());
    }
}
