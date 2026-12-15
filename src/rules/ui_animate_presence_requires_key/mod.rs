//! ui-animate-presence-requires-key — sibling or swapped `<AnimatePresence>` children need a `key`.

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "ui-animate-presence-requires-key",
    description: "Direct children of `<AnimatePresence>` with siblings or swapped branches must \
                  carry a `key`.",
    remediation: "Give each such child a distinct `key` (e.g. `key=\"step-1\"`) so \
                  AnimatePresence sees the change and plays the `exit` animation.",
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
