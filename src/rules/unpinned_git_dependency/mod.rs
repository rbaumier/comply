//! unpinned-git-dependency — flag git dependencies that track a branch.

#[cfg(test)]
mod tests;
mod text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "unpinned-git-dependency",
    description: "A `Cargo.toml` or `package.json` dependency is fetched from git without a \
                  fixed revision, so every fresh resolve can pull different code.",
    remediation: "Pin the revision: add `rev = \"<sha>\"` or `tag = \"<tag>\"` to the Cargo \
                  dependency, or end the npm git spec with `#<commit-sha>` or \
                  `#semver:<range>`.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["suspicious"],

    skip_in_test_dir: true,
    skip_in_relaxed_dir: true,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: vec![
            (Language::Toml, Backend::Text(Box::new(text::Check))),
            (Language::Json, Backend::Text(Box::new(text::Check))),
        ],
    }
}
