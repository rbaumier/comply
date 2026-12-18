//! oxc implementation.
//!
//! For each call whose callee text is `z.string` / `z.number`
//! / `z.array`, walk the surrounding member-call chain to see if it ends in
//! `.max(...)`. If not, and the file is a server request-input boundary and is
//! not a test file and the enclosing top-level declaration is not a non-input
//! schema (response/output shapes like `*Response*Schema` / `*Select*Schema`,
//! or config/env shapes like `*Config*Schema` / `*Env*Schema` parsed from
//! `process.env`), and the field is not under a known output-contract key
//! (`response:`, `output:`, `returns:`, `result:`) — either lexically inline or
//! via a schema const whose only within-file usage is under such a key — emit a
//! diagnostic.
//!
//! Output-usage provenance: a file-level pre-pass ([`collect_output_only_consts`])
//! classifies every top-level schema const by where it is referenced. A const
//! referenced under an output-contract position (directly, or transitively
//! through another output-only const's definition) and never under a
//! request-input position (`body:`, `query:`, `params:`, …) is a server-emitted
//! output schema; its `z.string()` / `z.number()` / `z.array()` fields are not
//! request inputs and are skipped. A const referenced under both an input and an
//! output position is still treated as input and flagged.
//!
//! "Server request-input boundary" is gated by [`looks_like_api_path`], which
//! matches exact path components (`api`, `routes`, `controllers`, …) or
//! endpoint-handler filename stems (`route.ts`, `users.controller.ts`) — not a
//! mere `api`/`route` substring, so a feature folder like `apis/` or a file
//! like `delete-api.tsx` is not treated as an endpoint. Two file shapes are
//! skipped because their Zod schemas validate something other than a server
//! request body: a `"use client"` React component (in-browser form validation,
//! see [`is_client_component`]) and a TanStack Router page-route file using
//! `createFileRoute(...)` (parses the URL query, not a request body).

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::{
    descendants, is_loop_head_declarator, plain_identifier_name, plain_object_property,
    span_contains,
};
use crate::rules::backend::{AstKind, CheckCtx, OxcCheck};
use oxc_ast::ast::{BindingPattern, ObjectProperty};
use oxc_semantic::{AstNode, AstNodes, NodeId, Semantic};
use oxc_span::{GetSpan, Span};
use std::collections::{HashMap, HashSet};

/// Exact path-component names (directories, case-insensitive) that mark a
/// server endpoint location: Next.js `app/api/`, an Express/`src/routes/` tree,
/// NestJS `controllers/`, etc. Matched as whole path segments so `apis/` and a
/// feature folder merely containing `api` as a substring do not qualify.
const ENDPOINT_DIR_SEGMENTS: &[&str] = &[
    "api",
    "routes",
    "route",
    "handlers",
    "handler",
    "controllers",
    "controller",
    "endpoints",
    "endpoint",
];

/// Exact filename stems that mark a file as an endpoint handler: Next.js App
/// Router `route.ts`, and the bare `handler`/`controller`/`endpoint` stems.
const ENDPOINT_STEMS: &[&str] = &["route", "handler", "controller", "endpoint"];

/// Trailing stem segments that mark an endpoint handler file: NestJS
/// `users.controller.ts`, `auth.handler.ts`, `health.endpoint.ts`.
const ENDPOINT_STEM_SUFFIXES: &[&str] = &[".controller", ".handler", ".endpoint"];

/// True when `path` is a server HTTP request-input boundary: it has an exact
/// path component naming an endpoint directory ([`ENDPOINT_DIR_SEGMENTS`]), or
/// its filename stem marks an endpoint handler file (an exact endpoint stem, or
/// one ending in `.controller`/`.handler`/`.endpoint`). Segment/stem matching
/// (not substring) keeps `apis/`, `delete-api.tsx`, and feature folders that
/// merely contain `api`/`route` as a substring out of scope.
fn looks_like_api_path(path: &std::path::Path) -> bool {
    let has_endpoint_segment = path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|seg| ENDPOINT_DIR_SEGMENTS.iter().any(|d| seg.eq_ignore_ascii_case(d)))
    });
    if has_endpoint_segment {
        return true;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let stem = stem.to_ascii_lowercase();
    ENDPOINT_STEMS.iter().any(|s| stem == *s)
        || ENDPOINT_STEM_SUFFIXES.iter().any(|s| stem.ends_with(s))
}

/// True when `source` opens with a `"use client"` / `'use client'` directive
/// (with or without a trailing `;`) as one of its first non-empty lines. Such a
/// file is a client React component; its Zod schemas are in-browser form
/// validation, not a server request-input boundary.
fn is_client_component(source: &str) -> bool {
    source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .any(|line| {
            let line = line.strip_suffix(';').unwrap_or(line).trim_end();
            line == "\"use client\"" || line == "'use client'"
        })
}

const TEST_MARKERS: &[&str] = &[
    ".test.",
    ".spec.",
    "__tests__",
    "_test.",
    ".e2e.",
    ".e2e-spec.",
];

fn is_test_file(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    if TEST_MARKERS.iter().any(|m| s.contains(m)) {
        return true;
    }
    path.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        name.eq_ignore_ascii_case("tests") || name.eq_ignore_ascii_case("e2e")
    })
}

/// Substrings that mark a schema as something other than an HTTP request input:
/// response/output shapes (server-emitted) or config/env shapes (parsed from
/// `process.env` / static files, not from untrusted clients).
const NON_INPUT_NAME_MARKERS: &[&str] = &[
    "Response", "Output", "Return", "Detail", "Select", "Config", "EnvSchema",
];

/// Known keys that mark a schema as the server's output contract rather than a
/// request input. Fields under any of these keys must not be capped — server-emitted
/// response shapes in Elysia route descriptors or custom middleware.
const OUTPUT_CONTRACT_KEYS: &[&str] = &["response", "output", "returns", "result"];

/// Descriptor-level property keys whose value validates untrusted client input
/// (Fastify/Elysia request-schema slots). A schema const referenced under any
/// of these is a request input, never an output-only shape — even if it is also
/// referenced under an output-contract key.
const INPUT_CONTRACT_KEYS: &[&str] =
    &["body", "query", "querystring", "params", "headers", "cookie"];

/// True when the object holding `prop_id` is itself a direct argument of a
/// Zod schema call (`z.*`). Distinguishes route-descriptor keys from
/// same-named schema fields (e.g. `body: z.object({ result: z.string() })`).
fn property_inside_schema_call(nodes: &AstNodes, prop_id: NodeId, source: &str) -> bool {
    let object_id = nodes.parent_id(prop_id);
    let AstKind::ObjectExpression(object) = nodes.kind(object_id) else {
        return false;
    };
    let AstKind::CallExpression(call) = nodes.parent_kind(object_id) else {
        return false;
    };
    call.arguments.iter().any(|arg| arg.span() == object.span)
        && call.callee.span().source_text(source).starts_with("z.")
}

/// True when `node` sits inside the value of a known output-contract property
/// (`response:`, `output:`, `returns:`, `result:`) at route-descriptor level.
/// Server-emitted shapes in Elysia route descriptors or custom middleware.
/// Capping truncates legitimate large payloads (e.g. CSV exports).
fn enclosed_in_response_field(node: &AstNode, nodes: &AstNodes, source: &str) -> bool {
    let span = node.kind().span();
    nodes.ancestors(node.id()).any(|ancestor| {
        plain_object_property(ancestor.kind()).is_some_and(|prop| {
            span_contains(prop.value.span(), span)
                && OUTPUT_CONTRACT_KEYS.contains(&unquote(prop.key.span().source_text(source)))
                && !property_inside_schema_call(nodes, ancestor.id(), source)
        })
    })
}

/// True when an enclosing `const`/`let`/`var` declarator (at any depth) binds
/// a pattern whose text contains one of `NON_INPUT_NAME_MARKERS`. Used to skip
/// response/config-schema declarations.
fn enclosed_in_non_input_schema(node: &AstNode, nodes: &AstNodes, source: &str) -> bool {
    nodes.ancestors(node.id()).any(|ancestor| {
        matches!(
            ancestor.kind(),
            AstKind::VariableDeclarator(decl)
                if !is_loop_head_declarator(nodes, ancestor.id())
                    && NON_INPUT_NAME_MARKERS
                        .iter()
                        .any(|m| decl.id.span().source_text(source).contains(m))
        )
    })
}

/// Walk up the member-call chain rooted at the call `node` and return true if
/// any member access along the way is `.max`.
///
/// Chain shape: `z.string().max(100)` is
/// `CallExpression(StaticMemberExpression(CallExpression(...), max))`. The walk
/// stops at anything else: a computed member, a `ChainExpression`, a
/// non-null assertion or parentheses.
fn chain_has_max(node: &AstNode, nodes: &AstNodes, source: &str) -> bool {
    let mut current = node;
    loop {
        let parent = nodes.parent_node(current.id());
        let current_span = current.kind().span();
        match parent.kind() {
            AstKind::StaticMemberExpression(member) if member.object.span() == current_span => {
                if member.property.span.source_text(source) == "max" {
                    return true;
                }
            }
            AstKind::PrivateFieldExpression(member) if member.object.span() == current_span => {}
            AstKind::CallExpression(call) if call.callee.span() == current_span => {}
            _ => return false,
        }
        current = parent;
    }
}

/// Strip surrounding quote characters from an object-property key's text.
fn unquote(key: &str) -> &str {
    key.trim_matches(|c| matches!(c, '"' | '\'' | '`'))
}

/// True when the declarator `decl_id` sits at module top level: its
/// declaration statement's parent is the program, optionally through a single
/// `export`. Ambient (`declare const`) and nested/local declarators are not
/// tracked so a function-local variable can't shadow a top-level schema
/// const's name.
fn is_top_level_declarator(nodes: &AstNodes, decl_id: NodeId) -> bool {
    let declaration_id = nodes.parent_id(decl_id);
    let AstKind::VariableDeclaration(declaration) = nodes.kind(declaration_id) else {
        return false;
    };
    if declaration.declare {
        return false;
    }
    let statement_id = nodes.parent_id(declaration_id);
    match nodes.kind(statement_id) {
        AstKind::Program(_) => true,
        AstKind::ExportNamedDeclaration(_) => {
            matches!(nodes.parent_kind(statement_id), AstKind::Program(_))
        }
        _ => false,
    }
}

/// A top-level schema const's definition: the declarator holding it and the
/// span of its initializer.
#[derive(Clone, Copy)]
struct ConstDef {
    declarator: NodeId,
    init: Span,
}

/// Collect, into `out`, the name of every top-level schema const (a key of
/// `const_defs`) referenced inside `within`, a span under the node `root`.
/// Member chains (`X.array()`, `X.extend({...})`, `X.pick(...)`) and wrappers
/// (`z.object({...})`, `z.union([...])`) need no special handling: the
/// referenced identifier is a descendant regardless of the surrounding chain.
fn collect_const_refs<'a>(
    nodes: &AstNodes<'a>,
    root: NodeId,
    within: Span,
    const_defs: &HashMap<&'a str, ConstDef>,
    out: &mut HashSet<&'a str>,
) {
    for node in descendants(nodes, root) {
        if !span_contains(within, node.kind().span()) {
            continue;
        }
        if let Some(name) = plain_identifier_name(node, nodes)
            && const_defs.contains_key(name)
        {
            out.insert(name);
        }
    }
}

/// Transitive closure of `seed` over `const_defs`: every const reachable from a
/// seed const by following references in its definition. The `result` set acts
/// as the visited-set so reference cycles (e.g. `z.lazy` recursive schemas)
/// terminate.
fn reachable_consts<'a>(
    seed: &HashSet<&'a str>,
    const_defs: &HashMap<&'a str, ConstDef>,
    nodes: &AstNodes<'a>,
) -> HashSet<&'a str> {
    let mut result: HashSet<&'a str> = HashSet::new();
    let mut stack: Vec<&'a str> = seed.iter().copied().collect();
    while let Some(name) = stack.pop() {
        if !result.insert(name) {
            continue;
        }
        if let Some(def) = const_defs.get(name) {
            let mut refs: HashSet<&'a str> = HashSet::new();
            collect_const_refs(nodes, def.declarator, def.init, const_defs, &mut refs);
            for r in refs {
                if !result.contains(r) {
                    stack.push(r);
                }
            }
        }
    }
    result
}

/// File-level pre-pass: the set of top-level schema-const names that are
/// output-only — referenced under an output-contract position (directly or
/// transitively) and never under a request-input position. Their fields are
/// server-emitted, not client inputs, so must not be flagged.
fn collect_output_only_consts<'a>(semantic: &Semantic<'a>, source: &str) -> HashSet<&'a str> {
    let nodes = semantic.nodes();

    // Every top-level schema const → its initializer. A later declaration of
    // the same name replaces an earlier one.
    let mut const_defs: HashMap<&'a str, ConstDef> = HashMap::new();
    let mut properties: Vec<(NodeId, &'a ObjectProperty<'a>)> = Vec::new();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::VariableDeclarator(decl) => {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&decl.id, &decl.init)
                    && is_top_level_declarator(nodes, node.id())
                {
                    let def = ConstDef { declarator: node.id(), init: init.span() };
                    const_defs.insert(id.name.as_str(), def);
                }
            }
            kind => {
                if let Some(prop) = plain_object_property(kind) {
                    properties.push((node.id(), prop));
                }
            }
        }
    }
    if const_defs.is_empty() {
        return HashSet::new();
    }

    // Consts referenced directly under output- vs input-contract keys.
    let mut direct_out: HashSet<&str> = HashSet::new();
    let mut direct_in: HashSet<&str> = HashSet::new();
    for (prop_id, prop) in properties {
        let key = unquote(prop.key.span().source_text(source));
        let target = if OUTPUT_CONTRACT_KEYS.contains(&key) {
            &mut direct_out
        } else if INPUT_CONTRACT_KEYS.contains(&key) {
            &mut direct_in
        } else {
            continue;
        };
        // Only a route-descriptor-level key counts, not a same-named schema
        // field (`z.object({ body: ... })`).
        if property_inside_schema_call(nodes, prop_id, source) {
            continue;
        }
        collect_const_refs(nodes, prop_id, prop.value.span(), &const_defs, target);
    }

    // Reachable-from-output MINUS reachable-from-input: a const used as input
    // anywhere (directly or via an input const's definition) stays flagged.
    let out_reach = reachable_consts(&direct_out, &const_defs, nodes);
    let in_reach = reachable_consts(&direct_in, &const_defs, nodes);
    out_reach.difference(&in_reach).copied().collect()
}

/// True when the nearest enclosing top-level declarator binds an output-only
/// schema const. Non-top-level declarators are walked past so a
/// function-local variable can't shadow a top-level output-only const's name —
/// mirroring [`collect_output_only_consts`], which only tracks top-level consts.
fn enclosed_in_output_only_const(
    node: &AstNode,
    nodes: &AstNodes,
    source: &str,
    output_only: &HashSet<&str>,
) -> bool {
    nodes.ancestors(node.id()).any(|ancestor| {
        matches!(
            ancestor.kind(),
            AstKind::VariableDeclarator(decl)
                if is_top_level_declarator(nodes, ancestor.id())
                    && output_only.contains(decl.id.span().source_text(source))
        )
    })
}

pub struct Check;

impl OxcCheck for Check {
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["z.string", "z.number", "z.array"])
    }

    fn run_on_semantic<'a>(&self, semantic: &'a Semantic<'a>, ctx: &CheckCtx) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        if !looks_like_api_path(ctx.path) || is_test_file(ctx.path) {
            return diagnostics;
        }
        // A `"use client"` file validates a browser form, not a server request body.
        if is_client_component(ctx.source) {
            return diagnostics;
        }
        // A TanStack Router page route parses the URL query, not a request body.
        if ctx.source.contains("createFileRoute") {
            return diagnostics;
        }

        let nodes = semantic.nodes();
        let output_only = collect_output_only_consts(semantic, ctx.source);
        for node in nodes.iter() {
            let AstKind::CallExpression(call) = node.kind() else {
                continue;
            };
            let kind = call.callee.span().source_text(ctx.source);
            if !matches!(kind, "z.string" | "z.number" | "z.array")
                || chain_has_max(node, nodes, ctx.source)
                || enclosed_in_non_input_schema(node, nodes, ctx.source)
                || enclosed_in_response_field(node, nodes, ctx.source)
                || enclosed_in_output_only_const(node, nodes, ctx.source, &output_only)
            {
                continue;
            }
            diagnostics.push(Diagnostic {
                span: Some((call.span.start as usize, call.span.size() as usize)),
                ..Diagnostic::error_at_byte_column(
                    std::sync::Arc::clone(&ctx.path_arc),
                    ctx.source,
                    call.span.start,
                    super::META.id,
                    format!(
                        "`{kind}` has no `.max(N)` — unbounded API input is a \
                         resource-exhaustion vector."
                    ),
                )
            });
        }
        diagnostics
    }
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
        crate::rules::test_helpers::run_oxc_check(self, src, path, project, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_at(s: &str, path: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, s, path)
    }

    #[test]
    fn flags_unbounded_string() {
        let src = "const Body = z.object({ name: z.string() });";
        assert_eq!(run_at(src, "src/routes/x.ts").len(), 1);
    }

    #[test]
    fn ignores_a_tagged_template() {
        let src = "const Body = z.object({ name: z.string`x` });";
        assert!(run_at(src, "src/routes/x.ts").is_empty());
    }

    #[test]
    fn reports_the_call_span_and_its_byte_column() {
        let src = "const Body = z.object({ é: z.string() });";
        let diags = run_at(src, "src/routes/x.ts");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!((diags[0].line, diags[0].column), (1, 29));
        assert_eq!(diags[0].span, Some((28, 10)));
    }

    #[test]
    fn walks_optional_member_chains_but_not_parentheses_or_assertions() {
        let path = "src/routes/x.ts";
        assert!(run_at("const B = z.object({ a: z.string()?.min(1).max(9) });", path).is_empty());
        assert_eq!(run_at("const B = z.object({ a: (z.string()).max(9) });", path).len(), 1);
        assert_eq!(run_at("const B = z.object({ a: z.string()!.max(9) });", path).len(), 1);
        assert_eq!(run_at("const B = z.object({ a: z.string()['max'](9) });", path).len(), 1);
    }

    #[test]
    fn ignores_computed_and_shorthand_output_keys() {
        let path = "src/routes/x.ts";
        let computed = "app.get('/x', h, { ['response']: z.string() });";
        assert_eq!(run_at(computed, path).len(), 1);
        let src = "const response = z.string();\napp.get('/x', h, { response });";
        assert_eq!(run_at(src, path).len(), 1);
    }

    #[test]
    fn tracks_only_non_ambient_top_level_consts() {
        let path = "src/routes/x.ts";
        // `declare const` is ambient, so it is not an output-only schema const.
        let ambient = "declare const Out = z.object({ a: z.string() });\n\
                       app.get('/x', h, { response: Out });";
        assert_eq!(run_at(ambient, path).len(), 1);
        let exported = "export const Out = z.object({ a: z.string() });\n\
                        app.get('/x', h, { response: Out });";
        assert!(run_at(exported, path).is_empty());
        let local = "function f() { const Out = z.object({ a: z.string() }); }\n\
                     app.get('/x', h, { response: Out });";
        assert_eq!(run_at(local, path).len(), 1);
    }

    #[test]
    fn a_shorthand_reference_does_not_mark_a_const_output_only() {
        let src = "const Out = z.object({ a: z.string() });\n\
                   app.get('/x', h, { response: { Out } });";
        assert_eq!(run_at(src, "src/routes/x.ts").len(), 1);
    }

    #[test]
    fn flags_unbounded_array() {
        let src = "const Body = z.object({ tags: z.array(z.string().max(20)) });";
        assert_eq!(run_at(src, "src/api/y.ts").len(), 1);
    }

    #[test]
    fn allows_string_with_max() {
        let src = "const Body = z.object({ name: z.string().max(100) });";
        assert!(run_at(src, "src/routes/x.ts").is_empty());
    }

    #[test]
    fn allows_chain_min_then_max() {
        let src = "const Body = z.object({ n: z.number().min(0).max(99) });";
        assert!(run_at(src, "src/routes/x.ts").is_empty());
    }

    #[test]
    fn ignores_non_api_files() {
        let src = "const X = z.object({ name: z.string() });";
        assert!(run_at(src, "src/lib/util.ts").is_empty());
    }

    #[test]
    fn ignores_response_schema_by_name() {
        // Regression for #80 — response/select schemas are server-emitted,
        // not user inputs, and don't need `.max()`.
        let src = "export const OrganizationDetailSchema = z.object({\n  teams: z.array(TeamSelectSchema),\n  members: z.array(OrganizationMemberSchema),\n});";
        assert!(run_at(src, "src/api/orgs.ts").is_empty());
    }

    #[test]
    fn still_flags_input_schema_alongside_response() {
        let src = "export const CreateOrgInputSchema = z.object({ name: z.string() });\nexport const OrgResponseSchema = z.object({ teams: z.array(Team) });";
        let diags = run_at(src, "src/api/orgs.ts");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("z.string"));
    }

    #[test]
    fn ignores_z_string_inside_string_literal() {
        // Regression for #106 — `z.string()` appearing as text content of a
        // template/string literal (test fixture data) must not be flagged.
        let src = r#"test.each([
  [`.body(z.object({ id: z.string() }))`, true],
])('flags inline wire schema: %s', (line, expected) => {
  expect(lineHasInlineWireSchema(line)).toBe(expected);
});"#;
        // Even outside a test file the AST should treat the template literal
        // as a single string node; no `call_expression` for `z.string()` exists
        // inside it.
        assert!(run_at(src, "src/api/inline.ts").is_empty());
    }

    #[test]
    fn ignores_env_config_schema() {
        // Regression for #187 — schemas whose name marks them as config/env
        // are parsed against `process.env`, not HTTP request bodies. They
        // are not a resource-exhaustion vector.
        let src = "export const observabilityConfigSchema = z.object({\n  otelServiceName: z.string().trim().min(1).default(\"amadeo\"),\n});";
        assert!(run_at(src, "src/api/observability/config.ts").is_empty());
    }

    #[test]
    fn ignores_env_schema_by_name() {
        let src = "export const AppEnvSchema = z.object({ apiUrl: z.string() });";
        assert!(run_at(src, "src/api/env.ts").is_empty());
    }

    #[test]
    fn flags_envelope_schema_in_api_path() {
        // Regression: `WebhookEnvelopeSchema` contains "Env" but must not be
        // exempted — only "EnvSchema" is the non-input marker.
        let src = "export const WebhookEnvelopeSchema = z.object({ id: z.string() });";
        assert_eq!(run_at(src, "src/api/webhooks.ts").len(), 1);
    }

    #[test]
    fn ignores_response_field_on_route_descriptor() {
        // Regression for #285 — `response:` is the server's output contract, not
        // a request input. Capping it would truncate legitimate large payloads.
        let src = "app.get('/extract', handler, {\n  query: ExtractQuerySchema,\n  response: z.string(),\n  detail: { tags: ['x'] },\n});";
        assert!(run_at(src, "src/api/features/laboratories/extract.ts").is_empty());
    }

    #[test]
    fn still_flags_query_field_on_route_descriptor() {
        let src = "app.get('/extract', handler, {\n  query: z.object({ q: z.string() }),\n  response: z.string(),\n});";
        let diags = run_at(src, "src/api/features/laboratories/extract.ts");
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn ignores_test_files() {
        // Regression for #106 — `z.string()` inside *.test.ts is fixture data.
        let src = "const Body = z.object({ name: z.string() });";
        assert!(run_at(src, "src/api/features/no-inline-wire-schemas.test.ts").is_empty());
        assert!(run_at(src, "src/api/foo.spec.ts").is_empty());
        assert!(run_at(src, "src/api/__tests__/foo.ts").is_empty());
    }

    #[test]
    fn ignores_response_field_with_async_handler() {
        // Regression for #383 — amadeo CSV routes use async handlers.
        let src = "new Elysia().get(\n  '/extract',\n  async ({ query, set }) => handler(),\n  {\n    query: FiltersSchema,\n    response: z.string(),\n    detail: { tags: ['x'] },\n  },\n);";
        assert!(run_at(src, "src/api/features/products/extract-products-csv.ts").is_empty());
    }

    #[test]
    fn ignores_output_field_on_route_descriptor() {
        // Regression for #383 — `output:` is another naming convention for the
        // server's response contract used in some Elysia middleware variants.
        let src = "app.get('/items', handler, {\n  body: ItemBodySchema,\n  output: z.string(),\n});";
        assert!(run_at(src, "src/api/features/items.ts").is_empty());
    }

    #[test]
    fn ignores_returns_field_on_route_descriptor() {
        // Regression for #383 — `returns:` mirrors `response:` semantics.
        let src = "app.post('/send', handler, {\n  body: SendBodySchema,\n  returns: z.string(),\n});";
        assert!(run_at(src, "src/api/features/send.ts").is_empty());
    }

    #[test]
    fn ignores_result_field_on_route_descriptor() {
        // Regression for #383 — `result:` is used in some custom middleware stacks.
        let src = "app.get('/fetch', handler, {\n  query: FetchQuerySchema,\n  result: z.string(),\n});";
        assert!(run_at(src, "src/api/features/fetch.ts").is_empty());
    }

    #[test]
    fn still_flags_body_field_on_route_descriptor() {
        // Ensure that only known output-contract keys are exempted; request body
        // fields must still be flagged.
        let src = "app.post('/create', handler, {\n  body: z.object({ name: z.string() }),\n  response: z.string(),\n});";
        let diags = run_at(src, "src/api/features/create.ts");
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn still_flags_body_field_named_result() {
        // Regression for #383 — a request body field named `result` (or `output`,
        // `returns`) must still be flagged. Only top-level route-descriptor
        // output-contract keys are exempt, not schema fields with coincident names.
        let src = "app.post('/create', handler, {\n  body: z.object({ result: z.string() }),\n  response: z.string(),\n});";
        let diags = run_at(src, "src/api/features/create.ts");
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn ignores_tanstack_page_route() {
        // Regression for #3709 — a TanStack Router page route's `validateSearch`
        // schema parses the URL query, not a request body. The `routes/` segment
        // still gates the path, so `createFileRoute` is the distinguishing signal.
        let src = "import { createFileRoute } from \"@tanstack/react-router\";\nconst searchSchema = z.object({ session: z.string().optional() });\nexport const Route = createFileRoute(\"/\")({ validateSearch: searchSchema });";
        assert!(run_at(src, "apps/portal/src/routes/index.tsx").is_empty());
    }

    #[test]
    fn ignores_use_client_in_apis_path() {
        // Regression for #3709 — a `"use client"` form schema under an `apis/`
        // feature folder is in-browser validation. Both the use-client directive
        // and the (now exact-segment) path gate keep it out of scope.
        let src = "\"use client\";\nconst formSchema = z.object({ name: z.string() });";
        assert!(
            run_at(
                src,
                "apps/dashboard/app/(app)/[workspaceSlug]/apis/[apiId]/settings/components/delete-api.tsx"
            )
            .is_empty()
        );
    }

    #[test]
    fn ignores_apis_resource_dir_without_use_client() {
        // Regression for #3709 — path tightening alone: an `apis/` resource dir is
        // not an exact `api` segment and the stem `x` is not an endpoint handler,
        // so a plain schema there is not a server input boundary.
        let src = "const formSchema = z.object({ name: z.string() });";
        assert!(run_at(src, "apps/dashboard/src/apis/x.tsx").is_empty());
    }

    #[test]
    fn ignores_use_client_in_api_path() {
        // Regression for #3709 — a `"use client"` file inside a genuine `api/`
        // segment is still a client component, so its schemas are skipped.
        let src = "\"use client\";\nconst s = z.object({ x: z.string() });";
        assert!(run_at(src, "src/api/foo.tsx").is_empty());
    }

    #[test]
    fn flags_nextjs_route_handler() {
        // The Next.js App Router `route.ts` stem plus the `api` segment marks a
        // real server endpoint; an unbounded request-body field is still flagged.
        let src = "const Body = z.object({ name: z.string() });";
        assert_eq!(run_at(src, "app/api/users/route.ts").len(), 1);
    }

    #[test]
    fn ignores_response_schema_const_referenced_under_response() {
        // Regression for #7771 — an extracted schema const referenced only under
        // a `response:` position is a server-emitted output shape, not a request
        // input, even though its name carries no non-input marker.
        let src = "const sanitizedExternalSchema = KmsKeysSchema.extend({\n  credentialsHash: z.string(),\n});\napp.get('/x', handler, {\n  schema: { response: { 200: sanitizedExternalSchema } },\n});";
        assert!(run_at(src, "src/routes/external-kms.ts").is_empty());
    }

    #[test]
    fn ignores_transitively_referenced_response_schema_const() {
        // Regression for #7771 — a schema const reached only transitively from a
        // response position (via another const's `.array()`) is still output-only.
        let src = "const Dim = z.object({ label: z.string() });\nconst Plan = z.object({ dims: Dim.array() });\napp.get('/x', handler, {\n  schema: { response: { 200: z.object({ products: Plan.array() }) } },\n});";
        assert!(run_at(src, "src/routes/license.ts").is_empty());
    }

    #[test]
    fn still_flags_input_schema_const_referenced_under_body() {
        // Regression for #7771 precision — a const referenced under `body:` is a
        // request input and must still be flagged even alongside response schemas.
        let src = "const CreateBody = z.object({ name: z.string() });\napp.post('/x', handler, {\n  schema: { body: CreateBody, response: { 200: z.object({ ok: z.boolean() }) } },\n});";
        let diags = run_at(src, "src/routes/create.ts");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("z.string"));
    }

    #[test]
    fn still_flags_schema_const_used_as_both_input_and_response() {
        // Regression for #7771 precision — a schema shared between request body
        // and response is genuine input somewhere, so it must still be flagged.
        let src = "const Shared = z.object({ name: z.string() });\napp.post('/x', handler, {\n  schema: { body: Shared, response: { 200: Shared } },\n});";
        let diags = run_at(src, "src/routes/shared.ts");
        assert_eq!(diags.len(), 1, "{diags:?}");
    }
}
