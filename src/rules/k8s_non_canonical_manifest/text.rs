//! k8s-non-canonical-manifest tree-sitter backend (YAML AST).
//!
//! kubectl resolves merge keys, aliases and tags.
//! Of repeated keys, it keeps the last.
//! Rules read none of these forms, so they fail closed.

use std::collections::BTreeSet;

use tree_sitter::Node;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

crate::ast_check! { |node, source, ctx, diagnostics|
    let forms = match node.kind() {
        "alias" => vec![(Form::Alias, node)],
        "block_mapping" | "flow_mapping" => key_forms(node, source),
        "tag" if is_hiding_value_tag(node, source) => vec![(Form::UnreadableTag, node)],
        "tag_directive" => vec![(Form::TagDirective, node)],
        _ => return,
    };
    if forms.is_empty() || !in_manifest(node, source) {
        return;
    }
    for (form, at) in forms {
        diagnostics.push(Diagnostic::at_node(ctx.path, &at, super::META.id, form.message(), Severity::Error));
    }
}

/// A form kubectl reads that rules do not.
enum Form {
    /// A `<<` key, merging other mappings in.
    Merge,
    /// An alias, standing for an anchored node.
    Alias,
    /// A key its mapping already holds.
    Repeated(String),
    /// A key with no text rules can read.
    UnreadableKey,
    /// A value tag that may change what kubectl reads.
    UnreadableTag,
    /// A `%TAG` directive, which changes what tags mean.
    TagDirective,
}

impl Form {
    /// The finding's message.
    fn message(&self) -> String {
        match self {
            Self::Merge => "Merge key `<<` hides keys from every Kubernetes rule; write them out.".to_owned(),
            Self::Alias => "Alias hides a value from every Kubernetes rule; write it out.".to_owned(),
            Self::Repeated(key) => {
                format!("Key `{key}` repeats; kubectl keeps the last, rules read the first. Write it once.")
            }
            Self::UnreadableKey => "Key is unreadable to every Kubernetes rule; write it as plain text.".to_owned(),
            Self::UnreadableTag => "Tag hides a value from every Kubernetes rule; write it as plain text.".to_owned(),
            Self::TagDirective => "%TAG directive changes what tags mean to kubectl; remove it.".to_owned(),
        }
    }
}

/// Whether `tag` may change what its value reads as.
/// A key's tag is left to the key's own form.
fn is_hiding_value_tag(tag: Node, source: &[u8]) -> bool {
    let holder = tag.parent();
    let pair = holder.and_then(|node| node.parent());
    let key = pair.and_then(|pair| pair.child_by_field_name("key"));
    let is_key = holder.is_some_and(|node| key == Some(node));
    y::is_hiding_tag(tag, source) && !is_key
}

/// How rules read the key of a mapping pair.
enum Key {
    /// Plain text.
    Text(String),
    /// A `<<` merge key.
    Merge,
    /// An alias.
    Alias,
    /// No readable text.
    Unreadable,
}

/// The key of `pair`, as rules read it.
fn key_of(pair: Node, source: &[u8]) -> Key {
    let Some(key) = pair.child_by_field_name("key") else {
        return Key::Unreadable;
    };
    let mut cursor = key.walk();
    if key.named_children(&mut cursor).any(|part| part.kind() == "alias") {
        return Key::Alias;
    }
    match y::pair_key_text(pair, source) {
        Some(text) if text == "<<" => Key::Merge,
        Some(text) => Key::Text(text),
        None => Key::Unreadable,
    }
}

/// Keys of `mapping` that rules cannot read.
/// An alias key is left to its own node.
fn key_forms<'t>(mapping: Node<'t>, source: &[u8]) -> Vec<(Form, Node<'t>)> {
    let mut seen = BTreeSet::new();
    let forms = y::mapping_pairs(mapping).into_iter().filter_map(|pair| {
        let form = match key_of(pair, source) {
            Key::Text(text) => {
                let is_new = seen.insert(text.clone());
                (!is_new).then_some(Form::Repeated(text))?
            }
            Key::Merge => Form::Merge,
            Key::Alias => return None,
            Key::Unreadable => Form::UnreadableKey,
        };
        Some((form, pair))
    });
    forms.collect()
}

/// Whether `node` sits in a possible manifest document.
fn in_manifest(node: Node, source: &[u8]) -> bool {
    let mut holder = node.parent();
    while let Some(parent) = holder.filter(|parent| parent.kind() != "document") {
        holder = parent.parent();
    }
    let top = holder.and_then(y::top_mapping_of_document);
    top.is_some_and(|top| may_be_manifest(top, source))
}

/// Whether kubectl may read `top` as an object.
/// A plain `apiVersion` or `kind` makes it one.
/// So may a key hiding its text.
fn may_be_manifest(top: Node, source: &[u8]) -> bool {
    y::mapping_pairs(top).into_iter().any(|pair| match key_of(pair, source) {
        Key::Text(text) => matches!(text.as_str(), "apiVersion" | "kind"),
        Key::Merge | Key::Alias | Key::Unreadable => true,
    })
}

#[cfg(test)]
impl crate::rules::test_helpers::RunRule for Check {
    fn meta(&self) -> &'static crate::rules::meta::RuleMeta {
        &super::META
    }
    fn execute_with_ctx(
        &self,
        src: &str,
        path: &std::path::Path,
        project: &crate::project::ProjectCtx,
        file: &crate::rules::file_ctx::FileCtx,
    ) -> Vec<crate::diagnostic::Diagnostic> {
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each finding on `yaml`, as `line: message`.
    fn run(yaml: &str) -> Vec<String> {
        let found = crate::rules::test_helpers::run_rule(&Check, yaml, "manifest.yaml");
        found
            .into_iter()
            .map(|diag| format!("{}: {}", diag.line, diag.message))
            .collect()
    }

    const POD: &str = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n";

    #[test]
    fn passes_a_plain_manifest() {
        let yaml = format!("{POD}spec:\n  hostIPC: false\n  containers: [{{name: a, image: a}}]\n");
        assert_eq!(run(&yaml), Vec::<String>::new());
    }

    #[test]
    fn flags_a_merge_key_at_the_top() {
        let yaml = "<<: {apiVersion: v1, kind: Pod}\nmetadata: {name: p}\n";
        let found = run(yaml);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("1: Merge key"), "{found:?}");
    }

    #[test]
    fn flags_an_alias_and_the_merge_key_it_feeds() {
        let yaml = format!("{POD}x: &s {{hostIPC: true}}\nspec: {{<<: *s}}\n");
        let found = run(&yaml);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().any(|line| line.starts_with("6: Alias")), "{found:?}");
    }

    #[test]
    fn flags_an_alias_key() {
        let yaml = "metadata: {name: p, labels: {a: &k apiVersion}}\n*k : v1\nkind: Pod\n";
        let found = run(yaml);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("2: Alias"), "{found:?}");
    }

    #[test]
    fn flags_the_second_of_a_repeated_key() {
        let yaml = format!("{POD}spec:\n  hostIPC: false\n  hostIPC: true\n");
        assert_eq!(
            run(&yaml),
            ["7: Key `hostIPC` repeats; kubectl keeps the last, rules read the first. Write it once."]
        );
    }

    #[test]
    fn flags_a_key_rules_cannot_read() {
        let yaml = format!("{POD}spec:\n  !!binary aG9zdElQQw==: true\n");
        let found = run(&yaml);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("6: Key is unreadable"), "{found:?}");
    }

    // A local tag keeps its text, so it passes.
    #[test]
    fn flags_a_value_tag_that_may_change_its_value() {
        let yaml = format!(
            "{POD}data:\n  a: !!binary aGk=\n  b: !!bin%61ry aGk=\n  c: !e!str x\n  d: !x:binary hi\n  e: !!str x\n  \
             f: !!null Secret\n  g: !!null ''\n"
        );
        let found = run(&yaml);
        let lines: Vec<&str> = found.iter().filter_map(|line| line.split(':').next()).collect();
        assert_eq!(lines, ["6", "7", "8", "11"], "{found:?}");
    }

    #[test]
    fn flags_a_tag_directive() {
        let yaml = format!("%TAG !e! tag:yaml.org,2002:\n---\n{POD}");
        let found = run(&yaml);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("1: %TAG"), "{found:?}");
    }

    // Helm values and other configs may use any form.
    #[test]
    fn leaves_a_document_kubectl_reads_as_no_object() {
        let yaml = "base: &b {a: 1}\nweb:\n  <<: *b\n  a: 2\n  a: 3\n";
        assert_eq!(run(yaml), Vec::<String>::new());
    }

    // Standard JSON quotes every key.
    #[test]
    fn passes_a_json_manifest() {
        let json = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},"spec":{"hostIPC":false}}"#;
        let found = crate::rules::test_helpers::run_rule_by_id(super::super::META.id, json, "pod.json");
        assert_eq!(found.len(), 0, "{found:?}");
    }

    #[test]
    fn flags_a_repeated_key_in_a_json_manifest() {
        let json = r#"{"apiVersion":"v1","kind":"Pod","spec":{"hostIPC":false,"hostIPC":true}}"#;
        let found = crate::rules::test_helpers::run_rule_by_id(super::super::META.id, json, "pod.json");
        assert_eq!(found.len(), 1, "{found:?}");
    }
}
