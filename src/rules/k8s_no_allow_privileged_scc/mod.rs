//! k8s-no-allow-privileged-scc — SecurityContextConstraints must not allow privileged containers.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-no-allow-privileged-scc",
    description: "OpenShift SecurityContextConstraints must not set allowPrivilegedContainer: true.",
    remediation: "Set `allowPrivilegedContainer: false` on the SecurityContextConstraints, or remove the field.",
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
