//! k8s-no-ssh-port tree-sitter backend (YAML AST).

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) { return; }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    if !matches!(kind.as_str(), "Deployment" | "StatefulSet" | "DaemonSet") { return; }
    let Some(pod_spec) = y::pod_spec_mapping(node, source, &kind) else { return; };
    for container in y::containers_of_pod_spec(pod_spec, source, true) {
        let Some(ports) = y::descend_sequence(container, source, &["ports"]) else { continue; };
        for port_map in y::sequence_item_mappings(ports) {
            let is_ssh = |port: i64| {
                (port == 22 && is_tcp(port_map, source)).then(|| "Container exposes TCP port 22 (SSH); remove and use `kubectl exec` for debugging.".to_owned())
            };
            let cp_pair = y::find_pair(port_map, source, "containerPort");
            let fault = y::pair_fault(cp_pair, |pair| y::int_fault(pair, source, "containerPort", is_ssh));
            let Some((cp_pair, message)) = fault else { continue; };
            diagnostics.push(Diagnostic::at_node(ctx.path, &cp_pair, super::META.id, message, Severity::Error));
        }
    }
}

/// Whether `port_map` speaks TCP; an absent protocol means TCP.
fn is_tcp(port_map: tree_sitter::Node, source: &[u8]) -> bool {
    let proto = y::find_pair(port_map, source, "protocol").and_then(|p| y::pair_scalar_value(p, source));
    proto.is_none_or(|p| p.eq_ignore_ascii_case("TCP"))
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
    fn flags_ssh_port() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        ports:\n        - containerPort: 22";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_a_port_written_with_underscores() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        ports:\n        - containerPort: 2_2";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_an_unreadable_port() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        ports:\n        - containerPort: 22.0";
        let found: Vec<String> = run(yaml).into_iter().map(|diag| diag.message).collect();
        assert_eq!(found, ["containerPort is unreadable; write a plain integer."]);
    }

    #[test]
    fn allows_other_port() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        ports:\n        - containerPort: 8080";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn allows_udp_22() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        ports:\n        - containerPort: 22\n          protocol: UDP";
        assert!(run(yaml).is_empty());
    }
}
