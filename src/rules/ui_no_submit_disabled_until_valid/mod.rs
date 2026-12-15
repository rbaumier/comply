//! ui-no-submit-disabled-until-valid

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "ui-no-submit-disabled-until-valid",
    description: "A submit button disabled by the form library's `isValid` flag gives users a \
                  dead button and never shows which field blocks them.",
    remediation: "Keep the submit button enabled, validate on submit, and focus or announce the \
                  first error.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["ui"],

    skip_in_test_dir: true,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: TS_FAMILY
            .iter()
            .map(|&lang| (lang, Backend::Oxc(Box::new(oxc_typescript::Check))))
            .collect(),
    }
}
