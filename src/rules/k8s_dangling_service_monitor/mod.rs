//! k8s-dangling-service-monitor — ServiceMonitor.spec.selector.matchLabels must
//! resolve to at least one workload in the same namespace.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-dangling-service-monitor",
    description: "ServiceMonitor.spec.selector.matchLabels must match at least one workload in the namespace.",
    remediation: "Align the ServiceMonitor selector with a Service/workload that exists in the namespace, or remove the ServiceMonitor.",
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
