use std::collections::BTreeMap;

use serde::Deserialize;
use toml::Spanned;

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{CheckCtx, TextCheck};
use crate::rules::no_duplicate_dependencies::text::collect_sections;

#[derive(Debug)]
pub struct Check;

const NPM_SECTIONS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

const GIT_SPEC_PREFIXES: &[&str] = &["github:", "gitlab:", "bitbucket:", "git+", "git://"];

const TARBALL_SUFFIXES: &[&str] = &[".tgz", ".tar.gz", ".tar"];

/// Cargo dependency tables. `target` and `workspace` nest more.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Manifest {
    dependencies: BTreeMap<Spanned<String>, toml::Value>,
    dev_dependencies: BTreeMap<Spanned<String>, toml::Value>,
    build_dependencies: BTreeMap<Spanned<String>, toml::Value>,
    target: BTreeMap<String, Manifest>,
    workspace: Option<Box<Manifest>>,
}

impl TextCheck for Check {
    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic> {
        let mut diags = match ctx.path.file_name().and_then(|f| f.to_str()) {
            Some("Cargo.toml") => cargo_diagnostics(ctx),
            Some("package.json") => npm_diagnostics(ctx),
            _ => return Vec::new(),
        };
        diags.sort_by_key(|d| d.span.map_or(0, |(offset, _)| offset));
        diags
    }
}

fn cargo_diagnostics(ctx: &CheckCtx) -> Vec<Diagnostic> {
    let Ok(manifest) = toml::from_str::<Manifest>(ctx.source) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    collect_unpinned_cargo_names(&manifest, &mut names);
    names
        .into_iter()
        .map(|name| {
            let span = name.span();
            diagnostic(
                ctx,
                span.start,
                span.len(),
                format!(
                    "`{}` is fetched from git without `rev` or `tag` — every fresh resolve \
                     can pull different code.",
                    name.get_ref()
                ),
            )
        })
        .collect()
}

fn collect_unpinned_cargo_names<'m>(manifest: &'m Manifest, names: &mut Vec<&'m Spanned<String>>) {
    for table in [
        &manifest.dependencies,
        &manifest.dev_dependencies,
        &manifest.build_dependencies,
    ] {
        names.extend(
            table
                .iter()
                .filter(|(_, value)| is_unpinned_git_table(value))
                .map(|(name, _)| name),
        );
    }
    for nested in manifest
        .target
        .values()
        .chain(manifest.workspace.as_deref())
    {
        collect_unpinned_cargo_names(nested, names);
    }
}

fn is_unpinned_git_table(value: &toml::Value) -> bool {
    value.as_table().is_some_and(|table| {
        table.contains_key("git") && !table.contains_key("rev") && !table.contains_key("tag")
    })
}

fn npm_diagnostics(ctx: &CheckCtx) -> Vec<Diagnostic> {
    let sections = collect_sections(ctx.source);
    NPM_SECTIONS
        .iter()
        .filter_map(|section| sections.get(section))
        .flatten()
        .filter(|entry| is_unpinned_git_spec(&entry.version))
        .map(|entry| {
            diagnostic(
                ctx,
                entry.byte_offset,
                entry.name.len().saturating_add(2),
                format!(
                    "`{}` is fetched from git without a `#<commit>` or `#semver:` pin — every \
                     fresh install can pull different code.",
                    entry.name
                ),
            )
        })
        .collect()
}

/// A git spec without `#` fragment. Any fragment counts as pinned.
fn is_unpinned_git_spec(spec: &str) -> bool {
    if spec.contains('#') {
        return false;
    }
    if GIT_SPEC_PREFIXES
        .iter()
        .any(|prefix| spec.starts_with(prefix))
    {
        return true;
    }
    // `owner/repo` shorthand resolves to GitHub.
    let Some((owner, repo)) = spec.split_once('/') else {
        return false;
    };
    let is_owner_repo = !owner.is_empty() && !repo.is_empty() && !repo.contains('/');
    let is_path_url_or_tarball = spec.contains(|c: char| c == ':' || c.is_whitespace())
        || spec.starts_with(['.', '~', '@'])
        || TARBALL_SUFFIXES.iter().any(|suffix| spec.ends_with(suffix));
    is_owner_repo && !is_path_url_or_tarball
}

fn diagnostic(ctx: &CheckCtx, byte_offset: usize, len: usize, message: String) -> Diagnostic {
    let (line, column) = byte_offset_to_line_col(ctx.source, byte_offset);
    Diagnostic {
        path: std::sync::Arc::clone(&ctx.path_arc),
        line,
        column,
        rule_id: super::META.id.into(),
        message,
        severity: Severity::Error,
        span: Some((byte_offset, len)),
    }
}
