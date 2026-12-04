//! k8s-no-deprecated-extensions-api — Reject the removed `extensions/v1beta*` apiVersion.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-no-deprecated-extensions-api",
    description: "Manifests must not use the removed `extensions/v1beta*` apiVersion.",
    remediation: "Migrate to `apps/v1` (Deployment/DaemonSet/ReplicaSet), `networking.k8s.io/v1` (Ingress/NetworkPolicy), or `policy/v1` (PodSecurityPolicy successors).",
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
