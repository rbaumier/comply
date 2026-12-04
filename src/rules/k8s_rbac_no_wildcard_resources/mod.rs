//! k8s-rbac-no-wildcard-resources — Role/ClusterRole must not use resources: ["*"].

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;
use crate::rules::yaml_k8s_helpers as y;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-rbac-no-wildcard-resources",
    description: "RBAC rules must not grant resources: [\"*\"]; enumerate the resources needed.",
    remediation: "Replace `resources: [\"*\"]` with the specific resources required (pods, services, etc.).",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: crate::rules::yaml_k8s_helpers::manifest_backends(FindingScope::Document, || text::Check),
    }
}

/// Whether the value of `pair` lists the scalar `"*"`.
/// Block and flow lists read alike.
pub(super) fn list_contains_star(pair: tree_sitter::Node, source: &[u8]) -> bool {
    y::sequence_holds(pair, source, "*")
}
