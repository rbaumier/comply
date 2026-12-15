//! a11y-label-has-associated-control

mod oxc_typescript;
#[cfg(test)]
mod react;
#[cfg(test)]
mod tests;
mod vue;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "a11y-label-has-associated-control",
    description: "`<label>` must have an associated control via `htmlFor` or by wrapping an input; a literal `htmlFor` must match an `id` rendered in the same component.",
    remediation: "Add `htmlFor=\"input-id\"` matching the control's `id`, or wrap an `<input>`, `<select>`, or `<textarea>` inside the `<label>`.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["accessibility"],

    skip_in_test_dir: true,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    let mut backends = vec![
        (Language::TypeScript, Backend::Oxc(Box::new(oxc_typescript::Check))),
        (Language::JavaScript, Backend::Oxc(Box::new(oxc_typescript::Check))),
        (Language::Tsx, Backend::Oxc(Box::new(oxc_typescript::Check))),
    ];
    backends.push((Language::Vue, Backend::Text(Box::new(vue::Check))));
    RuleDef {
        meta: META,
        backends,
    }
}
