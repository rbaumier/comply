//! testing-no-cold-start-in-test — a runtime started inside a test body.

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "testing-no-cold-start-in-test",
    description: "No browser, Miniflare, wrangler dev server or killed child process started inside an `it` / `test` body.",
    remediation: "Each test pays the runtime's multi-second startup, so the suite \
                  slows down and times out under load. Start the runtime once in \
                  `beforeAll` or global setup and share it across the tests.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["testing"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: true,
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
