//! ui-no-constant-layout-id-in-map — constant Motion `layoutId` in `.map()`.
//!
//! A conditional render inside the callback stays silent.

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "ui-no-constant-layout-id-in-map",
    description: "A Motion element rendered for every item of a `.map()` has a constant \
                  `layoutId`, so all items share one layout identity.",
    remediation: "Derive the `layoutId` from the item (`` `card-${item.id}` ``), or render \
                  the element conditionally so one instance is alive at a time.",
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
