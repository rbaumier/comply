//! k8s-dangling-hpa — HPA scaleTargetRef must point to an existing workload.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-dangling-hpa",
    description: "HorizontalPodAutoscaler.spec.scaleTargetRef must reference a resource that exists in the project.",
    remediation: "Create the referenced workload (Deployment, StatefulSet, ...) or fix the scaleTargetRef kind/name/namespace.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: crate::rules::yaml_k8s_helpers::manifest_backends(FindingScope::Linked(&[crate::rules::backend::ANY_KIND]), || text::Check),
    }
}
