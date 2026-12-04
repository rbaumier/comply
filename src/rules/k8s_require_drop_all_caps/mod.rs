//! k8s-require-drop-all-caps — securityContext.capabilities.drop must include ALL.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-require-drop-all-caps",
    description: "Containers must drop ALL Linux capabilities (securityContext.capabilities.drop includes ALL).",
    remediation: "Add `securityContext: { capabilities: { drop: [\"ALL\"] } }` to each container.",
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
