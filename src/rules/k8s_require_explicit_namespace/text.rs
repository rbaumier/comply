//! k8s-require-explicit-namespace tree-sitter backend (YAML AST).
//!
//! Namespaced resources must set `metadata.namespace` explicitly.
//! Cluster-scoped kinds, kustomize files and lists are exempt.
//! Objects nested in another, and references, are exempt too.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::yaml_k8s_helpers as y;

/// Kubernetes' cluster-scoped kinds, by API group (`""` is core).
/// From its discovery documents, releases 1.34 to 1.37.
/// A custom kind sharing a name keeps its own scope.
const CLUSTER_SCOPED: &[(&str, &str)] = &[
    ("", "ComponentStatus"),
    ("", "Namespace"),
    ("", "Node"),
    ("", "PersistentVolume"),
    ("admissionregistration.k8s.io", "MutatingAdmissionPolicy"),
    ("admissionregistration.k8s.io", "MutatingAdmissionPolicyBinding"),
    ("admissionregistration.k8s.io", "MutatingWebhookConfiguration"),
    ("admissionregistration.k8s.io", "ValidatingAdmissionPolicy"),
    ("admissionregistration.k8s.io", "ValidatingAdmissionPolicyBinding"),
    ("admissionregistration.k8s.io", "ValidatingWebhookConfiguration"),
    ("apiextensions.k8s.io", "CustomResourceDefinition"),
    ("apiregistration.k8s.io", "APIService"),
    ("authentication.k8s.io", "SelfSubjectReview"),
    ("authentication.k8s.io", "TokenReview"),
    ("authorization.k8s.io", "SelfSubjectAccessReview"),
    ("authorization.k8s.io", "SelfSubjectRulesReview"),
    ("authorization.k8s.io", "SubjectAccessReview"),
    ("certificates.k8s.io", "CertificateSigningRequest"),
    ("certificates.k8s.io", "ClusterTrustBundle"),
    ("flowcontrol.apiserver.k8s.io", "FlowSchema"),
    ("flowcontrol.apiserver.k8s.io", "PriorityLevelConfiguration"),
    ("internal.apiserver.k8s.io", "StorageVersion"),
    ("networking.k8s.io", "IPAddress"),
    ("networking.k8s.io", "IngressClass"),
    ("networking.k8s.io", "ServiceCIDR"),
    ("node.k8s.io", "RuntimeClass"),
    ("rbac.authorization.k8s.io", "ClusterRole"),
    ("rbac.authorization.k8s.io", "ClusterRoleBinding"),
    ("resource.k8s.io", "DeviceClass"),
    ("resource.k8s.io", "DeviceTaintRule"),
    ("resource.k8s.io", "ResourcePoolStatusRequest"),
    ("resource.k8s.io", "ResourceSlice"),
    ("scheduling.k8s.io", "PriorityClass"),
    ("storage.k8s.io", "CSIDriver"),
    ("storage.k8s.io", "CSINode"),
    ("storage.k8s.io", "StorageClass"),
    ("storage.k8s.io", "VolumeAttachment"),
    ("storage.k8s.io", "VolumeAttributesClass"),
    ("storagemigration.k8s.io", "StorageVersionMigration"),
];

/// Common add-ons' kinds that take no namespace.
/// The kustomize files are build inputs, not objects.
const ADD_ON_NAMESPACELESS: &[(&str, &str)] = &[
    ("argoproj.io", "ClusterAnalysisTemplate"),
    ("capsule.clastix.io", "GlobalTenantResource"),
    ("capsule.clastix.io", "Tenant"),
    ("cert-manager.io", "ClusterIssuer"),
    ("gateway.networking.k8s.io", "GatewayClass"),
    ("kustomize.config.k8s.io", "Component"),
    ("kustomize.config.k8s.io", "Kustomization"),
    ("kyverno.io", "ClusterCleanupPolicy"),
    ("kyverno.io", "ClusterPolicy"),
    ("policies.kyverno.io", "MutatingPolicy"),
    ("policies.kyverno.io", "ValidatingPolicy"),
    ("remediation.medik8s.io", "NodeHealthCheck"),
    ("snapshot.storage.k8s.io", "VolumeSnapshotClass"),
    ("snapshot.storage.k8s.io", "VolumeSnapshotContent"),
];

crate::ast_check! { |node, source, ctx, diagnostics|
    if !y::is_k8s_manifest_mapping(node, source) || !is_applied_as_is(node, source) {
        return;
    }
    let kind_pair = y::find_pair(node, source, "kind");
    let Some(kind) = y::manifest_kind(node, source) else {
        // An alias, a block or binary data hides the kind.
        if let Some(pair) = kind_pair.filter(|pair| !y::is_templated(*pair, source)) {
            let message = "kind is unreadable; write it as a plain string.";
            diagnostics.push(Diagnostic::at_node(ctx.path, &pair, super::META.id, message.into(), Severity::Error));
        }
        return;
    };
    let api_version = y::find_pair(node, source, "apiVersion")
        .and_then(|pair| y::pair_scalar_value(pair, source));
    if is_list(node, source) || is_namespaceless(api_version.as_deref(), &kind) {
        return;
    }
    let is_omitted = y::is_omitted_by_patch(node, node, &["metadata", "namespace"], ctx);
    if has_namespace(node, source) || is_omitted {
        return;
    }
    let anchor = kind_pair.unwrap_or(node);
    diagnostics.push(Diagnostic::at_node(
        ctx.path,
        &anchor,
        super::META.id,
        "Namespaced resource must set metadata.namespace explicitly.".into(),
        Severity::Error,
    ));
}

/// Whether `kind` of `api_version` takes no namespace.
/// A templated or unreadable apiVersion matches on the kind alone.
fn is_namespaceless(api_version: Option<&str>, kind: &str) -> bool {
    let group = api_version
        .filter(|version| !version.contains("{{"))
        .map(|version| version.split_once('/').map_or("", |(group, _)| group));
    CLUSTER_SCOPED
        .iter()
        .chain(ADD_ON_NAMESPACELESS)
        .any(|&(scoped_group, scoped)| scoped == kind && group.is_none_or(|group| group == scoped_group))
}

/// Whether `mapping` is a document or a list item.
/// Any other nesting embeds an object, or references one.
fn is_applied_as_is(mapping: tree_sitter::Node, source: &[u8]) -> bool {
    y::is_document_top(mapping) || is_list_item(mapping, source)
}

/// Whether `mapping` sits under `items` of a top list.
/// Block and flow styles nest alike.
fn is_list_item(mapping: tree_sitter::Node, source: &[u8]) -> bool {
    let holder = mapping.parent().filter(y::is_wrapper).and_then(|node| node.parent());
    let block_item = holder.filter(|node| node.kind() == "block_sequence_item");
    let sequence = block_item.map_or(holder, |found| found.parent());
    let is_sequence = |node: &tree_sitter::Node| matches!(node.kind(), "block_sequence" | "flow_sequence");
    let wrapper = sequence.filter(is_sequence).and_then(|node| node.parent());
    let is_pair = |node: &tree_sitter::Node| matches!(node.kind(), "block_mapping_pair" | "flow_pair");
    let Some(pair) = wrapper.filter(y::is_wrapper).and_then(|node| node.parent()).filter(is_pair) else {
        return false;
    };
    let Some(list) = pair.parent().filter(|list| y::is_document_top(*list)) else {
        return false;
    };
    let is_items = y::pair_key_text(pair, source).as_deref() == Some("items");
    is_items && is_list(list, source)
}

/// Whether `mapping` lists objects rather than being one.
/// Each item must hold a mapping, in either style.
fn is_list(mapping: tree_sitter::Node, source: &[u8]) -> bool {
    let is_list_kind = y::manifest_kind(mapping, source).is_some_and(|kind| kind.ends_with("List"));
    let objects = y::descend_sequence(mapping, source, &["items"]);
    is_list_kind && objects.is_some_and(holds_mappings_only)
}

/// Whether every item of `sequence` holds a mapping.
fn holds_mappings_only(sequence: tree_sitter::Node) -> bool {
    let mut cursor = sequence.walk();
    let item_count = sequence
        .named_children(&mut cursor)
        .filter(|child| child.kind() != "comment")
        .count();
    y::sequence_item_mappings(sequence).len() == item_count
}

fn has_namespace(manifest: tree_sitter::Node, source: &[u8]) -> bool {
    let Some(metadata) = y::descend_mapping(manifest, source, &["metadata"]) else {
        return false;
    };
    let Some(pair) = y::find_pair(metadata, source, "namespace") else {
        return false;
    };
    y::is_set(pair, source)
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
    
    fn run(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "manifest.yaml")
    }

    #[test]
    fn flags_missing_namespace() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: app\nspec: {}";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn allows_namespace_set() {
        let yaml = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: app\n  namespace: prod\nspec: {}";
        assert!(run(yaml).is_empty());
    }

    /// An admission policy and its binding, as charts ships them.
    const POLICY_AND_BINDING: &str = "\
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicy
metadata:
  name: ci-deploy-pss-raise-only
  labels:
    app.kubernetes.io/name: pss-cd-guard
spec:
  failurePolicy: Fail
  matchConstraints:
    resourceRules:
      - apiGroups: [\"\"]
        apiVersions: [\"v1\"]
        operations: [\"UPDATE\"]
        resources: [\"namespaces\"]
---
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicyBinding
metadata:
  name: ci-deploy-pss-raise-only
spec:
  policyName: ci-deploy-pss-raise-only
  validationActions: [\"Deny\"]
";

    /// A manifest of `kind` in `api_version`, without a namespace.
    fn bare(api_version: &str, kind: &str) -> String {
        format!("apiVersion: {api_version}\nkind: {kind}\nmetadata:\n  name: n\n")
    }

    /// Bare manifests of each `(apiVersion, kind)` raise nothing.
    fn assert_exempt(kinds: &[(&str, &str)]) {
        for &(api_version, kind) in kinds {
            assert!(run(&bare(api_version, kind)).is_empty(), "{kind}");
        }
    }

    #[test]
    fn ignores_the_admission_kinds() {
        assert!(run(POLICY_AND_BINDING).is_empty());
        assert_exempt(&[
            ("admissionregistration.k8s.io/v1beta1", "ValidatingAdmissionPolicy"),
            ("admissionregistration.k8s.io/v1beta1", "ValidatingAdmissionPolicyBinding"),
            ("admissionregistration.k8s.io/v1", "MutatingAdmissionPolicy"),
            ("admissionregistration.k8s.io/v1beta1", "MutatingAdmissionPolicyBinding"),
            ("admissionregistration.k8s.io/v1", "ValidatingWebhookConfiguration"),
            ("admissionregistration.k8s.io/v1", "MutatingWebhookConfiguration"),
        ]);
    }

    #[test]
    fn ignores_the_rbac_and_core_kinds() {
        assert_exempt(&[
            ("rbac.authorization.k8s.io/v1", "ClusterRole"),
            ("rbac.authorization.k8s.io/v1", "ClusterRoleBinding"),
            ("v1", "Namespace"),
            ("v1", "PersistentVolume"),
        ]);
    }

    #[test]
    fn ignores_the_api_extension_kinds() {
        assert_exempt(&[
            ("apiextensions.k8s.io/v1", "CustomResourceDefinition"),
            ("apiregistration.k8s.io/v1", "APIService"),
        ]);
    }

    #[test]
    fn ignores_the_storage_kinds() {
        assert_exempt(&[
            ("storage.k8s.io/v1", "StorageClass"),
            ("storage.k8s.io/v1", "CSIDriver"),
            ("storage.k8s.io/v1", "CSINode"),
            ("snapshot.storage.k8s.io/v1", "VolumeSnapshotClass"),
            ("snapshot.storage.k8s.io/v1", "VolumeSnapshotContent"),
        ]);
    }

    #[test]
    fn ignores_the_scheduling_network_and_node_classes() {
        assert_exempt(&[
            ("scheduling.k8s.io/v1", "PriorityClass"),
            ("networking.k8s.io/v1", "IngressClass"),
            ("gateway.networking.k8s.io/v1", "GatewayClass"),
            ("node.k8s.io/v1", "RuntimeClass"),
        ]);
    }

    #[test]
    fn ignores_the_cluster_kinds_of_policy_add_ons() {
        assert_exempt(&[
            ("cert-manager.io/v1", "ClusterIssuer"),
            ("kyverno.io/v1", "ClusterPolicy"),
            ("kyverno.io/v2", "ClusterCleanupPolicy"),
            ("policies.kyverno.io/v1alpha1", "ValidatingPolicy"),
            ("policies.kyverno.io/v1alpha1", "MutatingPolicy"),
        ]);
    }

    #[test]
    fn ignores_the_cluster_kinds_of_tenancy_and_operations_add_ons() {
        assert_exempt(&[
            ("capsule.clastix.io/v1beta2", "Tenant"),
            ("capsule.clastix.io/v1beta2", "GlobalTenantResource"),
            ("remediation.medik8s.io/v1alpha1", "NodeHealthCheck"),
            ("argoproj.io/v1alpha1", "ClusterAnalysisTemplate"),
        ]);
    }

    #[test]
    fn ignores_the_kustomize_files() {
        assert_exempt(&[
            ("kustomize.config.k8s.io/v1beta1", "Kustomization"),
            ("kustomize.config.k8s.io/v1alpha1", "Component"),
        ]);
    }

    /// A namespaced `TenantResource`: Capsule places its items.
    const TENANT_RESOURCE: &str = "\
apiVersion: capsule.clastix.io/v1beta2
kind: TenantResource
metadata:
  name: netpol
  namespace: tenant-a
spec:
  resources:
    - rawItems:
        - apiVersion: networking.k8s.io/v1
          kind: NetworkPolicy
          metadata:
            name: deny-all
";

    #[test]
    fn ignores_an_object_nested_in_another() {
        assert!(run(TENANT_RESOURCE).is_empty());
    }

    /// An autoscaler naming its target, which is no object.
    const AUTOSCALER: &str = "\
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata:
  name: app
  namespace: prod
spec:
  scaleTargetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: app
";

    #[test]
    fn ignores_a_reference_to_an_object() {
        assert!(run(AUTOSCALER).is_empty());
    }

    /// Two config maps in a list, one without a namespace.
    const CONFIG_MAP_LIST: &str = "\
apiVersion: v1
kind: List
items:
  - apiVersion: v1
    kind: ConfigMap
    metadata:
      name: c
  - apiVersion: v1
    kind: ConfigMap
    metadata:
      name: d
      namespace: prod
";

    // A list is no object; each of its items is.
    #[test]
    fn flags_the_items_of_a_list_only() {
        assert_eq!(run(CONFIG_MAP_LIST).len(), 1);
    }

    #[test]
    fn ignores_the_cluster_scoped_kinds_of_every_group() {
        for (api_version, kind) in [
            ("v1", "ComponentStatus"),
            ("networking.k8s.io/v1", "IPAddress"),
            ("networking.k8s.io/v1beta1", "ServiceCIDR"),
            ("flowcontrol.apiserver.k8s.io/v1", "FlowSchema"),
            ("flowcontrol.apiserver.k8s.io/v1", "PriorityLevelConfiguration"),
            ("resource.k8s.io/v1", "DeviceClass"),
            ("resource.k8s.io/v1", "ResourceSlice"),
            ("storagemigration.k8s.io/v1beta1", "StorageVersionMigration"),
            ("storage.k8s.io/v1", "CSIDriver"),
            ("certificates.k8s.io/v1", "CertificateSigningRequest"),
        ] {
            assert!(run(&bare(api_version, kind)).is_empty(), "{kind}");
        }
    }

    #[test]
    fn still_flags_namespaced_kinds() {
        for (api_version, kind) in [
            ("rbac.authorization.k8s.io/v1", "Role"),
            ("rbac.authorization.k8s.io/v1", "RoleBinding"),
            ("v1", "ConfigMap"),
            ("resource.k8s.io/v1", "ResourceClaim"),
            ("postgresql.cnpg.io/v1", "Cluster"),
            ("capsule.clastix.io/v1beta2", "TenantResource"),
        ] {
            assert_eq!(run(&bare(api_version, kind)).len(), 1, "{kind}");
        }
    }

    #[test]
    fn flags_a_custom_kind_named_like_a_cluster_scoped_one() {
        let yaml = bare("ipam.cluster.x-k8s.io/v1beta1", "IPAddress");
        assert_eq!(run(&yaml).len(), 1);
    }

    #[test]
    fn a_templated_api_version_matches_on_the_kind_alone() {
        let yaml = bare("\"{{ .Values.rbacApiVersion }}\"", "ClusterRole");
        assert!(run(&yaml).is_empty());
    }

    #[test]
    fn flags_a_manifest_written_in_flow_style() {
        let yaml = "{apiVersion: v1, kind: ConfigMap, metadata: {name: c}, data: {a: b}}\n";
        assert_eq!(run(yaml).len(), 1);
    }

    #[test]
    fn flags_a_manifest_written_in_json() {
        let json = "{\"apiVersion\":\"v1\",\"kind\":\"ConfigMap\",\"metadata\":{\"name\":\"c\"},\"data\":{\"a\":\"b\"}}\n";
        let found = crate::rules::test_helpers::run_rule_by_id(super::super::META.id, json, "m.json");
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn judges_a_list_whose_items_are_not_block_mappings() {
        let yaml = "apiVersion: v1\nkind: List\nitems: [{apiVersion: v1, kind: ConfigMap, metadata: {name: c}, data: {a: b}}]\n";
        assert!(!run(yaml).is_empty());
    }

    #[test]
    fn flags_an_unreadable_kind() {
        for kind in ["*k", "!!binary Q29uZmlnTWFw", "!e!str ConfigMap"] {
            let yaml = format!("metadata:\n  name: &k ConfigMap\napiVersion: v1\nkind: {kind}\n");
            let found: Vec<String> = run(&yaml).into_iter().map(|diag| diag.message).collect();
            assert_eq!(found, ["kind is unreadable; write it as a plain string."], "{kind}");
        }
    }
}
