//! k8s-no-allow-privileged-scc tree-sitter backend (YAML AST).
//!
//! Flags `kind: SecurityContextConstraints` manifests that declare
//! `allowPrivilegedContainer: true`.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) {
        return;
    }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    if kind != "SecurityContextConstraints" {
        return;
    }
    let Some(pair) = y::find_pair(node, source, "allowPrivilegedContainer") else { return; };
    let allows = |is_true: bool| {
        is_true.then(|| "SecurityContextConstraints must not set allowPrivilegedContainer: true.".to_owned())
    };
    let Some(message) = y::bool_fault(pair, source, "allowPrivilegedContainer", allows) else { return; };
    diagnostics.push(Diagnostic::at_node(ctx.path, &pair, super::META.id, message, Severity::Error));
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
    fn flags_allow_privileged_true() {
        let yaml = "apiVersion: security.openshift.io/v1\nkind: SecurityContextConstraints\nallowPrivilegedContainer: true";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_allow_privileged_false() {
        let yaml = "apiVersion: security.openshift.io/v1\nkind: SecurityContextConstraints\nallowPrivilegedContainer: false";
        assert!(run(yaml).is_empty());
    }
}
