//! ui-while-drag-requires-drag

mod oxc_typescript;
#[cfg(test)]
mod tests;

use crate::diagnostic::Severity;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY};

pub const META: RuleMeta = RuleMeta {
    id: "ui-while-drag-requires-drag",
    description: "A Motion element with `whileDrag` but no enabled `drag` prop can never be \
                  dragged, so its drag state never applies.",
    remediation: "Add `drag` (or `drag=\"x\"` / `drag=\"y\"`) to the element, or remove \
                  `whileDrag`.",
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
