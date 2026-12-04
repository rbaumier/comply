//! yaml-no-unicode-line-break — no NEL, LS or PS outside quotes.

mod text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "yaml-no-unicode-line-break",
    description: "YAML 1.1 loaders, kubectl among them, read NEL, LS and PS as line breaks; comply's YAML 1.2 parser does not, so the two read different documents.",
    remediation: "Replace the character with a plain newline, or quote the scalar that holds it.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["security"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: vec![(Language::Yaml, Backend::TreeSitter(Box::new(text::Check)))],
    }
}
