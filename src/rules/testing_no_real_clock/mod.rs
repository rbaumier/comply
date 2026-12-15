//! testing-no-real-clock — `Date.now()` or bare `new Date()` in a test.
//!
//! Exempt: scopes or hooks faking timers or the system time.
//! Exempt: string fragments, clock deltas, benchmarks, non-test files.

mod oxc_typescript;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "testing-no-real-clock",
    description: "No real wall-clock read inside JS/TS tests without fake timers.",
    remediation: "A test reading the real clock changes outcome around midnight, \
                  across DST changes and in other timezones. Call \
                  `vi.useFakeTimers()`/`vi.setSystemTime()` (or the jest \
                  equivalents) in the test or its hook, or pass a fixed date.",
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
