//! a11y-no-number-input-for-digit-codes — `<input type="number">` holding a digit string.

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "a11y-no-number-input-for-digit-codes",
    description: "No `<input type=\"number\">` for digit strings (OTP, card, postal code, phone).",
    remediation: "A number input drops leading zeros, shows a spinner and accepts `e`, `+`, `-`. \
                  Use `type=\"text\" inputMode=\"numeric\"` with a `pattern` (e.g. `[0-9]*`) \
                  and the matching `autocomplete` token.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["accessibility"],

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
