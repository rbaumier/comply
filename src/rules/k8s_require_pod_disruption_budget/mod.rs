//! k8s-require-pod-disruption-budget — Deployments/StatefulSets need a PDB.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-require-pod-disruption-budget",
    description: "Each Deployment/StatefulSet should have an accompanying PodDisruptionBudget.",
    remediation: "Author a PodDisruptionBudget (minAvailable or maxUnavailable) targeting this workload.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: crate::rules::yaml_k8s_helpers::manifest_backends(FindingScope::Linked(&["PodDisruptionBudget"]), || text::Check),
    }
}
