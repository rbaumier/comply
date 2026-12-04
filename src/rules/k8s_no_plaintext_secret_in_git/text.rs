//! k8s-no-plaintext-secret-in-git tree-sitter backend (YAML AST).
//!
//! Flags a `Secret` manifest when `data:` or `stringData:` has any populated
//! child key (the secret value is stored in plaintext in the source tree).
//! `SealedSecret` and other kinds are not covered here.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) {
        return;
    }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    if kind != "Secret" {
        return;
    }
    for key in ["data", "stringData"] {
        let Some(pair) = y::find_pair(node, source, key) else { continue; };
        if has_any_child_pair(pair) {
            diagnostics.push(Diagnostic::at_node(
                ctx.path,
                &pair,
                super::META.id,
                "Secret has populated data/stringData in source; use sealed/external secrets instead.".into(),
                Severity::Error,
            ));
        }
    }
}

/// Whether `pair` holds a mapping with at least one pair.
fn has_any_child_pair(pair: tree_sitter::Node) -> bool {
    let mapping = y::pair_value_node(pair).and_then(y::as_mapping);
    mapping.is_some_and(|mapping| !y::mapping_pairs(mapping).is_empty())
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
    fn flags_data_populated() {
        let yaml =
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\ndata:\n  password: aHVudGVyMg==";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_stringdata_populated() {
        let yaml = "apiVersion: v1\nkind: Secret\nstringData:\n  token: abc";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_empty_secret() {
        let yaml = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\ntype: Opaque";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn ignores_sealed_secret() {
        let yaml = "apiVersion: bitnami.com/v1alpha1\nkind: SealedSecret\nspec:\n  encryptedData:\n    token: XYZ";
        assert!(run(yaml).is_empty());
    }
}
