//! k8s-json-manifest-unreadable text backend.
//!
//! kubectl reads a `.json` file opening on `{` as JSON.
//! Rules read it through the YAML grammar.
//! Flags a manifest that grammar cannot read faithfully.

use tree_sitter::{Node, Tree};

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{CheckCtx, FindingScope, TextCheck};
use crate::rules::yaml_k8s_helpers as y;

pub struct Check;

/// The finding; rules judged what the grammar read, if anything.
const MESSAGE: &str = "kubectl reads this JSON manifest, but comply's YAML grammar reads it \
                       otherwise or not at all; Kubernetes rules may miss what kubectl applies.";

impl TextCheck for Check {
    fn finding_scope(&self) -> Option<FindingScope> {
        Some(FindingScope::Document)
    }

    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic> {
        let read = y::read_json(ctx.source);
        let Some(identity) = read.identity else {
            return Vec::new();
        };
        let root = read.tree.as_ref().map(Tree::root_node);
        let is_read = root.is_some_and(|root| !root.has_error());
        let seen = read.tree.as_ref().and_then(|tree| yaml_identity(tree, ctx.source.as_bytes()));
        if is_read && seen == Some(identity) {
            return Vec::new();
        }
        let error = root.and_then(first_error);
        let span = error.map_or((0, 0), |node| (node.start_byte(), node.byte_range().len()));
        vec![Diagnostic::at_offset(
            ctx.path,
            ctx.source,
            span,
            super::META.id,
            MESSAGE.into(),
            Severity::Error,
        )]
    }
}

/// The first error or missing node under `root`.
fn first_error(root: Node) -> Option<Node> {
    let mut node = root;
    while !node.is_error() && !node.is_missing() {
        let mut cursor = node.walk();
        node = node.children(&mut cursor).find(Node::has_error)?;
    }
    Some(node)
}

/// The first document's `apiVersion` and `kind`, as rules read them.
fn yaml_identity(tree: &Tree, source: &[u8]) -> Option<y::Identity> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let document = root
        .named_children(&mut cursor)
        .find(|node| node.kind() == "document")?;
    let top = y::top_mapping_of_document(document)?;
    let field = |key| y::find_pair(top, source, key).and_then(|pair| y::pair_scalar_value(pair, source));
    field("apiVersion").zip(field("kind"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(json: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule_by_id(super::super::META.id, json, "pod.json")
    }

    const POD: &str = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p"}}"#;

    #[test]
    fn passes_a_manifest_the_yaml_grammar_reads() {
        assert!(run(POD).is_empty());
    }

    // kubectl reads a stream of objects; YAML needs `---`.
    #[test]
    fn flags_a_manifest_the_yaml_grammar_cannot_read() {
        let json = format!("{POD}\n{POD}\n");
        let read = y::read_json(&json);
        let has_error = read.tree.is_some_and(|tree| tree.root_node().has_error());
        assert!(read.identity.is_some() && has_error);
        assert_eq!(run(&json).len(), 1);
    }

    // Of two equal keys, Go keeps the last. Comply reads the first.
    #[test]
    fn flags_a_manifest_the_yaml_grammar_reads_otherwise() {
        let json = r#"{"apiVersion":"v1","kind":"Foo","kind":"Pod","metadata":{"name":"p"}}"#;
        let found = run(json);
        assert_eq!(found.len(), 1);
        let expected = "Kubernetes rules may miss what kubectl applies.";
        assert!(found[0].message.ends_with(expected), "{}", found[0].message);
    }
}
