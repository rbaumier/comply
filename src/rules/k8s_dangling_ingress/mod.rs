//! k8s-dangling-ingress — Ingress backends must reference an existing Service.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-dangling-ingress",
    description: "Ingress backend.service.name must reference a Service that exists in the project.",
    remediation: "Create the referenced Service in the matching namespace, or fix the backend.service.name.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: crate::rules::yaml_k8s_helpers::manifest_backends(FindingScope::Linked(&["Service"]), || text::Check),
    }
}
