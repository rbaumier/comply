//! k8s-non-canonical-manifest — a manifest in a form rules cannot read.

mod text;

use crate::diagnostic::Severity;
use crate::rules::RuleDef;
use crate::rules::backend::FindingScope;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-non-canonical-manifest",
    description: "A manifest uses a merge key, an alias, a repeated key, an unreadable key, a tag that may change its value, or a %TAG directive. kubectl resolves each, but no Kubernetes rule reads them.",
    remediation: "Write each key once and each value as plain text, without merge keys, aliases, binary or escaped tags, or %TAG directives.",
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
