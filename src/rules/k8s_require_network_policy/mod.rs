//! k8s-require-network-policy — remind to author a NetworkPolicy for workloads.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-require-network-policy",
    description: "Each Deployment should have an accompanying NetworkPolicy; namespaces should not rely on default-allow.",
    remediation: "Author a NetworkPolicy that whitelists ingress/egress for this workload.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: crate::rules::yaml_k8s_helpers::manifest_backends(FindingScope::Linked(&["NetworkPolicy"]), || text::Check),
    }
}
