//! testing-no-poll-on-spy — a vitest poll whose callback only reads a mock.

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "testing-no-poll-on-spy",
    description: "No `expect.poll` / `vi.waitFor` / `vi.waitUntil` that only checks a mock.",
    remediation: "Polling a mock until it is called hides a fire-and-forget call: \
                  the test is slow, flaky under load and fails on a timeout. \
                  Await the promise the code under test returns, or expose one \
                  (a resolved deferred, an event) and await it.",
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
