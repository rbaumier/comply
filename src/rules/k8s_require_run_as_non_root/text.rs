//! k8s-require-run-as-non-root backend (YAML AST).
//!
//! Each container, init ones included, must run as non-root.
//! Its own `runAsNonRoot` wins over the pod's.
//! A silent or null one takes the pod's.

use tree_sitter::Node;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers::{self as y, FieldValue};

/// The field this rule reads.
const RUN_AS_NON_ROOT: &str = "runAsNonRoot";

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) {
        return;
    }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    let Some(pod_spec) = y::pod_spec_mapping(node, source, &kind) else { return; };
    let path = ["securityContext", RUN_AS_NON_ROOT];
    let is_pod_safe = run_as_non_root(pod_spec, source).is_some_and(is_non_root);
    let is_pod_omitted = y::is_omitted_by_patch(node, pod_spec, &path, ctx);
    let is_omitted = |container| is_pod_omitted && y::is_omitted_by_patch(node, container, &path, ctx);
    for container in y::containers_of_pod_spec(pod_spec, source, true) {
        let is_safe = match run_as_non_root(container, source) {
            Some(own) => is_non_root(own),
            None => is_pod_safe || is_omitted(container),
        };
        if !is_safe {
            diagnostics.push(Diagnostic::at_node(
                ctx.path,
                &container,
                super::META.id,
                "Container must set securityContext.runAsNonRoot: true.".into(),
                Severity::Error,
            ));
        }
    }
}

/// The `runAsNonRoot` the `securityContext` of `holder` sets.
/// The holder is a pod spec or a container.
/// A quoted value is a string, which this boolean refuses.
fn run_as_non_root(holder: Node, source: &[u8]) -> Option<FieldValue<bool>> {
    let sec = y::descend_mapping(holder, source, &["securityContext"])?;
    let pair = y::find_pair(sec, source, RUN_AS_NON_ROOT)?;
    match y::pair_bool_value(pair, source) {
        FieldValue::Read(_) if is_quoted(pair) => Some(FieldValue::Unreadable),
        FieldValue::Unreadable if is_null(sec, pair, source) => None,
        value @ (FieldValue::Read(_) | FieldValue::Templated | FieldValue::Unreadable) => {
            Some(value)
        }
    }
}

/// Whether `pair` holds `~`, `null` or nothing at all.
/// `sec` is the mapping holding `pair`.
fn is_null(sec: Node, pair: Node, source: &[u8]) -> bool {
    let is_empty = |(key, text): &(String, String)| key == RUN_AS_NON_ROOT && text.is_empty();
    let is_text = y::pair_scalar_value(pair, source).is_some();
    !is_text && y::scalar_pairs(sec, source).iter().any(is_empty)
}

/// Whether the value of `pair` is written in quotes.
fn is_quoted(pair: Node) -> bool {
    let Some(value) = y::pair_value_node(pair) else {
        return false;
    };
    let mut cursor = value.walk();
    let mut parts = value.named_children(&mut cursor);
    parts.any(|part| matches!(part.kind(), "double_quote_scalar" | "single_quote_scalar"))
}

/// Whether `value` keeps the process off root.
/// A template is judged once rendered.
fn is_non_root(value: FieldValue<bool>) -> bool {
    match value {
        FieldValue::Read(is_set) => is_set,
        FieldValue::Templated => true,
        FieldValue::Unreadable => false,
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
    
    fn run(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "manifest.yaml")
    }

    #[test]
    fn flags_missing_run_as_non_root() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_container_level_true() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - name: app\n        image: nginx:1.0\n        securityContext:\n          runAsNonRoot: true";
        assert!(run(yaml).is_empty());
    }

    #[test]
    fn allows_pod_level_true() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      securityContext:\n        runAsNonRoot: true\n      containers:\n      - name: app\n        image: nginx:1.0";
        assert!(run(yaml).is_empty());
    }
}
