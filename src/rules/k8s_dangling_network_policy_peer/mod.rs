//! k8s-dangling-network-policy-peer — NetworkPolicy ingress/egress peer podSelectors must match pods.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-dangling-network-policy-peer",
    description: "NetworkPolicy ingress/egress peer podSelectors must match at least one workload's pod template labels.",
    remediation: "Align the peer podSelector with a workload's pod template labels, or remove the dangling rule.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: crate::rules::yaml_k8s_helpers::manifest_backends(FindingScope::Linked(crate::project::k8s_index::POD_TEMPLATE_KINDS), || text::Check),
    }
}
