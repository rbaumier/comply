//! Cross-file Kubernetes resource index built once per run.
//!
//! Rules that need cross-manifest visibility (HPA → Deployment, Ingress →
//! Service, ServiceAccount existence, env valueFrom resolves to a real
//! Secret/ConfigMap) currently re-parse the world per-rule. The index
//! parses every YAML file once and exposes name/label lookup tables.
//!
//! How it works:
//! - `K8sIndex::build(files)` walks every YAML and JSON file with
//!   tree-sitter-yaml. Multi-document YAML is supported — each
//!   `document` child of the root `stream` is inspected independently.
//! - For each k8s manifest (mapping with both `apiVersion` and `kind`):
//!   - record `(kind, namespace) → name` so rules can ask "does this
//!     `Service/web` exist in namespace `default`?";
//!   - for `Deployment` / `StatefulSet` / `DaemonSet` / `ReplicaSet` /
//!     `Job`: record `spec.template.metadata.labels` so rules can
//!     resolve a `Service`/`NetworkPolicy` selector against the actual
//!     pod label set;
//!   - for `Service`: record `spec.selector` so `ServiceMonitor`
//!     rules can confirm the target service has a matching selector.
//! - Missing namespace defaults to `"default"` (k8s implicit namespace).
//! - Labels and selectors are stored as plain string maps. Rules that
//!   need to test "does any workload's labels match all keys/values in
//!   this selector?" call `has_pods_matching`.

use std::path::{Path, PathBuf};

use rustc_hash::{FxHashMap, FxHashSet};

use rayon::prelude::*;
use tree_sitter::{Node, Parser, Tree};

use crate::files::{Language, SourceFile};
use crate::rules::path_utils::normalize_lexical;
use crate::rules::yaml_k8s_helpers as y;

/// Default Kubernetes namespace used when `metadata.namespace` is omitted.
const DEFAULT_NAMESPACE: &str = "default";

/// Kinds whose pod template labels the index records.
pub const POD_TEMPLATE_KINDS: &[&str] = &[
    "Deployment",
    "StatefulSet",
    "DaemonSet",
    "ReplicaSet",
    "Job",
];

/// Snapshot of Kubernetes resources parsed across the input set. Frozen
/// after `build` — all accessors are read-only.
#[derive(Debug, Default)]
pub struct K8sIndex {
    /// `(kind, namespace) → set of resource names`. Used by
    /// `has_resource` to answer "does this Service exist?".
    resources: FxHashMap<(String, String), FxHashSet<String>>,
    /// `(namespace, workload_name) → labels` extracted from
    /// `spec.template.metadata.labels` of Deployments/StatefulSets/
    /// DaemonSets/ReplicaSets/Jobs.
    pod_labels: FxHashMap<(String, String), FxHashMap<String, String>>,
    /// `(namespace, service_name) → selector labels` from
    /// `spec.selector` of Service manifests.
    service_selectors: FxHashMap<(String, String), FxHashMap<String, String>>,
    /// Files a kustomization reads as patches.
    patch_files: FxHashSet<PathBuf>,
}

impl K8sIndex {
    /// Index every YAML and JSON file of `files`.
    /// Other files are ignored.
    /// A file that fails to parse adds nothing.
    /// It raises no error.
    #[must_use]
    pub fn build(files: &[&SourceFile]) -> Self {
        let per_file: Vec<FileExtract> = files
            .par_iter()
            .filter(|f| is_manifest_language(f.language))
            .map_init(Parser::new, |parser, file| extract_for(parser, file))
            .flatten()
            .collect();
        Self::assemble(per_file)
    }

    /// The index `build` makes, from `sources` in order.
    /// Each source is a path and its bytes.
    #[must_use]
    pub fn from_sources(sources: &[(PathBuf, Vec<u8>)]) -> Self {
        let per_file: Vec<FileExtract> = sources
            .par_iter()
            .map(|(path, bytes)| FileExtract::of(path, bytes))
            .collect();
        Self::assemble(per_file)
    }

    /// The index of `per_file`. A later file wins a shared key.
    fn assemble(per_file: Vec<FileExtract>) -> Self {
        let mut idx = K8sIndex::default();
        for extract in per_file {
            idx.patch_files.extend(extract.patch_files);
            for resource in extract.resources {
                idx.resources
                    .entry((resource.kind, resource.namespace.clone()))
                    .or_default()
                    .insert(resource.name.clone());
                if let Some(labels) = resource.pod_template_labels {
                    idx.pod_labels
                        .insert((resource.namespace.clone(), resource.name.clone()), labels);
                }
                if let Some(selector) = resource.service_selector {
                    idx.service_selectors
                        .insert((resource.namespace, resource.name), selector);
                }
            }
        }
        idx
    }

    /// True if a resource of `kind` named `name` exists in `namespace`.
    /// Callers read namespaces through `namespace_of`.
    #[must_use]
    pub fn has_resource(&self, kind: &str, namespace: &str, name: &str) -> bool {
        self.resources.iter().any(|((indexed_kind, ns), names)| {
            indexed_kind == kind && namespaces_meet(ns, namespace) && names.contains(name)
        })
    }

    /// Pod-template labels for a workload, or `None` if the workload
    /// isn't indexed (or has no `spec.template.metadata.labels`).
    #[must_use]
    pub fn pod_template_labels(
        &self,
        namespace: &str,
        workload_name: &str,
    ) -> Option<&FxHashMap<String, String>> {
        let exact = (namespace.to_owned(), workload_name.to_owned());
        self.pod_labels.get(&exact).or_else(|| {
            self.pod_labels
                .iter()
                .find(|((ns, name), _)| name == workload_name && namespaces_meet(ns, namespace))
                .map(|(_, labels)| labels)
        })
    }

    /// True if at least one indexed workload in `namespace` has a
    /// pod-template label set that contains every (key, value) pair in
    /// `selector`. An empty selector matches every workload — that
    /// matches Kubernetes' real semantics for `Service.spec.selector`
    /// (an empty selector is treated as "select nothing" by the API
    /// server, but most of our rules want to call out missing selectors
    /// before they reach this index).
    #[must_use]
    pub fn has_pods_matching(&self, namespace: &str, selector: &FxHashMap<String, String>) -> bool {
        if selector.is_empty() {
            // Conservatively match: an empty selector can't be proved
            // dangling by this index. Callers that want to flag empty
            // selectors should do so before calling here.
            return self
                .pod_labels
                .keys()
                .any(|(ns, _)| namespaces_meet(ns, namespace));
        }
        self.pod_labels
            .iter()
            .filter(|((ns, _), _)| namespaces_meet(ns, namespace))
            .any(|(_, labels)| selector.iter().all(|(k, v)| labels.get(k) == Some(v)))
    }

    /// Selector labels for a `Service` manifest, or `None` if no such
    /// service is indexed.
    #[must_use]
    pub fn service_selector(
        &self,
        namespace: &str,
        name: &str,
    ) -> Option<&FxHashMap<String, String>> {
        let exact = (namespace.to_owned(), name.to_owned());
        self.service_selectors.get(&exact).or_else(|| {
            self.service_selectors
                .iter()
                .find(|((ns, service), _)| service == name && namespaces_meet(ns, namespace))
                .map(|(_, selector)| selector)
        })
    }

    /// Whether a kustomization reads `path` as a patch.
    #[must_use]
    pub fn is_kustomize_patch(&self, path: &Path) -> bool {
        self.patch_files.contains(&normalize_lexical(path))
    }

    /// True when no Kubernetes resources were indexed. Useful for rules
    /// that want to short-circuit in single-file/test contexts.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }
}

/// One indexed manifest's contribution to the global index.
#[derive(Debug, PartialEq, Eq)]
struct ResourceEntry {
    kind: String,
    namespace: String,
    name: String,
    pod_template_labels: Option<FxHashMap<String, String>>,
    service_selector: Option<FxHashMap<String, String>>,
}

/// What one YAML or JSON file adds to the index.
/// Two files with equal facts add the same entries.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FileExtract {
    resources: Vec<ResourceEntry>,
    /// Files this kustomization reads as patches.
    patch_files: Vec<PathBuf>,
}

impl FileExtract {
    /// The facts of `source`, which the file at `path` holds.
    /// Bytes that are not UTF-8 add nothing, as in `build`.
    /// A file neither YAML nor JSON adds nothing.
    #[must_use]
    pub fn of(path: &Path, source: &[u8]) -> Self {
        let language = Language::from_path(path).filter(|language| is_manifest_language(*language));
        let text = std::str::from_utf8(source).ok();
        language
            .zip(text)
            .and_then(|(language, text)| extract_source(&mut Parser::new(), path, language, text))
            .unwrap_or_default()
    }
}

/// Whether files in `language` may hold manifests.
#[must_use]
pub fn is_manifest_language(language: Language) -> bool {
    matches!(language, Language::Yaml | Language::Json)
}

/// The namespace of `manifest`, `default` when unset.
/// A template reads as written; it meets every namespace.
#[must_use]
pub fn namespace_of(manifest: Node, source: &[u8]) -> String {
    y::descend_mapping(manifest, source, &["metadata"])
        .and_then(|metadata| y::find_pair(metadata, source, "namespace"))
        .and_then(|pair| y::pair_text(pair, source))
        .filter(|namespace| !namespace.is_empty())
        .unwrap_or_else(|| DEFAULT_NAMESPACE.to_owned())
}

/// Whether objects in namespaces `one` and `other` may meet.
/// A template meets any namespace: Helm installs both forms together.
/// A real namespace never holds braces.
fn namespaces_meet(one: &str, other: &str) -> bool {
    let is_templated = |namespace: &str| namespace.contains("{{");
    one == other || is_templated(one) || is_templated(other)
}

fn extract_for(parser: &mut Parser, file: &SourceFile) -> Option<FileExtract> {
    // A staged run reads the index, never the disk.
    let source = crate::index_view::read_to_string(&file.path).ok()?;
    extract_source(parser, &file.path, file.language, &source)
}

/// The facts of `source`, the file at `path` in `language`.
/// `None` when it holds no manifest.
fn extract_source(
    parser: &mut Parser,
    path: &Path,
    language: Language,
    source: &str,
) -> Option<FileExtract> {
    // A manifest names `apiVersion`, maybe through an escape.
    // A kustomization may name none.
    let bytes = source.as_bytes();
    let is_kustomization = is_kustomization(path);
    let is_candidate = is_kustomization || memchr::memmem::find(bytes, b"apiVersion").is_some();
    if !is_candidate && memchr::memchr(b'\\', bytes).is_none() {
        return None;
    }
    let tree = manifest_tree(parser, language, source)?;
    let mut extract = extract_from_tree(&tree, bytes);
    if is_kustomization {
        extract.patch_files = patch_files(&tree, bytes, path);
    }
    Some(extract)
}

/// The syntax tree of `source`, a manifest file in `language`.
/// `None` for another language, or when parsing fails.
fn manifest_tree(parser: &mut Parser, language: Language, source: &str) -> Option<Tree> {
    match language {
        // kubectl reads JSON as the rules do.
        Language::Json => y::read_json(source).tree,
        Language::Yaml => {
            let grammar: tree_sitter::Language = tree_sitter_yaml::LANGUAGE.into();
            parser.set_language(&grammar).ok()?;
            parser.parse(source.as_bytes(), None)
        }
        Language::TypeScript
        | Language::Tsx
        | Language::JavaScript
        | Language::Rust
        | Language::Vue
        | Language::Toml
        | Language::Css
        | Language::Dockerfile
        | Language::Sql
        | Language::Markdown
        | Language::Html
        | Language::Nginx => None,
    }
}

/// A manifest object and the lines of its document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedObject {
    /// Its kind.
    pub kind: String,
    /// Its namespace and name; `None` when it names none.
    pub id: Option<(String, String)>,
    /// The first line of its document, from 1.
    pub first: usize,
    /// The last line of its document.
    pub last: usize,
}

/// The manifest objects of `source`, in order.
/// `path` names the file, and so its language.
/// A file that does not parse holds none.
#[must_use]
pub fn placed_objects(path: &Path, source: &str) -> Vec<PlacedObject> {
    let language = Language::from_path(path).filter(|language| is_manifest_language(*language));
    let tree = language.and_then(|language| manifest_tree(&mut Parser::new(), language, source));
    let Some(tree) = tree else {
        return Vec::new();
    };
    let bytes = source.as_bytes();
    let root = tree.root_node();
    let mut cursor = root.walk();
    let documents = root.named_children(&mut cursor);
    documents
        .filter(|document| document.kind() == "document")
        .filter_map(|document| {
            let mapping = y::top_mapping_of_document(document)?;
            let is_manifest = y::is_k8s_manifest_mapping(mapping, bytes);
            let kind = y::manifest_kind(mapping, bytes).filter(|_| is_manifest)?;
            let metadata = y::descend_mapping(mapping, bytes, &["metadata"]);
            let name = metadata.and_then(|metadata| y::find_pair(metadata, bytes, "name"));
            let name = name.and_then(|pair| y::pair_text(pair, bytes));
            let id = name.map(|name| (namespace_of(mapping, bytes), name));
            let (start, end) = (document.start_position(), document.end_position());
            // A document ends where the next row starts.
            let last = end.row.saturating_add(usize::from(end.column > 0));
            let first = start.row.saturating_add(1);
            Some(PlacedObject {
                kind,
                id,
                first,
                last: last.max(first),
            })
        })
        .collect()
}

/// Whether kustomize reads the file at `path`.
fn is_kustomization(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    matches!(name, Some("kustomization.yaml" | "kustomization.yml"))
}

/// The files the kustomization at `path` reads as patches.
/// Each resolves against its folder. An inline patch names none.
fn patch_files(tree: &Tree, source: &[u8], path: &Path) -> Vec<PathBuf> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut documents = root.named_children(&mut cursor);
    let Some(top) = documents.find_map(y::top_mapping_of_document) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for key in ["patches", "patchesJson6902"] {
        let entries = y::descend_sequence(top, source, &[key]).map(y::sequence_item_mappings);
        let paths = entries.unwrap_or_default().into_iter();
        let pairs = paths.filter_map(|entry| y::find_pair(entry, source, "path"));
        names.extend(pairs.filter_map(|pair| y::pair_scalar_value(pair, source)));
    }
    let merged = y::find_pair(top, source, "patchesStrategicMerge").and_then(y::pair_value_node);
    let scalars = merged.map(|value| y::sequence_scalars(value, source));
    names.extend(
        scalars
            .unwrap_or_default()
            .into_iter()
            .filter(|name| !name.contains('\n')),
    );
    let folder = path.parent().unwrap_or(Path::new(""));
    names
        .iter()
        .map(|name| normalize_lexical(&folder.join(name)))
        .collect()
}

/// Walk the YAML stream → document children, extracting one
/// `ResourceEntry` per k8s manifest. Multi-document files (separated by
/// `---`) contribute one entry per document.
fn extract_from_tree(tree: &Tree, source: &[u8]) -> FileExtract {
    let mut out = FileExtract::default();
    let root = tree.root_node();
    // The root is `stream`. Iterate `document` children.
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if child.kind() != "document" {
            continue;
        }
        let Some(mapping) = y::top_mapping_of_document(child) else {
            continue;
        };
        if !y::is_k8s_manifest_mapping(mapping, source) {
            continue;
        }
        if let Some(entry) = extract_resource(mapping, source) {
            out.resources.push(entry);
        }
    }
    out
}

fn extract_resource(mapping: Node, source: &[u8]) -> Option<ResourceEntry> {
    let kind = y::manifest_kind(mapping, source)?;
    let metadata = y::descend_mapping(mapping, source, &["metadata"])?;
    let name_pair = y::find_pair(metadata, source, "name")?;
    let name = y::pair_text(name_pair, source)?;
    let namespace = namespace_of(mapping, source);

    let pod_template_labels = POD_TEMPLATE_KINDS
        .contains(&kind.as_str())
        .then(|| y::descend_mapping(mapping, source, &["spec", "template", "metadata", "labels"]))
        .flatten()
        .map(|m| extract_string_map(m, source));

    let service_selector = if kind == "Service" {
        y::descend_mapping(mapping, source, &["spec", "selector"])
            .map(|m| extract_string_map(m, source))
    } else {
        None
    };

    Some(ResourceEntry {
        kind,
        namespace,
        name,
        pod_template_labels,
        service_selector,
    })
}

/// Every scalar pair of `mapping`, as a string map.
/// A nested value is skipped; no label holds one.
fn extract_string_map(mapping: Node, source: &[u8]) -> FxHashMap<String, String> {
    y::scalar_pairs(mapping, source).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // Each document gives its object and its lines.
    #[test]
    fn placed_objects_span_their_documents() {
        let source = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: a\n  \
                      namespace: n\n---\napiVersion: v1\nkind: Secret\nmetadata:\n  \
                      labels: {}\n";
        let objects = placed_objects(Path::new("r.yaml"), source);
        let named = ("n".to_owned(), "a".to_owned());
        let spans: Vec<_> = objects
            .iter()
            .map(|object| (object.kind.as_str(), object.id.clone(), object.last))
            .collect();
        assert_eq!(
            spans,
            [("ServiceAccount", Some(named), 5), ("Secret", None, 10)]
        );
        let starts: Vec<usize> = objects.iter().map(|object| object.first).collect();
        assert!(matches!(starts.as_slice(), [1, 6 | 7]), "{starts:?}");
        assert!(placed_objects(Path::new("r.toml"), source).is_empty());
    }

    // An image is no index fact; a pod label is.
    #[test]
    fn facts_move_with_labels_not_with_images() {
        let manifest = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: w\nspec:\n  template:\n    metadata:\n      labels:\n        app: w\n    spec:\n      containers:\n        - image: a:1\n";
        let path = Path::new("w.yaml");
        let facts = FileExtract::of(path, manifest.as_bytes());
        let retagged = manifest.replace("a:1", "a:2");
        assert_eq!(facts, FileExtract::of(path, retagged.as_bytes()));
        let relabelled = manifest.replace("app: w", "app: v");
        assert_ne!(facts, FileExtract::of(path, relabelled.as_bytes()));
        let sources = [(PathBuf::from("w.yaml"), manifest.as_bytes().to_vec())];
        let index = K8sIndex::from_sources(&sources);
        assert!(index.has_resource("Deployment", "default", "w"));
    }

    fn build_index(files: &[(&str, &str)]) -> (TempDir, K8sIndex, Vec<PathBuf>) {
        let dir = TempDir::new().unwrap();
        let mut sources = Vec::new();
        let mut paths = Vec::new();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
            sources.push(SourceFile {
                path: p.clone(),
                language: Language::Yaml,
            });
            paths.push(p);
        }
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = K8sIndex::build(&refs);
        (dir, index, paths)
    }

    #[test]
    fn indexes_deployment_with_default_namespace() {
        let (_dir, index, _paths) = build_index(&[(
            "deploy.yaml",
            "apiVersion: apps/v1\n\
             kind: Deployment\n\
             metadata:\n  name: web\n\
             spec:\n  template:\n    metadata:\n      labels:\n        app: web\n    spec:\n      containers:\n      - name: c\n        image: nginx\n",
        )]);
        assert!(index.has_resource("Deployment", "default", "web"));
        let labels = index.pod_template_labels("default", "web").unwrap();
        assert_eq!(labels.get("app"), Some(&"web".to_string()));
    }

    #[test]
    fn indexes_service_selector() {
        let (_dir, index, _paths) = build_index(&[(
            "svc.yaml",
            "apiVersion: v1\n\
             kind: Service\n\
             metadata:\n  name: api\n  namespace: prod\n\
             spec:\n  selector:\n    app: api\n    tier: backend\n",
        )]);
        let sel = index.service_selector("prod", "api").unwrap();
        assert_eq!(sel.get("app"), Some(&"api".to_string()));
        assert_eq!(sel.get("tier"), Some(&"backend".to_string()));
        assert!(index.has_resource("Service", "prod", "api"));
    }

    #[test]
    fn has_pods_matching_succeeds_when_all_keys_match() {
        let (_dir, index, _paths) = build_index(&[(
            "deploy.yaml",
            "apiVersion: apps/v1\n\
             kind: Deployment\n\
             metadata:\n  name: web\n\
             spec:\n  template:\n    metadata:\n      labels:\n        app: web\n        tier: frontend\n    spec:\n      containers:\n      - name: c\n        image: nginx\n",
        )]);
        let mut sel = FxHashMap::default();
        sel.insert("app".to_string(), "web".to_string());
        assert!(index.has_pods_matching("default", &sel));

        sel.insert("tier".to_string(), "frontend".to_string());
        assert!(index.has_pods_matching("default", &sel));

        sel.insert("missing".to_string(), "nope".to_string());
        assert!(!index.has_pods_matching("default", &sel));
    }

    #[test]
    fn has_pods_matching_respects_namespace() {
        let (_dir, index, _paths) = build_index(&[(
            "deploy.yaml",
            "apiVersion: apps/v1\n\
             kind: Deployment\n\
             metadata:\n  name: web\n  namespace: prod\n\
             spec:\n  template:\n    metadata:\n      labels:\n        app: web\n    spec:\n      containers:\n      - name: c\n        image: nginx\n",
        )]);
        let mut sel = FxHashMap::default();
        sel.insert("app".to_string(), "web".to_string());
        assert!(index.has_pods_matching("prod", &sel));
        assert!(!index.has_pods_matching("default", &sel));
    }

    #[test]
    fn multi_document_yaml_indexes_all_resources() {
        let (_dir, index, _paths) = build_index(&[(
            "all.yaml",
            "apiVersion: v1\n\
             kind: Service\n\
             metadata:\n  name: api\n\
             spec:\n  selector:\n    app: api\n\
             ---\n\
             apiVersion: apps/v1\n\
             kind: Deployment\n\
             metadata:\n  name: api\n\
             spec:\n  template:\n    metadata:\n      labels:\n        app: api\n    spec:\n      containers:\n      - name: c\n        image: nginx\n",
        )]);
        assert!(index.has_resource("Service", "default", "api"));
        assert!(index.has_resource("Deployment", "default", "api"));
        let labels = index.pod_template_labels("default", "api").unwrap();
        assert_eq!(labels.get("app"), Some(&"api".to_string()));
    }

    #[test]
    fn missing_namespace_defaults_to_default() {
        let (_dir, index, _paths) = build_index(&[(
            "sa.yaml",
            "apiVersion: v1\n\
             kind: ServiceAccount\n\
             metadata:\n  name: deployer\n",
        )]);
        assert!(index.has_resource("ServiceAccount", "default", "deployer"));
        assert!(!index.has_resource("ServiceAccount", "prod", "deployer"));
    }

    // kubectl applies a JSON manifest too.
    #[test]
    fn a_json_manifest_is_indexed_with_its_labels() {
        let json = r#"{"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "web"},
            "spec": {"template": {"metadata": {"labels": {"app": "web"}}}}}"#;
        let sources = [(PathBuf::from("d.json"), json.as_bytes().to_vec())];
        let index = K8sIndex::from_sources(&sources);
        let labels = index
            .pod_template_labels("default", "web")
            .expect("indexed");
        assert_eq!(labels.get("app").map(String::as_str), Some("web"));
    }

    // Helm renders a template, quoted or not, alike.
    #[test]
    fn a_templated_namespace_reads_alike_quoted_or_not() {
        let template = "{{ .Release.Namespace }}";
        for namespace in [template.to_owned(), format!("\"{template}\"")] {
            let manifest = format!(
                "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: api\n  namespace: {namespace}\n"
            );
            let sources = [(PathBuf::from("sa.yaml"), manifest.into_bytes())];
            let index = K8sIndex::from_sources(&sources);
            assert!(
                index.has_resource("ServiceAccount", template, "api"),
                "{namespace}"
            );
        }
    }

    // Helm installs a templated object beside an unset one.
    // A literal namespace meets the template too.
    #[test]
    fn a_templated_namespace_meets_every_namespace() {
        let templated = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: api\n  \
             namespace: {{ .Release.Namespace }}\n";
        let sources = [(PathBuf::from("sa.yaml"), templated.as_bytes().to_vec())];
        let index = K8sIndex::from_sources(&sources);
        assert!(index.has_resource("ServiceAccount", "default", "api"));
        assert!(index.has_resource("ServiceAccount", "prod", "api"));
        let unset = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: web\n";
        let sources = [(PathBuf::from("sa.yaml"), unset.as_bytes().to_vec())];
        let index = K8sIndex::from_sources(&sources);
        assert!(index.has_resource("ServiceAccount", "{{ .Release.Namespace }}", "web"));
        assert!(!index.has_resource("ServiceAccount", "prod", "web"));
    }

    // An escape can hide the key a prefilter looks for.
    #[test]
    fn an_escaped_api_version_key_is_indexed() {
        let manifest = b"\"api\\x56ersion\": v1\nkind: ServiceAccount\nmetadata:\n  name: api\n";
        let sources = [(PathBuf::from("sa.yaml"), manifest.to_vec())];
        let index = K8sIndex::from_sources(&sources);
        assert!(index.has_resource("ServiceAccount", "default", "api"));
    }

    #[test]
    fn non_k8s_yaml_is_ignored() {
        let (_dir, index, _paths) = build_index(&[(
            "config.yaml",
            "name: ci\non: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
        )]);
        assert!(index.is_empty());
    }

    #[test]
    fn empty_input_yields_empty_index() {
        let index = K8sIndex::build(&[]);
        assert!(index.is_empty());
        assert!(!index.has_resource("Service", "default", "x"));
        assert!(index.pod_template_labels("default", "x").is_none());
    }

    #[test]
    fn statefulset_pod_labels_indexed() {
        let (_dir, index, _paths) = build_index(&[(
            "ss.yaml",
            "apiVersion: apps/v1\n\
             kind: StatefulSet\n\
             metadata:\n  name: db\n\
             spec:\n  template:\n    metadata:\n      labels:\n        app: db\n    spec:\n      containers:\n      - name: c\n        image: postgres\n",
        )]);
        let labels = index.pod_template_labels("default", "db").unwrap();
        assert_eq!(labels.get("app"), Some(&"db".to_string()));
    }
}
