//! ci-no-pr-target-head-checkout

mod text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "ci-no-pr-target-head-checkout",
    description: "A `pull_request_target` workflow must not check out the pull request's head: \
                  the fork's code then runs with a write token and the repository secrets.",
    remediation: "Split the workflow: a `pull_request` workflow builds and tests the fork's code \
                  without privileges and uploads artifacts, and a `workflow_run` workflow \
                  consumes those artifacts with the privileges.",
    severity: Severity::Error,
    doc_url: Some(
        "https://securitylab.github.com/resources/github-actions-preventing-pwn-requests/",
    ),
    categories: &["ci-cd"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: vec![(Language::Yaml, Backend::TreeSitter(Box::new(text::Check)))],
    }
}
