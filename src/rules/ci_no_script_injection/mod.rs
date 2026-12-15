//! ci-no-script-injection

mod text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "ci-no-script-injection",
    description: "Attacker-controlled GitHub context (PR/issue titles and bodies, comment \
                  bodies, branch names, commit messages) interpolated with `${{ }}` into a \
                  `run:` script is expanded into the shell source before it runs, so a \
                  crafted value executes arbitrary commands with the workflow's token.",
    remediation: "Pass the value through the step's `env:` (`TITLE: ${{ github.event.issue.title }}`) \
                  and reference the quoted shell variable (`\"$TITLE\"`) in `run:`.",
    severity: Severity::Error,
    doc_url: Some(
        "https://docs.github.com/en/actions/security-for-github-actions/security-guides/security-hardening-for-github-actions#understanding-the-risk-of-script-injections",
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
