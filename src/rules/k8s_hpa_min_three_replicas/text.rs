//! k8s-hpa-min-three-replicas tree-sitter backend (YAML AST).
//!
//! Flags a `HorizontalPodAutoscaler` with too few `spec.minReplicas`.
//! The floor is 3 unless configured.
//! An unreadable count is flagged too.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) {
        return;
    }
    let Some(kind) = y::manifest_kind(node, source) else { return; };
    if kind != "HorizontalPodAutoscaler" {
        return;
    }
    let Some(spec) = y::descend_mapping(node, source, &["spec"]) else { return; };
    let Some(pair) = y::find_pair(spec, source, "minReplicas") else { return; };
    let min_replicas = ctx.config.threshold("k8s-hpa-min-three-replicas", "min_replicas", ctx.lang);
    let too_few = |n: i64| {
        (n < min_replicas as i64).then(|| format!("HPA minReplicas must be >= {min_replicas} (found {n})."))
    };
    let Some(message) = y::int_fault(pair, source, "HPA minReplicas", too_few) else { return; };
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
    fn flags_min_replicas_one() {
        let yaml =
            "apiVersion: autoscaling/v2\nkind: HorizontalPodAutoscaler\nspec:\n  minReplicas: 1";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_min_replicas_three() {
        let yaml =
            "apiVersion: autoscaling/v2\nkind: HorizontalPodAutoscaler\nspec:\n  minReplicas: 3";
        assert!(run(yaml).is_empty());
    }

    /// An autoscaler holding `kind` and `min` as written.
    fn autoscaler(kind: &str, min: &str) -> String {
        format!(
            "apiVersion: autoscaling/v2\nkind: {kind}\nmetadata:\n  name: h\n  namespace: prod\n\
             spec:\n  minReplicas: {min}\n  maxReplicas: 9\n  scaleTargetRef:\n    \
             apiVersion: apps/v1\n    kind: Deployment\n    name: d\n"
        )
    }

    /// Messages for the autoscaler holding `kind` and `min`.
    fn messages(kind: &str, min: &str) -> Vec<String> {
        run(&autoscaler(kind, min)).into_iter().map(|diag| diag.message).collect()
    }

    #[test]
    fn flags_a_kind_behind_a_standard_tag() {
        assert_eq!(messages("!!str HorizontalPodAutoscaler", "1").len(), 1);
    }

    #[test]
    fn flags_a_kind_behind_an_anchor() {
        assert_eq!(messages("&k HorizontalPodAutoscaler", "1").len(), 1);
    }

    #[test]
    fn flags_a_kind_spelled_with_an_escape() {
        assert_eq!(messages("\"Horizontal\\u0050odAutoscaler\"", "1").len(), 1);
    }

    #[test]
    fn flags_a_minimum_written_in_hexadecimal() {
        let found = messages("HorizontalPodAutoscaler", "0x1");
        assert_eq!(found, ["HPA minReplicas must be >= 3 (found 1)."]);
    }

    #[test]
    fn flags_a_minimum_behind_a_standard_tag() {
        let found = messages("HorizontalPodAutoscaler", "!!int 1");
        assert_eq!(found, ["HPA minReplicas must be >= 3 (found 1)."]);
    }

    #[test]
    fn flags_an_unreadable_minimum() {
        for min in ["1.0", "one", "*k", "~", ""] {
            let found = messages("HorizontalPodAutoscaler", min);
            assert_eq!(found, ["HPA minReplicas is unreadable; write a plain integer."], "{min}");
        }
    }

    #[test]
    fn a_templated_minimum_is_left_to_the_template() {
        assert!(messages("HorizontalPodAutoscaler", "\"{{ .Values.min }}\"").is_empty());
    }
}
