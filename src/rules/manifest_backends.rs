//! Backends wrapping a Kubernetes manifest check.
//! JSON manifests read through the YAML grammar too.

use std::any::Any;
use std::path::Path;

use tree_sitter::{Node, Tree};

use crate::diagnostic::Diagnostic;
use crate::files::Language;
use crate::rules::backend::{AstCheck, Backend, CheckCtx, FindingScope, TextCheck};
use crate::rules::yaml_k8s_helpers::{self as y, read_json};

/// Backends judging a manifest written in YAML or in JSON.
/// `scope` names the lines that can make a finding.
#[must_use]
pub fn manifest_backends<C: AstCheck + 'static>(
    scope: FindingScope,
    check: impl Fn() -> C,
) -> Vec<(Language, Backend)> {
    let manifest = || Manifest {
        scope,
        check: check(),
    };
    vec![
        (Language::Yaml, Backend::TreeSitter(Box::new(manifest()))),
        (
            Language::Json,
            Backend::Text(Box::new(JsonManifest(manifest()))),
        ),
    ]
}

/// A manifest check, with the scope of its findings.
struct Manifest<C> {
    scope: FindingScope,
    check: C,
}

/// Whether the object `manifest` maps is a patch.
/// A patch sets only what it changes.
/// kustomize lists its patch files.
/// Others are named so and lack a required field.
#[must_use]
pub fn is_patch(manifest: Node, ctx: &CheckCtx) -> bool {
    let is_named = is_patch_file(ctx.path) && !is_whole(manifest, ctx.source.as_bytes());
    is_named || ctx.project.k8s_index().is_kustomize_patch(ctx.path)
}

/// Whether a patch omits the field at `path` of `holder`.
/// The live object then keeps its own value.
/// `holder` sits in `manifest`: a pod spec, a container.
#[must_use]
pub fn is_omitted_by_patch(manifest: Node, holder: Node, path: &[&str], ctx: &CheckCtx) -> bool {
    !has_field(holder, path, ctx.source.as_bytes()) && is_patch(manifest, ctx)
}

/// Whether `holder` holds a pair at the end of `path`.
fn has_field(holder: Node, path: &[&str], source: &[u8]) -> bool {
    let Some((key, parents)) = path.split_last() else {
        return false;
    };
    let parent = y::descend_mapping(holder, source, parents);
    parent.is_some_and(|parent| y::has_key(parent, source, key))
}

/// Whether `manifest` holds what the API requires to create it.
/// Workloads need a selector, and an image per container.
/// A Job needs a restart policy, a CronJob a schedule.
fn is_whole(manifest: Node, source: &[u8]) -> bool {
    let has = |path: &[&str]| has_field(manifest, path, source);
    let kind = y::manifest_kind(manifest, source).unwrap_or_default();
    let pod_spec = y::pod_spec_mapping(manifest, source, &kind);
    let is_runnable = pod_spec.is_some_and(|spec| has_images(spec, source));
    let is_restartable = pod_spec.is_some_and(|spec| y::has_key(spec, source, "restartPolicy"));
    let has_kind_fields = match kind.as_str() {
        "Deployment" | "ReplicaSet" | "StatefulSet" | "DaemonSet" => {
            is_runnable && has(&["spec", "selector"])
        }
        "Pod" => is_runnable,
        "Job" => is_runnable && is_restartable,
        "CronJob" => is_runnable && is_restartable && has(&["spec", "schedule"]),
        "HorizontalPodAutoscaler" => {
            has(&["spec", "scaleTargetRef"]) && has(&["spec", "maxReplicas"])
        }
        "Ingress" => has(&["spec", "rules"]) || has(&["spec", "defaultBackend"]),
        // Other kinds require a name only.
        _ => true,
    };
    has(&["metadata", "name"]) && has_kind_fields
}

/// Whether `pod_spec` runs containers, each naming its image.
fn has_images(pod_spec: Node, source: &[u8]) -> bool {
    let has_container = !y::containers_of_pod_spec(pod_spec, source, false).is_empty();
    let containers = y::containers_of_pod_spec(pod_spec, source, true);
    let has_image = |container: &Node| y::has_key(*container, source, "image");
    has_container && containers.iter().all(has_image)
}

/// Whether `path` is named as a patch file.
/// kubectl merges one into a live object.
/// `patch` opens or ends its name, or `patches` holds it.
fn is_patch_file(path: &Path) -> bool {
    let is_patch_word = |word: &str| word.eq_ignore_ascii_case("patch");
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let mut words = stem.split(['-', '_', '.']);
    let is_named =
        words.next().is_some_and(is_patch_word) || words.next_back().is_some_and(is_patch_word);
    let folder = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    let is_filed = folder.is_some_and(|name| name.eq_ignore_ascii_case("patches"));
    is_named || is_filed
}

impl<C: AstCheck> AstCheck for Manifest<C> {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        self.check.interested_kinds()
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        self.check.prefilter()
    }

    fn create_state(&self) -> Option<Box<dyn Any>> {
        self.check.create_state()
    }

    fn visit_node(
        &self,
        node: Node,
        ctx: &CheckCtx,
        state: Option<&mut dyn Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        self.check.visit_node(node, ctx, state, diagnostics);
    }

    fn finish(
        &self,
        ctx: &CheckCtx,
        state: Option<Box<dyn Any>>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        self.check.finish(ctx, state, diagnostics);
    }

    fn finding_scope(&self) -> Option<FindingScope> {
        Some(self.scope)
    }

    fn check(&self, ctx: &CheckCtx, tree: &Tree) -> Vec<Diagnostic> {
        self.check.check(ctx, tree)
    }
}

/// A manifest check run on JSON through the YAML grammar.
/// No substring prefilter: one misses a key written with escapes.
struct JsonManifest<C>(C);

impl<C: AstCheck> TextCheck for JsonManifest<C> {
    fn finding_scope(&self) -> Option<FindingScope> {
        self.0.finding_scope()
    }

    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic> {
        let tree = read_json(ctx.source).tree;
        tree.map(|tree| self.0.check(ctx, &tree))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_file_is_known_by_its_name() {
        let patches = [
            "c/deployment-patch.yaml",
            "c/patch-replicas.yml",
            "c/web.patch.yaml",
            "c/patches/web.yaml",
            "c/Patch.json",
        ];
        for path in patches {
            assert!(is_patch_file(Path::new(path)), "{path}");
        }
        let objects = [
            "c/deployment.yaml",
            "c/patched-web.yaml",
            "c/dispatch.yaml",
            "c/web-patch-notes.yaml",
        ];
        for path in objects {
            assert!(!is_patch_file(Path::new(path)), "{path}");
        }
    }
}
