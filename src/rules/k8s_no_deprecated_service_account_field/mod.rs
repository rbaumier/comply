//! k8s-no-deprecated-service-account-field — pod spec must not use the deprecated `serviceAccount` key.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-no-deprecated-service-account-field",
    description: "Pod spec uses the deprecated `serviceAccount` field; use `serviceAccountName`.",
    remediation: "Rename `serviceAccount` to `serviceAccountName` in the pod spec.",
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
