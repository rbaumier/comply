//! testing-no-workers-in-vitest-project — worker limits set inside a Vitest project entry.

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "testing-no-workers-in-vitest-project",
    description: "No `maxWorkers` / `minWorkers` inside an inline Vitest project entry, where Vitest before 4 ignores them.",
    remediation: "Vitest before 4 reads worker limits from the root config only, \
                  so the project runs with the root value. Move the limit to the \
                  root config, or run the project as a separate Vitest invocation.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["testing", "vitest"],

    skip_in_test_dir: false,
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
