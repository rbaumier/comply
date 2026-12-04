//! k8s-json-manifest-unreadable — comply reads a JSON manifest as kubectl does.

mod text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "k8s-json-manifest-unreadable",
    description: "kubectl reads this JSON manifest, but comply's YAML grammar reads it otherwise or not at all, so Kubernetes rules may miss what kubectl applies.",
    remediation: "Write one plain JSON object per file, each key once.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["kubernetes"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: vec![(Language::Json, Backend::Text(Box::new(text::Check)))],
    }
}
