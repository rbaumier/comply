//! Shared tree-sitter-yaml helpers for Kubernetes manifest rules.
//!
//! All k8s rules walk the same YAML AST shape:
//!
//! - a `stream` root node with one or more `document` children;
//! - each `document` holds a `block_node` → `block_mapping` with
//!   `apiVersion`, `kind`, `metadata`, `spec` pairs;
//! - nested mappings are `block_node` → `block_mapping` sequences;
//! - lists (`containers`, `volumes`, …) are `block_node` → `block_sequence`
//!   → `block_sequence_item` → `block_node` → `block_mapping`.
//!
//! Flow style (`{…}`, `[…]`) takes the same paths through `flow_node`.
//! JSON is flow style, so JSON manifests read alike.
//!
//! The helpers below wrap the repetitive "given a mapping, find this key,
//! follow it into its nested mapping" traversal so each rule's body stays
//! focused on the k8s semantics (is it a Deployment? does the container
//! have a livenessProbe?) rather than AST mechanics.

use std::cell::RefCell;

use serde::de::{IgnoredAny, MapAccess, Visitor};
use tree_sitter::{Node, Tree};

use crate::files::Language;
use crate::rules::yaml_block_scalar::{block_parts, block_text};

/// The backends of the manifest rules, and their patch tests.
pub use crate::rules::manifest_backends::{is_omitted_by_patch, is_patch, manifest_backends};

/// `apiVersion` and `kind` of a manifest.
pub type Identity = (String, String);

/// How kubectl reads a `.json` file.
#[derive(Clone, Default)]
pub struct JsonRead {
    /// The YAML tree the rules judge; `None` skips them.
    pub tree: Option<Tree>,
    /// Identity serde reads, for a JSON manifest.
    pub identity: Option<Identity>,
}

thread_local! {
    /// The last `.json` text read, with its reading.
    static JSON_READ: RefCell<Option<(String, JsonRead)>> = const { RefCell::new(None) };
}

/// How kubectl reads `source`, a `.json` file.
/// Every rule asks; each text is read once.
#[must_use]
pub fn read_json(source: &str) -> JsonRead {
    JSON_READ.with(|memo| {
        let mut memo = memo.borrow_mut();
        if let Some((text, read)) = memo.as_ref()
            && text == source
        {
            return read.clone();
        }
        let read = read_json_text(source);
        *memo = Some((source.to_owned(), read.clone()));
        read
    })
}

/// How kubectl reads `source`, without the memo.
/// It decodes JSON after a leading `{`, else YAML.
fn read_json_text(source: &str) -> JsonRead {
    let parse = || {
        let mut parser = tree_sitter::Parser::new();
        crate::parsing::parse_with_grammar(&mut parser, Language::Yaml, source.as_bytes())
    };
    match source.trim_start().as_bytes().first() {
        Some(b'{') => match json_head(source) {
            JsonHead::Manifest(identity) => JsonRead {
                tree: parse(),
                identity: Some(identity),
            },
            JsonHead::NoManifest => JsonRead::default(),
            // Go may read what serde refuses.
            JsonHead::Unread => JsonRead {
                tree: parse(),
                identity: None,
            },
        },
        // kubectl refuses a top-level sequence.
        Some(b'[') | None => JsonRead::default(),
        Some(_) => JsonRead {
            tree: parse(),
            identity: None,
        },
    }
}

/// What serde reads of a stream of JSON values.
enum JsonHead {
    /// Identity of the first manifest.
    Manifest(Identity),
    /// Every value read; none is a manifest.
    NoManifest,
    /// serde stopped before any manifest.
    Unread,
}

/// What serde reads of `source`, a stream of JSON values.
fn json_head(source: &str) -> JsonHead {
    let stream = serde_json::Deserializer::from_str(source).into_iter::<Head>();
    for head in stream {
        match head {
            Ok(Head(Some(identity))) => return JsonHead::Manifest(identity),
            Ok(Head(None)) => {
                // No manifest yet; read the next value.
            }
            Err(_) => return JsonHead::Unread,
        }
    }
    JsonHead::NoManifest
}

/// Identity of one JSON object, when both fields are strings.
struct Head(Option<Identity>);

impl<'de> serde::Deserialize<'de> for Head {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(HeadVisitor)
    }
}

/// Reads the keys of one JSON object, skipping other values.
struct HeadVisitor;

impl<'de> Visitor<'de> for HeadVisitor {
    type Value = Head;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Head, A::Error> {
        let (mut api_version, mut kind) = (None, None);
        // A repeated key keeps its last value, as in Go.
        while let Some(key) = map.next_key::<String>()? {
            let slot = match key.as_str() {
                "apiVersion" => &mut api_version,
                "kind" => &mut kind,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            let field = map.next_value::<serde_json::Value>()?;
            *slot = field.as_str().map(str::to_owned);
        }
        Ok(Head(api_version.zip(kind)))
    }
}

/// Whether `node` is a mapping with `apiVersion` and `kind`.
/// Nested, it also needs `metadata`; else it references an object.
#[must_use]
pub fn is_k8s_manifest_mapping(node: Node, source: &[u8]) -> bool {
    let is_typed = has_key(node, source, "apiVersion") && has_key(node, source, "kind");
    let is_object = is_document_top(node) || has_key(node, source, "metadata");
    let is_mapping = matches!(node.kind(), "block_mapping" | "flow_mapping");
    is_mapping && is_typed && is_object
}

/// Whether `mapping` is the top mapping of a YAML document.
#[must_use]
pub fn is_document_top(mapping: Node) -> bool {
    let holder = mapping.parent().and_then(|block| block.parent());
    holder.is_some_and(|holder| holder.kind() == "document")
}

/// The mapping inside a `document` node, if any.
/// It unwraps the `block_node` or `flow_node` between them.
#[must_use]
pub fn top_mapping_of_document(document: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = document.walk();
    let node = document.named_children(&mut cursor).find(is_wrapper)?;
    as_mapping(node)
}

/// Whether `node` is a `block_node` or a `flow_node`.
#[must_use]
pub fn is_wrapper(node: &Node) -> bool {
    matches!(node.kind(), "block_node" | "flow_node")
}

/// Does `mapping` contain a pair whose key equals `key`?
#[must_use]
pub fn has_key(mapping: Node, source: &[u8], key: &str) -> bool {
    find_pair(mapping, source, key).is_some()
}

/// Find the pair under `mapping` whose key equals `key`.
#[must_use]
pub fn find_pair<'t>(mapping: Node<'t>, source: &[u8], key: &str) -> Option<Node<'t>> {
    let mut cursor = mapping.walk();
    mapping.named_children(&mut cursor).find(|child| {
        matches!(child.kind(), "block_mapping_pair" | "flow_pair")
            && pair_key_text(*child, source).as_deref() == Some(key)
    })
}

/// Pairs of `mapping`, in block or flow style.
#[must_use]
pub fn mapping_pairs(mapping: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = mapping.walk();
    mapping
        .named_children(&mut cursor)
        .filter(|child| matches!(child.kind(), "block_mapping_pair" | "flow_pair"))
        .collect()
}

/// Key and value of each scalar pair of `mapping`.
/// A null value reads as empty, as kubectl reads it.
/// A pair with an unreadable key or value is skipped.
#[must_use]
pub fn scalar_pairs(mapping: Node, source: &[u8]) -> Vec<(String, String)> {
    mapping_pairs(mapping)
        .into_iter()
        .filter_map(|pair| {
            let value_text = match pair_value_node(pair).map(|node| read_scalar(node, source)) {
                Some(Scalar::Text(text)) => text,
                None | Some(Scalar::Null) => String::new(),
                Some(Scalar::Unreadable) => return None,
            };
            Some((pair_key_text(pair, source)?, value_text))
        })
        .collect()
}

/// Key text of a mapping pair, as `scalar_text` reads it.
#[must_use]
pub fn pair_key_text(pair: Node, source: &[u8]) -> Option<String> {
    scalar_text(pair.child_by_field_name("key")?, source)
}

/// Value text of a mapping pair holding a scalar.
/// Read as `scalar_text` reads it.
#[must_use]
pub fn pair_scalar_value(pair: Node, source: &[u8]) -> Option<String> {
    scalar_text(pair_value_node(pair)?, source)
}

/// The scalar text of `pair`, or its template as written.
/// Helm renders an unquoted template, which parses as a mapping.
#[must_use]
pub fn pair_text(pair: Node, source: &[u8]) -> Option<String> {
    let template = || template_text(pair, source).map(|text| text.trim().to_owned());
    pair_scalar_value(pair, source).or_else(template)
}

/// Value node of a mapping pair, whatever its kind.
#[must_use]
pub fn pair_value_node<'t>(pair: Node<'t>) -> Option<Node<'t>> {
    pair.child_by_field_name("value")
}

/// How a YAML loader reads a scalar node.
enum Scalar {
    /// Its text, with escapes and line folds resolved.
    Text(String),
    /// A null, such as `~` or `!!null ''`.
    Null,
    /// A collection, alias, hiding tag or bad escape.
    Unreadable,
}

/// Text of scalar `node`, as a YAML loader reads it.
/// `None` for a null or an unreadable value.
fn scalar_text(node: Node, source: &[u8]) -> Option<String> {
    match read_scalar(node, source) {
        Scalar::Text(text) => Some(text),
        Scalar::Null | Scalar::Unreadable => None,
    }
}

/// Scalar `node`, as a YAML loader reads it.
/// Anchors and tags drop; escapes and line folds resolve.
fn read_scalar(node: Node, source: &[u8]) -> Scalar {
    if !is_wrapper(&node) {
        return Scalar::Unreadable;
    }
    let mut cursor = node.walk();
    let tags: Vec<&str> = node
        .named_children(&mut cursor)
        .filter(|part| part.kind() == "tag")
        .map(|tag| tag.utf8_text(source).unwrap_or_default())
        .collect();
    let is_unreadable = tags.iter().any(|tag| is_unreadable_tag(tag));
    let is_null_tagged = tags.iter().any(|tag| is_null_tag(tag));
    let Some(content) = value_content(node) else {
        // Properties alone read as an empty plain scalar.
        return if is_unreadable {
            Scalar::Unreadable
        } else if tags.is_empty() || is_null_tagged {
            Scalar::Null
        } else {
            Scalar::Text(String::new())
        };
    };
    if tags.is_empty() && is_plain_null(content) {
        return Scalar::Null;
    }
    let Ok(raw) = content.utf8_text(source) else {
        return Scalar::Unreadable;
    };
    let body = raw.get(1..raw.len().saturating_sub(1)).unwrap_or_default();
    let text = match content.kind() {
        "plain_scalar" => Some(fold_lines(raw, false)),
        "single_quote_scalar" => Some(fold_lines(body, false).replace("''", "'")),
        "double_quote_scalar" => decode_escapes(&fold_lines(body, true)),
        "block_scalar" => {
            let holder = node
                .parent()
                .map_or(0, |holder| holder.start_position().column);
            block_text(raw, holder)
        }
        _ => None,
    };
    match text.filter(|_| !is_unreadable) {
        Some(text) if is_null_tagged && NULL_TEXTS.contains(&text.as_str()) => Scalar::Null,
        // Loaders disagree on a null tag over other text.
        Some(_) if is_null_tagged => Scalar::Unreadable,
        Some(text) => Scalar::Text(text),
        None => Scalar::Unreadable,
    }
}

/// The texts every YAML loader reads as null.
const NULL_TEXTS: [&str; 5] = ["", "~", "null", "Null", "NULL"];

/// Whether `tag` may hide the text it tags.
/// A null tag over non-null text counts too.
#[must_use]
pub fn is_hiding_tag(tag: Node, source: &[u8]) -> bool {
    let text = tag.utf8_text(source).unwrap_or_default();
    let holder = tag.parent();
    let is_null_over_text = is_null_tag(text)
        && holder.is_some_and(|node| matches!(read_scalar(node, source), Scalar::Unreadable));
    is_unreadable_tag(text) || is_null_over_text
}

/// Value `node` past its tags, anchors and comments.
fn value_content(node: Node) -> Option<Node> {
    if !is_wrapper(&node) {
        return Some(node);
    }
    let mut cursor = node.walk();
    let mut parts = node.named_children(&mut cursor);
    parts.find(|part| !matches!(part.kind(), "anchor" | "tag" | "comment"))
}

/// Whether `content` is a plain null, such as `~`.
fn is_plain_null(content: Node) -> bool {
    let mut cursor = content.walk();
    let mut parts = content.named_children(&mut cursor);
    content.kind() == "plain_scalar" && parts.any(|part| part.kind() == "null_scalar")
}

/// Whether `tag` names the YAML null type.
/// Another tag keeps its text, as kubectl's loader keeps it.
fn is_null_tag(tag: &str) -> bool {
    matches!(tag, "!!null" | "!<tag:yaml.org,2002:null>")
}

/// Whether `tag` may turn its text into another value.
/// Binary data decodes, so it counts.
/// So may a `%` escape or a named handle.
fn is_unreadable_tag(tag: &str) -> bool {
    let is_binary = matches!(tag, "!!binary" | "!<tag:yaml.org,2002:binary>");
    let is_named = !tag.starts_with("!<")
        && tag
            .get(1..)
            .and_then(|rest| rest.find('!'))
            .is_some_and(|at| at > 0);
    is_binary || is_named || tag.contains('%')
}

/// `raw` with its line breaks folded as YAML folds them.
/// Breaks read as spaces, empty lines as `\n`.
/// With `is_double`, a final backslash joins lines.
fn fold_lines(raw: &str, is_double: bool) -> String {
    let mut lines = raw.split('\n').peekable();
    let mut folded = lines.next().unwrap_or_default().to_owned();
    let mut empty_lines = 0_usize;
    while let Some(line) = lines.next() {
        // The last line closes the scalar, even empty.
        if line.trim().is_empty() && lines.peek().is_some() {
            empty_lines = empty_lines.saturating_add(1);
            continue;
        }
        let kept = folded.trim_end_matches('\r').len();
        let backslashes = folded
            .get(..kept)
            .unwrap_or_default()
            .chars()
            .rev()
            .take_while(|&c| c == '\\');
        let is_joined = is_double && backslashes.fold(false, |is_odd, _| !is_odd);
        if is_joined {
            folded.truncate(kept.saturating_sub(1));
        } else {
            folded.truncate(folded.trim_end().len());
        }
        if empty_lines == 0 && !is_joined {
            folded.push(' ');
        }
        folded.extend(std::iter::repeat_n('\n', empty_lines));
        folded.push_str(line.trim_start());
        empty_lines = 0;
    }
    folded
}

/// `text` with each backslash escape decoded.
/// `None` on an escape a YAML loader rejects.
fn decode_escapes(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let decoded = match c {
            '\\' => decode_escape(&mut chars)?,
            other => other,
        };
        out.push(decoded);
    }
    Some(out)
}

/// The character an escape stands for, read past its backslash.
fn decode_escape(chars: &mut std::str::Chars) -> Option<char> {
    let width = match chars.next()? {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        letter => return simple_escape(letter),
    };
    let digits: String = chars.by_ref().take(width).collect();
    let is_hex = digits.len() == width && digits.chars().all(|c| c.is_ascii_hexdigit());
    let code = u32::from_str_radix(&digits, 16).ok().filter(|_| is_hex)?;
    char::from_u32(code)
}

/// The character a one-letter escape stands for.
fn simple_escape(letter: char) -> Option<char> {
    let decoded = match letter {
        '0' => '\0',
        'a' => '\u{7}',
        'b' => '\u{8}',
        't' | '\t' => '\t',
        'n' => '\n',
        'v' => '\u{b}',
        'f' => '\u{c}',
        'r' => '\r',
        'e' => '\u{1b}',
        'N' => '\u{85}',
        '_' => '\u{a0}',
        'L' => '\u{2028}',
        'P' => '\u{2029}',
        ' ' | '"' | '\'' | '/' | '\\' => letter,
        _ => return None,
    };
    Some(decoded)
}

/// Unwrap `flow_node` / `block_node` indirections to reach a mapping.
#[must_use]
pub fn as_mapping<'t>(node: Node<'t>) -> Option<Node<'t>> {
    let is_mapping = |n: &Node| matches!(n.kind(), "block_mapping" | "flow_mapping");
    if is_mapping(&node) {
        return Some(node);
    }
    if is_wrapper(&node) {
        let mut cursor = node.walk();
        return node.named_children(&mut cursor).find(is_mapping);
    }
    None
}

/// Unwrap indirections to reach a sequence.
#[must_use]
pub fn as_sequence<'t>(node: Node<'t>) -> Option<Node<'t>> {
    let is_sequence = |n: &Node| matches!(n.kind(), "block_sequence" | "flow_sequence");
    if is_sequence(&node) {
        return Some(node);
    }
    if is_wrapper(&node) {
        let mut cursor = node.walk();
        return node.named_children(&mut cursor).find(is_sequence);
    }
    None
}

/// The mapping of each item of `sequence`.
/// Items holding no mapping are skipped.
#[must_use]
pub fn sequence_item_mappings<'t>(sequence: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = sequence.walk();
    sequence
        .named_children(&mut cursor)
        .filter_map(|item| as_mapping(item_node(item)?))
        .collect()
}

/// Text of each scalar item of `node`, a sequence.
/// A lone scalar reads as one item.
/// An item that is no readable scalar is skipped.
#[must_use]
pub fn sequence_scalars(node: Node, source: &[u8]) -> Vec<String> {
    let Some(sequence) = as_sequence(node) else {
        return scalar_text(node, source).into_iter().collect();
    };
    let mut cursor = sequence.walk();
    sequence
        .named_children(&mut cursor)
        .filter_map(item_node)
        .filter_map(|item| scalar_text(item, source))
        .collect()
}

/// Whether the value of `pair` lists `item`.
#[must_use]
pub fn sequence_holds(pair: Node, source: &[u8], item: &str) -> bool {
    let scalars = pair_value_node(pair).map(|value| sequence_scalars(value, source));
    scalars.is_some_and(|scalars| scalars.iter().any(|text| text == item))
}

/// Node an item of a block or flow sequence holds.
fn item_node(item: Node) -> Option<Node> {
    if item.kind() != "block_sequence_item" {
        return Some(item);
    }
    let mut cursor = item.walk();
    item.named_children(&mut cursor).find(is_wrapper)
}

/// Starting from a top-level manifest `block_mapping`, return the `kind`
/// scalar value (e.g. `Deployment`, `Service`, `NetworkPolicy`).
#[must_use]
pub fn manifest_kind(manifest: Node, source: &[u8]) -> Option<String> {
    let pair = find_pair(manifest, source, "kind")?;
    pair_scalar_value(pair, source)
}

/// Walk a path of keys through nested block mappings. Each step unwraps
/// `block_node` / `block_mapping` indirections as needed. Returns the
/// mapping node at the end of the path, or `None` if any step is missing
/// or the terminal value is not a mapping.
#[must_use]
pub fn descend_mapping<'t>(mapping: Node<'t>, source: &[u8], path: &[&str]) -> Option<Node<'t>> {
    let mut current = mapping;
    for key in path {
        let pair = find_pair(current, source, key)?;
        let value = pair_value_node(pair)?;
        current = as_mapping(value)?;
    }
    Some(current)
}

/// The block or flow sequence at the end of `path`.
#[must_use]
pub fn descend_sequence<'t>(mapping: Node<'t>, source: &[u8], path: &[&str]) -> Option<Node<'t>> {
    let (last, prefix) = path.split_last()?;
    let parent = if prefix.is_empty() {
        mapping
    } else {
        descend_mapping(mapping, source, prefix)?
    };
    let pair = find_pair(parent, source, last)?;
    let value = pair_value_node(pair)?;
    as_sequence(value)
}

/// Locate the pod-template spec mapping for a workload manifest. Covers
/// `Deployment`/`StatefulSet`/`DaemonSet`/`ReplicaSet` (`spec.template.spec`),
/// `Job` (`spec.template.spec`), `CronJob` (`spec.jobTemplate.spec.template.spec`),
/// and a bare `Pod` (`spec`). Returns `None` if the manifest kind doesn't
/// carry a pod spec.
#[must_use]
pub fn pod_spec_mapping<'t>(manifest: Node<'t>, source: &[u8], kind: &str) -> Option<Node<'t>> {
    match kind {
        "Pod" => descend_mapping(manifest, source, &["spec"]),
        "CronJob" => descend_mapping(
            manifest,
            source,
            &["spec", "jobTemplate", "spec", "template", "spec"],
        ),
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => {
            descend_mapping(manifest, source, &["spec", "template", "spec"])
        }
        _ => None,
    }
}

/// Return every container mapping under a pod spec. Optionally include
/// init containers.
#[must_use]
pub fn containers_of_pod_spec<'t>(
    pod_spec: Node<'t>,
    source: &[u8],
    include_init: bool,
) -> Vec<Node<'t>> {
    let mut out = Vec::new();
    if let Some(seq) = descend_sequence(pod_spec, source, &["containers"]) {
        out.extend(sequence_item_mappings(seq));
    }
    if include_init && let Some(seq) = descend_sequence(pod_spec, source, &["initContainers"]) {
        out.extend(sequence_item_mappings(seq));
    }
    out
}

/// A typed field's value, as YAML 1.1 reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldValue<T> {
    /// A value of the field's type.
    Read(T),
    /// A template expression, judged once rendered.
    Templated,
    /// Anything else: no value, an alias, another type.
    Unreadable,
}

/// The integer the value of `pair` holds.
#[must_use]
pub fn pair_int_value(pair: Node, source: &[u8]) -> FieldValue<i64> {
    pair_value(pair, source, yaml_int)
}

/// The boolean the value of `pair` holds.
#[must_use]
pub fn pair_bool_value(pair: Node, source: &[u8]) -> FieldValue<bool> {
    pair_value(pair, source, yaml_bool)
}

/// The value of `pair`, its text read by `read`.
fn pair_value<T>(pair: Node, source: &[u8], read: fn(&str) -> Option<T>) -> FieldValue<T> {
    if is_templated(pair, source) {
        return FieldValue::Templated;
    }
    match pair_scalar_value(pair, source).as_deref().and_then(read) {
        Some(value) => FieldValue::Read(value),
        None => FieldValue::Unreadable,
    }
}

/// `pair` and the fault `fault_of` finds in it.
#[must_use]
pub fn pair_fault<'t>(
    pair: Option<Node<'t>>,
    fault_of: impl FnOnce(Node<'t>) -> Option<String>,
) -> Option<(Node<'t>, String)> {
    let pair = pair?;
    fault_of(pair).map(|fault| (pair, fault))
}

/// The fault of `field`, the integer `pair` holds.
/// `judge` names the fault of a readable value.
/// A template passes; an unreadable value is a fault.
#[must_use]
pub fn int_fault(
    pair: Node,
    source: &[u8],
    field: &str,
    judge: impl FnOnce(i64) -> Option<String>,
) -> Option<String> {
    fault(
        pair_int_value(pair, source),
        field,
        "a plain integer",
        judge,
    )
}

/// The fault of `field`, the boolean `pair` holds.
/// `judge` names the fault of a readable value.
/// A template passes; an unreadable value is a fault.
#[must_use]
pub fn bool_fault(
    pair: Node,
    source: &[u8],
    field: &str,
    judge: impl FnOnce(bool) -> Option<String>,
) -> Option<String> {
    fault(pair_bool_value(pair, source), field, "true or false", judge)
}

/// The fault of `field`, holding `value`.
/// `form` says how to write a readable value.
fn fault<T>(
    value: FieldValue<T>,
    field: &str,
    form: &str,
    judge: impl FnOnce(T) -> Option<String>,
) -> Option<String> {
    match value {
        FieldValue::Read(value) => judge(value),
        FieldValue::Templated => None,
        FieldValue::Unreadable => Some(format!("{field} is unreadable; write {form}.")),
    }
}

/// Boolean kubectl's YAML 1.1 loader reads from `text`.
/// The YAML 1.2 spellings are among them.
/// `None` for any other text.
#[must_use]
fn yaml_bool(text: &str) -> Option<bool> {
    match text {
        "y" | "Y" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" | "true" | "True" | "TRUE" => {
            Some(true)
        }
        "n" | "N" | "no" | "No" | "NO" | "off" | "Off" | "OFF" | "false" | "False" | "FALSE" => {
            Some(false)
        }
        _ => None,
    }
}

/// Whether the value of `pair` holds a template expression.
#[must_use]
pub fn is_templated(pair: Node, source: &[u8]) -> bool {
    template_text(pair, source).is_some()
}

/// The template the value of `pair` holds, as written.
/// A comment beside the value does not count.
/// An unquoted template parses as a flow mapping, or fails.
fn template_text<'s>(pair: Node, source: &'s [u8]) -> Option<&'s str> {
    let content = value_content(pair_value_node(pair)?)?;
    let text = content.utf8_text(source).ok()?;
    let is_template = match content.kind() {
        "flow_mapping" | "ERROR" => text.starts_with("{{"),
        // A block's header may hold a comment, never text.
        "block_scalar" => block_parts(text).1.contains("{{"),
        "plain_scalar" | "single_quote_scalar" | "double_quote_scalar" => text.contains("{{"),
        _ => false,
    };
    is_template.then_some(text)
}

/// Whether `pair` holds a template or a non-empty scalar.
/// An unquoted template parses as a mapping, not a scalar.
#[must_use]
pub fn is_set(pair: Node, source: &[u8]) -> bool {
    is_templated(pair, source)
        || pair_scalar_value(pair, source).is_some_and(|text| !text.is_empty())
}

/// Integer kubectl's YAML 1.1 loader reads from `text`.
/// Underscores drop; signs and base prefixes apply.
/// Prefixes: `0x`, `0o`, `0b`, or a leading `0`.
/// `None` otherwise, floats included.
#[must_use]
pub fn yaml_int(text: &str) -> Option<i64> {
    let digits = text.replace('_', "");
    let (is_negative, unsigned) = match digits.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, digits.strip_prefix('+').unwrap_or(&digits)),
    };
    let (radix, body) = int_base(unsigned);
    let is_valid = !body.is_empty() && body.chars().all(|c| c.is_digit(radix));
    let magnitude = i64::from_str_radix(body, radix).ok().filter(|_| is_valid)?;
    if is_negative {
        return magnitude.checked_neg();
    }
    Some(magnitude)
}

/// Radix and digits of an unsigned YAML 1.1 integer.
fn int_base(unsigned: &str) -> (u32, &str) {
    const PREFIXES: [(&str, u32); 6] = [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ];
    let prefixed = PREFIXES
        .iter()
        .find_map(|&(prefix, radix)| Some((radix, unsigned.strip_prefix(prefix)?)));
    let octal = unsigned
        .strip_prefix('0')
        .filter(|body| !body.is_empty())
        .map(|body| (8, body));
    prefixed.or(octal).unwrap_or((10, unsigned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::backend::{ANY_KIND, AstCheck, Backend, FindingScope};
    use std::path::Path;

    /// Runs `check` on the top mapping of `yaml`'s one document.
    fn with_top<T>(yaml: &str, check: impl Fn(Node, &[u8]) -> T) -> T {
        let mut parser = tree_sitter::Parser::new();
        let language = crate::files::Language::Yaml;
        let tree = crate::parsing::parse_with_grammar(&mut parser, language, yaml.as_bytes())
            .expect("the YAML parses");
        let root = tree.root_node();
        let mut cursor = root.walk();
        let document = root
            .named_children(&mut cursor)
            .find(|node| node.kind() == "document")
            .expect("one document");
        let top = top_mapping_of_document(document).expect("a top mapping");
        check(top, yaml.as_bytes())
    }

    /// Value of `key` in the top mapping of `yaml`.
    fn value_of(yaml: &str, key: &str) -> Option<String> {
        with_top(yaml, |top, source| {
            find_pair(top, source, key).and_then(|pair| pair_scalar_value(pair, source))
        })
    }

    #[test]
    fn a_scalar_reads_as_a_yaml_loader_reads_it() {
        let yaml = "a: !!str Kind\nb: &k Kind\nc: \"K\\u0069nd\"\nd: 'it''s'\n\
                    e: *k\nf: !!binary S2luZA==\ng: !local Kind\nh: # note\n  Kind\n\
                    i: !x:binary Kind\nj: !!bin%61ry S2luZA==\nk: !e!str Kind\n";
        for key in ["a", "b", "c", "g", "h", "i"] {
            assert_eq!(value_of(yaml, key).as_deref(), Some("Kind"), "{key}");
        }
        assert_eq!(value_of(yaml, "d").as_deref(), Some("it's"));
        for key in ["e", "f", "j", "k"] {
            assert_eq!(value_of(yaml, key), None, "{key}");
        }
    }

    // A null reads as no value. Another tag keeps the text.
    #[test]
    fn a_null_reads_as_no_value() {
        let yaml = "a: ~\nb: null\nc: NULL\nd: !!null ''\ne: !!str ~\nf: '~'\n\
                    g: !<tag:yaml.org,2002:null> ''\nh: !x:null Kind\n";
        for key in ["a", "b", "c", "d", "g"] {
            assert_eq!(value_of(yaml, key), None, "{key}");
        }
        assert_eq!(value_of(yaml, "e").as_deref(), Some("~"));
        assert_eq!(value_of(yaml, "f").as_deref(), Some("~"));
        assert_eq!(value_of(yaml, "h").as_deref(), Some("Kind"));
    }

    // Chomping and folding as YAML 1.1 defines them.
    #[test]
    fn a_block_scalar_reads_as_a_loader_reads_it() {
        let yaml = "a: |-\n  Kind\nb: >-\n  Ki\n  nd\nc: |\n  Kind\n\
                    e: >\n  one\n\n  two\n   three\nf: |2-\n   Kind\ng: !!str |-\n  Kind\n\
                    h: |+\n  Kind\n\n\ni: x\n";
        let expected = [
            ("a", "Kind"),
            ("b", "Ki nd"),
            ("c", "Kind\n"),
            ("e", "one\ntwo\n three\n"),
            ("f", " Kind"),
            ("g", "Kind"),
            ("h", "Kind\n"),
        ];
        for (key, text) in expected {
            assert_eq!(value_of(yaml, key).as_deref(), Some(text), "{key}");
        }
    }

    // kubectl reads a null label value as empty.
    #[test]
    fn a_null_pair_value_reads_as_empty() {
        let yaml = "a:\n  x: ~\n  y:\n  z: w\n  v: *q\n";
        let pairs = with_top(yaml, |top, source| {
            let pair = find_pair(top, source, "a").expect("a pair");
            let mapping = pair_value_node(pair)
                .and_then(as_mapping)
                .expect("a mapping");
            scalar_pairs(mapping, source)
        });
        let expected: Vec<(String, String)> = [("x", ""), ("y", ""), ("z", "w")]
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        assert_eq!(pairs, expected);
    }

    // Properties alone read as an empty plain scalar.
    // A null tag over other text hides it.
    #[test]
    fn properties_alone_read_as_an_empty_value() {
        let yaml = "m:\n  a: !!str\n  b: &x\n  c: !!null\n  d: !e!str\n  e: !!null Secret\n  \
                    f: !!null ''\n";
        let pairs = with_top(yaml, |top, source| {
            let pair = find_pair(top, source, "m").expect("a pair");
            let mapping = pair_value_node(pair)
                .and_then(as_mapping)
                .expect("a mapping");
            scalar_pairs(mapping, source)
        });
        let expected: Vec<(String, String)> = [("a", ""), ("b", ""), ("c", ""), ("f", "")]
            .iter()
            .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
            .collect();
        assert_eq!(pairs, expected);
    }

    // A comment beside a value is no template.
    #[test]
    fn only_the_value_counts_as_a_template() {
        let yaml = "a: !!bool # {{ x }}\n  true\nb: {{ x }}\nc: \"{{ x }}\"\nd: { # {{\n  }\n";
        let templated: Vec<bool> = ["a", "b", "c", "d"]
            .iter()
            .map(|key| {
                with_top(yaml, |top, source| {
                    find_pair(top, source, key).is_some_and(|pair| is_templated(pair, source))
                })
            })
            .collect();
        assert_eq!(templated, [false, true, true, false]);
    }

    // A loader folds a lone break to a space.
    // Each empty line after it reads as a line feed.
    #[test]
    fn an_empty_line_in_a_folded_scalar_reads_as_a_line_feed() {
        let yaml = "a: one\n\n  two\nb: 'one\n\n  two'\nc: \"one\n\n  two\"\n\
                    d: one\n\n\n  two\ne: \"one\x5c\n\n  two\"\nf: one\n  two\n";
        for key in ["a", "b", "c", "e"] {
            assert_eq!(value_of(yaml, key).as_deref(), Some("one\ntwo"), "{key}");
        }
        assert_eq!(value_of(yaml, "d").as_deref(), Some("one\n\ntwo"));
        assert_eq!(value_of(yaml, "f").as_deref(), Some("one two"));
    }

    // YAML 1.1 spellings, as kubectl's loader reads them.
    #[test]
    fn booleans_read_as_yaml_1_1() {
        let truths = [
            "y", "Y", "yes", "Yes", "YES", "on", "On", "ON", "true", "True", "TRUE",
        ];
        let falsehoods = [
            "n", "N", "no", "No", "NO", "off", "Off", "OFF", "false", "False", "FALSE",
        ];
        for text in truths {
            assert_eq!(yaml_bool(text), Some(true), "{text}");
        }
        for text in falsehoods {
            assert_eq!(yaml_bool(text), Some(false), "{text}");
        }
        for text in ["", "1", "0", "yES", "tRUE", "enabled"] {
            assert_eq!(yaml_bool(text), None, "{text}");
        }
    }

    #[test]
    fn integers_read_as_yaml_1_1() {
        let cases = [
            ("1", Some(1)),
            ("0x1", Some(1)),
            ("0o17", Some(15)),
            ("017", Some(15)),
            ("0b11", Some(3)),
            ("1_000", Some(1000)),
            ("+3", Some(3)),
            ("-2", Some(-2)),
            ("1.0", None),
            ("0x", None),
            ("0x-1", None),
            ("one", None),
        ];
        for (text, expected) in cases {
            assert_eq!(yaml_int(text), expected, "{text}");
        }
    }

    #[test]
    fn a_flow_mapping_reads_as_a_manifest() {
        let yaml = "{apiVersion: v1, kind: ConfigMap, metadata: {name: c, namespace: prod}}\n";
        let namespace = with_top(yaml, |top, source| {
            let metadata = descend_mapping(top, source, &["metadata"]);
            let pair = metadata.and_then(|mapping| find_pair(mapping, source, "namespace"));
            let is_manifest = is_k8s_manifest_mapping(top, source);
            is_manifest.then(|| pair.and_then(|pair| pair_scalar_value(pair, source)))
        });
        assert_eq!(namespace.flatten().as_deref(), Some("prod"));
    }

    // A Kubernetes rule added later cannot skip its scope.
    #[test]
    fn every_kubernetes_rule_declares_its_finding_scope() {
        let unscoped: Vec<&str> = crate::rules::all_rule_defs_static()
            .iter()
            .filter(|rule| rule.meta.id.starts_with("k8s-"))
            .filter(|rule| {
                let mut scopes = rule
                    .backends
                    .iter()
                    .map(|(_, backend)| backend.finding_scope());
                rule.backends.is_empty() || scopes.any(|scope| scope.is_none())
            })
            .map(|rule| rule.meta.id)
            .collect();
        assert_eq!(unscoped, Vec::<&str>::new());
    }

    /// A manifest of each kind a rule reads across documents.
    /// Each reference resolves, so each removal shows.
    const WORLD: &str = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
spec:
  selector:
    matchLabels:
      app: web
  template:
    metadata:
      labels:
        app: web
    spec:
      serviceAccountName: sa
      containers:
        - name: web
          image: web:1.0
          env:
            - name: A
              valueFrom:
                secretKeyRef:
                  name: s
                  key: a
            - name: B
              valueFrom:
                configMapKeyRef:
                  name: c
                  key: b
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: sa
---
apiVersion: v1
kind: Secret
metadata:
  name: s
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: c
---
apiVersion: v1
kind: Service
metadata:
  name: web
spec:
  selector:
    app: web
---
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: web
spec:
  rules:
    - http:
        paths:
          - backend:
              service:
                name: web
---
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata:
  name: web
spec:
  scaleTargetRef:
    kind: Deployment
    name: web
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: web
spec:
  podSelector:
    matchLabels:
      app: web
  ingress:
    - from:
        - podSelector:
            matchLabels:
              app: web
---
apiVersion: monitoring.coreos.com/v1
kind: ServiceMonitor
metadata:
  name: web
spec:
  selector:
    matchLabels:
      app: web
---
apiVersion: policy/v1
kind: PodDisruptionBudget
metadata:
  name: web
spec:
  selector:
    matchLabels:
      app: web
";

    /// Each Kubernetes rule's id, YAML check and scope.
    fn yaml_checks()
    -> impl Iterator<Item = (&'static str, &'static dyn AstCheck, Option<FindingScope>)> {
        let rules = crate::rules::all_rule_defs_static().iter();
        rules
            .filter(|rule| rule.meta.id.starts_with("k8s-"))
            .filter_map(|rule| {
                rule.backends.iter().find_map(|(language, backend)| {
                    let Backend::TreeSitter(check) = backend else {
                        return None;
                    };
                    let is_yaml = *language == Language::Yaml;
                    is_yaml.then(|| (rule.meta.id, check.as_ref(), backend.finding_scope()))
                })
            })
    }

    /// The `kind:` value of manifest `doc`.
    fn kind_of(doc: &str) -> String {
        let line = doc.lines().find_map(|line| line.strip_prefix("kind: "));
        line.unwrap_or_default().to_owned()
    }

    /// Each rule's findings on `docs`, as document kind and message.
    fn world_findings(docs: &[&str]) -> Vec<Vec<(String, String)>> {
        let text = docs.join("---\n");
        let sources = [("world.yaml", text.as_str())];
        let (_dir, project, paths) = crate::rules::test_helpers::k8s_project_from_sources(&sources);
        let firsts: Vec<usize> = docs
            .iter()
            .scan(1, |next: &mut usize, doc| {
                let first = *next;
                *next = first.saturating_add(doc.lines().count()).saturating_add(1);
                Some(first)
            })
            .collect();
        let file = crate::rules::file_ctx::default_static_file_ctx();
        let run = |check: &dyn AstCheck| {
            let found =
                crate::rules::test_helpers::run_ast_check(check, &text, &paths[0], &project, file);
            let mut found: Vec<(String, String)> = found
                .into_iter()
                .map(|diag| {
                    let index = firsts.partition_point(|first| *first <= diag.line);
                    (kind_of(docs[index.saturating_sub(1)]), diag.message)
                })
                .collect();
            found.sort();
            found
        };
        yaml_checks().map(|(_, check, _)| run(check)).collect()
    }

    /// Whether the code of rule `id` reads the manifest index.
    fn reads_the_index(id: &str) -> bool {
        let rules = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/rules");
        let files = std::fs::read_dir(rules.join(id.replace('-', "_")))
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        files.flatten().any(|file| {
            let code = std::fs::read_to_string(file.path()).unwrap_or_default();
            let body = code.split("#[cfg(test)]").next().unwrap_or_default();
            body.contains(".k8s_index()")
        })
    }

    // Removing each document shows which kinds a rule reads.
    // Such a rule must be linked to them.
    #[test]
    fn a_rule_reading_other_documents_is_linked_to_their_kinds() {
        let docs: Vec<&str> = WORLD.split("---\n").collect();
        let whole = world_findings(&docs);
        let mut read: Vec<Vec<String>> = vec![Vec::new(); whole.len()];
        for (gone, doc) in docs.iter().enumerate() {
            let kind = kind_of(doc);
            let mut rest = docs.clone();
            rest.remove(gone);
            let after = world_findings(&rest);
            for ((before, now), kinds) in whole.iter().zip(after).zip(&mut read) {
                let kept: Vec<_> = before
                    .iter()
                    .filter(|(of, _)| *of != kind)
                    .cloned()
                    .collect();
                if kept != now {
                    kinds.push(kind.clone());
                }
            }
        }
        let wrong: Vec<String> = yaml_checks()
            .zip(read)
            .filter_map(|((id, check, scope), kinds)| {
                let is_stream = check
                    .interested_kinds()
                    .is_some_and(|of| of.contains(&"stream"));
                let is_reader = is_stream || reads_the_index(id);
                let is_right = match scope {
                    Some(FindingScope::Linked(linked)) => {
                        let is_named = |kind: &String| {
                            linked.contains(&kind.as_str()) || linked.contains(&ANY_KIND)
                        };
                        is_reader && !kinds.is_empty() && kinds.iter().all(is_named)
                    }
                    Some(FindingScope::Line | FindingScope::Document) | None => {
                        !is_reader && kinds.is_empty()
                    }
                };
                (!is_right)
                    .then(|| format!("{id}: reads {kinds:?}, reader {is_reader}, scope {scope:?}"))
            })
            .collect();
        assert_eq!(wrong, Vec::<String>::new());
    }

    /// Substrings without which the engine skips `backend`.
    fn needles(backend: &Backend) -> Option<&'static [&'static str]> {
        match backend {
            Backend::Text(check) => check.prefilter(),
            Backend::TreeSitter(check) => check.prefilter(),
            // Kubernetes rules use no other backend.
            _ => None,
        }
    }

    /// Rules flagging `text` at `path`, as the engine runs them.
    /// The engine skips a check none of whose needles occur.
    fn kubernetes_findings(text: &str, path: &str) -> Vec<String> {
        let language = Language::from_path(Path::new(path));
        let rules = crate::rules::all_rule_defs_static().iter();
        let kubernetes = rules.filter(|rule| rule.meta.id.starts_with("k8s-"));
        let is_run = |rule: &&crate::rules::RuleDef| {
            let backend = rule.backends.iter().find(|(of, _)| Some(*of) == language);
            let needles = backend.and_then(|(_, backend)| needles(backend));
            needles.is_none_or(|needles| needles.iter().any(|needle| text.contains(needle)))
        };
        kubernetes
            .filter(is_run)
            .flat_map(|rule| crate::rules::test_helpers::run_rule_by_id(rule.meta.id, text, path))
            .map(|diag| diag.rule_id.to_string())
            .collect()
    }

    // An escape or an alias can hide any key.
    // So no Kubernetes rule skips a file on a substring.
    #[test]
    fn no_kubernetes_rule_skips_a_file_on_a_substring() {
        let filtering: Vec<&str> = crate::rules::all_rule_defs_static()
            .iter()
            .filter(|rule| rule.meta.id.starts_with("k8s-"))
            .filter(|rule| {
                rule.backends
                    .iter()
                    .any(|(_, backend)| needles(backend).is_some())
            })
            .map(|rule| rule.meta.id)
            .collect();
        assert_eq!(filtering, Vec::<&str>::new());
    }

    // The escaped key hides `apiVersion` from a substring search.
    #[test]
    fn judges_a_yaml_manifest_whose_keys_use_escapes() {
        let yaml =
            "\"api\x5cu0056ersion\": v1\nkind: Pod\nmetadata:\n  name: p\nspec:\n  hostIPC: true\n";
        assert!(!yaml.contains("apiVersion"), "{yaml}");
        assert!(
            kubernetes_findings(yaml, "pod.yaml")
                .iter()
                .any(|id| id == HOST_IPC)
        );
    }

    const HOST_IPC: &str = "k8s-no-host-ipc";

    /// A pod sharing the host IPC namespace, in JSON.
    const POD_IPC: &str =
        r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},"spec":{"hostIPC":true}}"#;

    // A substring prefilter misses this escaped key.
    #[test]
    fn judges_a_json_manifest_whose_keys_use_escapes() {
        let json = POD_IPC.replacen("apiVersion", "api\x5cu0056ersion", 1);
        assert!(!json.contains("apiVersion"), "{json}");
        assert!(
            kubernetes_findings(&json, "pod.json")
                .iter()
                .any(|id| id == HOST_IPC)
        );
    }

    // serde refuses a lone surrogate; Go decodes it.
    #[test]
    fn judges_a_json_manifest_serde_cannot_read() {
        let json = POD_IPC.replacen('{', "{\"x\x5cud800\":1,", 1);
        assert!(
            serde_json::from_str::<serde_json::Value>(&json).is_err(),
            "{json}"
        );
        assert!(
            kubernetes_findings(&json, "pod.json")
                .iter()
                .any(|id| id == HOST_IPC)
        );
    }

    // Comments and trailing commas, before and inside.
    #[test]
    fn leaves_a_jsonc_tsconfig_alone() {
        let tsconfig = "{\n  // Strict.\n  \"compilerOptions\": {\"strict\": true, /* ES */ \"target\": \"ES2022\",},\n}\n";
        let headed = format!("/* Base. */\n{tsconfig}");
        for json in [tsconfig, &headed] {
            assert_eq!(
                kubernetes_findings(json, "tsconfig.json"),
                Vec::<String>::new(),
                "{json}"
            );
        }
    }

    // A manifest nested in a config is no manifest.
    #[test]
    fn leaves_a_package_json_alone() {
        let package = r#"{"name":"app","version":"1.0.0","config":{"apiVersion":"v1","kind":"Pod","spec":{"hostIPC":true}}}"#;
        assert_eq!(
            kubernetes_findings(package, "package.json"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn leaves_a_package_lock_alone() {
        let lock = r#"{
  "name": "app",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {"name": "app", "dependencies": {"left-pad": "^1.3.0"}},
    "node_modules/left-pad": {"version": "1.3.0", "license": "WTFPL"}
  }
}
"#;
        assert_eq!(
            kubernetes_findings(lock, "package-lock.json"),
            Vec::<String>::new()
        );
    }
}
