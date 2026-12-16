//! dead-export detection — walk every export in the current file and verify
//! it has at least one linked importer in the index.
//!
//! Skips:
//!   - Test files (`*.test.*`, `*.spec.*`, `tests/`, `__tests__/`) — these
//!     may legitimately export fixtures used only internally.
//!   - Storybook Component Story Format files (`*.stories.*` and files under a
//!     Storybook directory, via `path_segments.in_storybook`) — each named
//!     export is a Story the Storybook runtime discovers by glob and the
//!     `default` export is the meta object. They are consumed at runtime, never
//!     through a static import, so the import graph shows no importer.
//!   - Entry points (`main.*`, `index.*` at the project root) — they are the
//!     consumer, not the consumed, and aren't imported by convention.
//!   - CLI-tool packages (the nearest `package.json` declares a `bin`) — the
//!     package's `src/**` implements one or more published binaries. Sibling
//!     packages consume it by invoking the binary, not by ES-importing its
//!     modules, and the tool's command framework wires up internal modules
//!     dynamically, so their exports have no static importer.
//!   - CLI-tool config files referenced by path from a `package.json` — a file
//!     a build/lint tool loads by path (`rollup -c scripts/rollup/config.mjs`,
//!     `eslintConfig.extends: ["./scripts/eslint/preset.js"]`, a `lint-staged`
//!     `eslint -c …/preset.js` command), never through a module `import`. The
//!     root and every workspace-root manifest are scanned (resolving each token
//!     against its declaring manifest's directory) so a monorepo's shared config,
//!     referenced from a sibling package by a `../../scripts/…` path, is
//!     recognized. Detected via `ProjectCtx::is_config_referenced_entry_file`.
//!   - Star re-exports (`export * from './m'`) — the re-export doesn't carry
//!     a specific name to link against; it's a barrel, not a dead symbol.
//!   - Reusable UI library directories (`components/ui/`, `lib/ui/`) — these
//!     hold drop-in components (shadcn convention) that are installed for
//!     future use; flagging them every time a developer adds one before its
//!     first import is pure noise.
//!   - Generated files (containing a `// @generated` or `/* @generated */`
//!     header in the first ~40 lines) — code generators emit a fixed export
//!     surface that callers may pick from gradually.
//!   - Fixture / test-data directories (`__fixtures__/`, `fixtures/`,
//!     `test-data/`, `testdata/`, …) — these hold factories and fixtures
//!     consumed only from test files, often through tooling-generated path
//!     aliases that the index can't resolve, so their exports look unimported
//!     even though tests use them.
//!   - Co-occurrence conventions (`CO_OCCURRENCE_EXEMPTIONS`) — a fixed set of
//!     named exports consumed by directory/filename convention at runtime,
//!     never through a static import. Each convention fires only when its two
//!     gate names co-occur in the module's export set. They are deliberately
//!     project-agnostic: the export-shape co-occurrence identifies the
//!     convention without needing a detected framework. Two conventions today —
//!     yargs command modules (gated on `command` AND `handler`, alongside
//!     `builder`/`describe`/`description`/`aliases`/`deprecated`), loaded
//!     dynamically by yargs via `commandDir()` / `.command(require(...))`; and
//!     database migration modules (gated on `up` AND `down`, the canonical
//!     signature shared by Kysely, TypeORM, Prisma, Sequelize, Knex,
//!     node-pg-migrate, …), discovered and run by the ORM's migration runner.
//!   - Nextra meta files (`_meta.{tsx,ts,js,jsx}`) — Nextra's file-system
//!     router consumes the per-directory `default` route-metadata export by
//!     filename convention at build time, so it never has a static importer.
//!     The whole file is treated as a framework entry point. The leading
//!     underscore is required: an ordinary `meta.ts` stays subject to the rule.
//!   - `knip.ts`/`knip.js` config files are handled by the shared
//!     `is_config_file` predicate alongside `knip.config.*`.
//!   - Serverless `handler` exports under a `functions/` directory — a file in
//!     the per-function layout AWS Lambda / SST / Cloudflare Workers / Vercel
//!     Edge use exports `handler`, which the cloud runtime invokes through the
//!     deploy config's `handler: "functions/my-fn/index.handler"` string, never
//!     through a static TS import. The exemption is gated on BOTH the
//!     `functions/` directory and the `handler` name, so a lone `handler`
//!     export elsewhere stays subject to the rule.
//!   - TSLint custom-rule `Rule` class exports — a class named `Rule` that
//!     extends `AbstractRule` (or `Rules.AbstractRule` / `Lint.Rules.AbstractRule`)
//!     in a module that imports from `tslint`. TSLint discovers rule files by
//!     directory and instantiates `new Rule()` at run time, never through a static
//!     import, so the `Rule` export is live despite having no importer. Gated on
//!     BOTH the `tslint` import AND the `Rule extends AbstractRule` class shape, so
//!     an ordinary `export class Rule {}`, or a `Rule` extending a local non-tslint
//!     base, stays subject to the rule.
//!   - Node.js ESM customization-hook exports (`resolve`/`load`/`globalPreload`)
//!     in an `.mjs`/`.mts` module declared with the canonical chained-hook
//!     signature — Node loads the module through the `--loader`/`--import` (or
//!     `register(...)`) machinery and invokes those exports by name, never
//!     through a static import. Gated on BOTH the ESM file convention AND the
//!     hook shape (`resolve`/`load`'s last parameter is the `nextResolve`/
//!     `nextLoad` continuation; `globalPreload` rides on a shape-valid sibling),
//!     so an ordinary `export const resolve = …` in a `.ts`/`.js` file, or one
//!     without the chained-hook signature, stays subject to the rule.
//!   - shadcn-style component-registry source files — a file under the
//!     distribution root of a `registry.json` manifest (the
//!     shadcn/shadcn-svelte/shadcn-ui convention, identified by the
//!     `$schema` registry marker and an `items[].files[].path` list). The
//!     registry CLI (`npx shadcn add …`) copies these source files into a
//!     consumer's project; the repo's build step reads them as text, never
//!     importing them as modules, so every export is consumed downstream and the
//!     whole file is exempt. Detected via `ProjectCtx::is_in_distributed_registry_dir`.
//!   - PartyKit server entry points — a file declared as `main` or
//!     `parties.<name>` in `partykit.json`, or (fallback, gated on a
//!     `partykit.json` existing) a `party/`-directory module whose `default`
//!     export is a class implementing/extending the PartyKit server type
//!     (`Party.Server`). The PartyKit runtime loads these server classes by
//!     resolving the entry from `partykit.json`, never through a static import,
//!     so the whole file is exempt. Detected via
//!     `ProjectCtx::is_partykit_entry_file` / `is_partykit_convention_server_file`.
//!   - Auto-imported composables/utils — a file under a `composables/` or
//!     `utils/` directory in a project whose build step auto-imports every export
//!     of these files across the app: a Nuxt project (`nuxt` in the root or
//!     nearest `package.json`), or a plain Vite project using
//!     `unplugin-auto-import` (which scans configured `dirs` such as
//!     `composables/`; its dependency in the root or nearest `package.json`).
//!     Every export is then consumed by the auto-import mechanism, never through a
//!     static import, and the whole file is exempt. The dependency gate keeps such
//!     a directory in a project with neither subject to the rule. (Nuxt server
//!     route `default` exports under
//!     `server/api/**` / `server/routes/**` are handled per-export by the
//!     framework route-magic-export table, gated the same way.)
//!   - Quasar SSR server entry — a `server.{js,ts,mjs,mts}` file directly inside
//!     a `src-ssr/` directory. The Quasar CLI reads its named exports (`create`,
//!     `listen`, `close`, …) by convention to drive the SSR server lifecycle at
//!     runtime, never through a static import, so the whole file is exempt. Gated
//!     on the `quasar` dependency (root or nearest `package.json`).
//!   - Nuxt MCP toolkit server convention files — a module under
//!     `server/mcp/tools/`, `server/mcp/resources/`, or `server/mcp/prompts/`.
//!     The `@nuxtjs/mcp-toolkit` Nuxt module auto-discovers and registers these by
//!     file-system convention (analogous to Nuxt's `server/api/` route
//!     discovery), invoking each file's `export default
//!     defineMcp{Tool,Resource,Prompt}(...)` at runtime, never through a static
//!     import, so the whole file is exempt. Gated on the `@nuxtjs/mcp-toolkit`
//!     dependency (root or nearest `package.json`).
//!   - Framework file-system-routing entry points (`is_framework_route_export`) —
//!     a file matching a well-known routing convention exposes reserved exports
//!     that the framework's router consumes by name, never through a static
//!     import. Recognized conventions: Next.js Pages Router (`pages/**`, incl.
//!     `pages/api/**`), Next.js App Router special files (`page`/`layout`/`route`/
//!     `loading`/`error`/`not-found`/`template`/`default`/`global-error` under an
//!     `app/` directory), the `@next/mdx` provider module (a
//!     `mdx-components.{tsx,jsx,js,mjs}` file's `useMDXComponents` export, which
//!     `@next/mdx` discovers by filename at build time), and the VitePress custom
//!     theme entry (`.vitepress/theme/index.*`'s `default` export, the `Theme`
//!     object VitePress resolves by path). This check is
//!     path-convention-based and does NOT require the framework dependency to be
//!     detected, so it covers monorepo route files whose framework dep is
//!     invisible to nearest-manifest detection. Only the convention's reserved
//!     export names are exempt, so a genuinely-dead helper in a route file still
//!     fires.
//!   - Fuzz harness sources (`is_fuzz_harness_path`: a `fuzz/`, `fuzzing/`,
//!     `fuzz-afl/`, or `fuzz_targets/` segment) — the whole file is exempt. The
//!     fuzzer compiles each file there as its own build root and calls its
//!     exported entry with generated input (jsfuzz/Jazzer.js on
//!     `dist/<name>.fuzz.js`, libFuzzer on a cargo-fuzz target), so having no
//!     importer is what makes it an entry point.
//!
//! False-positive guards:
//!   - A symbol a *barrel* forwards to a consumer the index records no per-name
//!     usage for is live: a published entry barrel's `export { X } from './m'`
//!     (the package's public surface) and a namespace-imported barrel's, since
//!     `import * as ns from './barrel'` reaches `m`'s `X` as `ns.X`. See
//!     `collect_barrel_forwarded_names`.
//!   - A module a published entry barrel republishes wholesale
//!     (`export * from './m'`, chains included) is public surface in full: the
//!     wildcard forwards its entire export list across the same package
//!     boundary. See `ImportIndex::star_reexporters_of`.
//!   - An export the project's `unplugin-auto-import` configuration lists in its
//!     `imports:` map is injected at every use site by the bundler, so it is
//!     deliberately never named by a static import. Read from the configuration
//!     the project declares, so the module's directory does not matter. See
//!     `ProjectCtx::auto_imported_names_for_module`.
//!   - If any file imports the current module via a namespace import
//!     (`import * as ns from './m'`), `symbol_usages` is intentionally not
//!     populated for individual names. In that case every export on the
//!     module is treated as live — we can't tell from the index alone which
//!     specific names `ns.*` accesses touch.
//!   - `export default` is matched against the `"default"` usage key.
//!   - Exported types/interfaces that parameterize the signature of another
//!     exported function in the same file are kept — callers consume them
//!     structurally (by passing an object literal to that function) without
//!     ever importing the type name.
//!   - Exports referenced anywhere else in the same file (schema chains like
//!     `BaseSchema.extend(...)`, `z.infer<typeof BaseSchema>`, composition
//!     into another exported value) are kept. The base name is consumed
//!     in-file; its derived form is what callers import.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::is_custom_element_decorator_name;
use crate::parsing::ts_language_for;
use crate::project::import_index::ExportKind;
use crate::rules::backend::{CheckCtx, TextCheck};
use crate::rules::path_utils::{
    is_config_file, is_framework_specific_entry_point, is_in_framework_entry_dir,
    is_sample_dir_path,
};
use crate::rules::walker::walk_tree;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;

const RULE_ID: &str = "dead-export";

/// Path segments that mark a directory as a reusable UI component library.
/// Matched against the canonicalised path with forward-slash separators.
const UI_LIBRARY_DIRS: &[&str] = &["/components/ui/", "/lib/ui/", "/src/components/ui/"];

fn is_in_ui_library(path: &Path) -> bool {
    let normalised = path.to_string_lossy().replace('\\', "/");
    UI_LIBRARY_DIRS.iter().any(|seg| normalised.contains(seg))
}

const FIXTURE_DIRS: &[&str] = &[
    "__testfixtures__",
    "__fixtures__",
    "fixtures",
    "test-fixtures",
    "test-data",
    "testdata",
];

fn is_in_fixture_dir(path: &Path) -> bool {
    let normalised = path.to_string_lossy().replace('\\', "/");
    FIXTURE_DIRS.iter().any(|seg| normalised.contains(seg))
}

/// True when `path`'s basename is a Nextra meta file (`_meta.tsx`, `_meta.ts`,
/// `_meta.js`, `_meta.jsx`). Nextra's file-system router consumes the
/// per-directory `default` route-metadata export by this filename convention at
/// build time, so the file never appears as an importer in the index. The
/// leading underscore is required so an ordinary `meta.ts` is not exempted.
fn is_nextra_meta_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("_meta.tsx" | "_meta.ts" | "_meta.js" | "_meta.jsx")
    )
}

/// Export name a serverless platform invokes by configuration string rather
/// than a static import (`handler: "functions/my-fn/index.handler"`).
const SERVERLESS_HANDLER_EXPORT: &str = "handler";

/// True when `path` lives under a `functions/` directory — the per-function
/// layout serverless platforms (AWS Lambda, SST, Cloudflare Workers, Vercel
/// Edge) use, where each function gets its own directory and the deploy config
/// references the entry file's `handler` export by path. Segment (not substring)
/// match keeps `src/functionsRegistry/` from qualifying.
fn is_in_serverless_functions_dir(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(c, std::path::Component::Normal(s) if s.to_str() == Some("functions"))
    })
}

/// True when `path` is an explicit-ESM `.mjs`/`.mts` module — the file
/// convention a Node.js customization-hooks module follows (the hooks API is
/// ESM-only). Node loads such a module through the `--loader`/`--import` (or
/// `register(...)`) machinery, so its `resolve`/`load`/`globalPreload` exports
/// have no static importer. Requiring this extension keeps an ordinary
/// `resolve`/`load` export in a `.ts`/`.js` file subject to the rule; it is the
/// first half of the signal, paired with the stronger chained-hook shape gate.
fn is_node_loader_hook_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("mjs" | "mts")
    )
}

/// TS/JS source extensions a file-system-routed framework module can carry.
const ROUTE_MODULE_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];

/// True when `path`'s extension is a TS/JS source extension a framework router
/// can load as a route module.
fn has_route_module_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ROUTE_MODULE_EXTENSIONS.contains(&ext))
}

/// True when `path` has `segment` as one of its directory components (exact
/// segment, not substring), so `pages/` matches `app/pages/index.tsx` but not
/// `src/subpages/x.ts`.
fn has_path_segment(path: &Path, segment: &str) -> bool {
    path.components()
        .any(|c| matches!(c, std::path::Component::Normal(s) if s.to_str() == Some(segment)))
}

/// Next.js App Router special-file stems: each is consumed by the App Router by
/// filename convention under an `app/` directory.
const NEXT_APP_ROUTER_STEMS: &[&str] = &[
    "page",
    "layout",
    "route",
    "loading",
    "error",
    "not-found",
    "template",
    "default",
    "global-error",
];

/// Reserved exports a Next.js App Router special file (`page`/`layout`/`route`/…)
/// exposes for the framework to consume by name: the default component/handler,
/// the segment-config directives, the metadata API, and the HTTP-method handlers
/// of a `route` file. Never reached through a static import.
const NEXT_APP_ROUTER_EXPORTS: &[&str] = &[
    "default",
    "generateStaticParams",
    "generateMetadata",
    "metadata",
    "generateViewport",
    "viewport",
    "revalidate",
    "dynamic",
    "dynamicParams",
    "fetchCache",
    "runtime",
    "preferredRegion",
    "maxDuration",
    "config",
    "GET",
    "POST",
    "PUT",
    "PATCH",
    "DELETE",
    "HEAD",
    "OPTIONS",
];

/// Reserved exports a Next.js Pages Router module (`pages/**`, incl. `pages/api/**`)
/// exposes for the framework: the default page component / API handler and the
/// data-fetching hooks read by name at build/request time.
const NEXT_PAGES_ROUTER_EXPORTS: &[&str] = &[
    "default",
    "getServerSideProps",
    "getStaticProps",
    "getStaticPaths",
    "config",
];

/// True when `export_name` is consumed by a framework for a file matching a
/// well-known file-system convention — a router's route module, or an entry the
/// framework resolves by path — so it has no static importer yet is live.
/// Detection is purely path-convention-based — independent of
/// whether the framework dependency is visible in the nearest `package.json`,
/// which is the gap that surfaced the false positive (a monorepo route file
/// whose `next` dep is declared out of reach of nearest-manifest detection).
/// Matching is anchored on exact path SEGMENTS and filenames, so an ordinary
/// module never qualifies, and only the convention's reserved export names are
/// exempt, so a genuinely-dead helper in a route file still fires.
fn is_framework_route_export(path: &Path, export_name: &str) -> bool {
    if !has_route_module_extension(path) {
        return false;
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

    // Next.js App Router special files under an `app/` directory.
    if has_path_segment(path, "app")
        && NEXT_APP_ROUTER_STEMS.contains(&stem)
        && NEXT_APP_ROUTER_EXPORTS.contains(&export_name)
    {
        return true;
    }

    // Next.js Pages Router (`pages/**`, including `pages/api/**`).
    if has_path_segment(path, "pages") && NEXT_PAGES_ROUTER_EXPORTS.contains(&export_name) {
        return true;
    }

    // Next.js `@next/mdx` provider module: a file named `mdx-components.{tsx,jsx,js,mjs}`
    // must export a named `useMDXComponents`, which @next/mdx discovers by filename
    // at build time — there is never a static import of it.
    if stem == "mdx-components" && export_name == "useMDXComponents" {
        return true;
    }

    // VitePress custom theme entry (`.vitepress/theme/index.{ts,js,…}`): its
    // `default` export is the `Theme` object VitePress resolves by path at build
    // time, the sibling convention to the `.vitepress/config.ts` the config-file
    // exemption already covers. `.vitepress` is a scanned config dot-dir, so the
    // file is indexed and would otherwise look importer-less.
    if stem == "index"
        && export_name == "default"
        && has_path_segment(path, ".vitepress")
        && has_path_segment(path, "theme")
    {
        return true;
    }

    false
}

/// True when `path` is a PartyKit server module recognized by convention rather
/// than by an explicit `partykit.json` entry — a file under a `party/` (or
/// `parties/`) directory whose `default` export is a class implementing or
/// extending the PartyKit server type (`Party.Server` / `Server`). This is the
/// fallback for a project whose `partykit.json` omits or only partially lists
/// its entry files. It is gated on a `partykit.json` existing in the project, so
/// a `party/` directory in an unrelated project stays subject to the rule, and
/// the export-shape scan only runs once both path gates pass.
fn is_partykit_convention_server_file(
    path: &Path,
    project: &crate::project::ProjectCtx,
    source: &str,
    lang: crate::files::Language,
) -> bool {
    if !has_path_segment(path, "party") && !has_path_segment(path, "parties") {
        return false;
    }
    let Some(start_dir) = path.parent() else {
        return false;
    };
    if !project.has_partykit_manifest(start_dir) {
        return false;
    }
    has_partykit_server_default_export(source, lang)
}

/// True when `source` has a `default`-exported class whose heritage names the
/// PartyKit server type — `implements Party.Server` (the canonical form) or
/// `extends Server`/`extends Party.Server`. The PartyKit runtime instantiates
/// this class; no static import names it. Keying on the heritage shape keeps an
/// ordinary `export default class {}` in a `party/` directory subject to the
/// rule.
fn has_partykit_server_default_export(source: &str, lang: crate::files::Language) -> bool {
    let Some(grammar) = ts_language_for(lang) else {
        return false;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return false;
    }
    let Some(tree) = parser.parse(source, None) else {
        return false;
    };
    let bytes = source.as_bytes();
    let mut found = false;
    walk_tree(&tree, |node| {
        if found || node.kind() != "export_statement" {
            return;
        }
        let is_default = node.children(&mut node.walk()).any(|c| c.kind() == "default");
        if !is_default {
            return;
        }
        let Some(class) = node
            .named_children(&mut node.walk())
            .find(|c| c.kind() == "class" || c.kind() == "class_declaration")
        else {
            return;
        };
        if class_heritage_names_partykit_server(class, bytes) {
            found = true;
        }
    });
    found
}

/// True when a `class`/`class_declaration` node's heritage clause references the
/// PartyKit server type — its `class_heritage` text contains `Party.Server` or a
/// bare `Server` after `extends`/`implements`.
fn class_heritage_names_partykit_server(class: tree_sitter::Node, source: &[u8]) -> bool {
    class
        .named_children(&mut class.walk())
        .filter(|c| c.kind() == "class_heritage")
        .filter_map(|h| h.utf8_text(source).ok())
        .any(partykit_heritage_text_names_server)
}

/// True when a class-heritage text names the PartyKit server type — the two
/// canonical PartyKit forms `Party.Server` (namespace import) and a bare `Server`
/// (named import: `import { Server } from "partykit/server"`). Anchored on these
/// shapes so an unrelated `MyServerBase` (substring) or a different namespaced
/// `Foo.Server` (e.g. `http.Server`) does not qualify.
fn partykit_heritage_text_names_server(heritage: &str) -> bool {
    if heritage.contains("Party.Server") {
        return true;
    }
    // A bare `Server` token: a `Server` word not immediately preceded by `.`
    // (which would make it a `Foo.Server` member access of an unrelated type).
    let bytes = heritage.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = heritage[search_from..].find("Server") {
        let start = search_from + rel;
        let end = start + "Server".len();
        let preceded_by_ident_or_dot = start
            .checked_sub(1)
            .is_some_and(|i| bytes[i] == b'.' || is_js_ident_byte(bytes[i]));
        let followed_by_ident = bytes.get(end).is_some_and(|&b| is_js_ident_byte(b));
        if !preceded_by_ident_or_dot && !followed_by_ident {
            return true;
        }
        search_from = end;
    }
    false
}

/// True for bytes that may appear inside a JS/TS identifier — used to reject a
/// `Server` substring inside a longer identifier (`MyServerBase`, `WebSocket`).
fn is_js_ident_byte(b: u8) -> bool {
    b == b'_' || b == b'$' || b.is_ascii_alphanumeric()
}

/// A framework convention whose named exports are discovered dynamically by a
/// runtime/build tool and therefore never have a static importer.
///
/// `gate` is the pair of names that must BOTH be present in the file's export
/// set for the convention to apply — the co-occurrence requirement that keeps
/// an ordinary module merely exporting one signature name from being
/// blanket-exempted. `exempt` is the full set of names treated as live once the
/// gate matches.
struct CoOccurrenceExemption {
    gate: [&'static str; 2],
    exempt: &'static [&'static str],
}

/// Conventions where a fixed set of named exports is consumed by directory /
/// filename convention at runtime or build time, never through a static import.
/// Each entry is gated on the co-occurrence of two signature names so a module
/// merely exporting one of them is not blanket-exempted.
///
/// These are deliberately project-agnostic (not gated on a detected framework):
/// the export-shape co-occurrence is specific enough to identify the convention
/// on its own, and the conventions predate dependency detection here.
const CO_OCCURRENCE_EXEMPTIONS: &[CoOccurrenceExemption] = &[
    // yargs command modules — yargs discovers these dynamically via
    // `commandDir()` / `.command(require(...))`.
    CoOccurrenceExemption {
        gate: ["command", "handler"],
        exempt: &[
            "command",
            "handler",
            "builder",
            "describe",
            "description",
            "aliases",
            "deprecated",
        ],
    },
    // Database migration modules — ORM migration runners (Kysely, TypeORM,
    // Prisma, Sequelize, Knex, node-pg-migrate, …) discover `up`/`down` by
    // directory convention and call them at runtime.
    CoOccurrenceExemption {
        gate: ["up", "down"],
        exempt: &["up", "down"],
    },
];

/// True when `export_name` is exempt under any co-occurrence convention whose
/// gate is satisfied by the module's `export_names`. A convention contributes
/// its `exempt` names only when BOTH of its gate names co-occur, preserving the
/// per-convention co-occurrence requirement.
fn is_co_occurrence_exempt(export_name: &str, export_names: &FxHashSet<&str>) -> bool {
    CO_OCCURRENCE_EXEMPTIONS.iter().any(|conv| {
        conv.gate.iter().all(|g| export_names.contains(g)) && conv.exempt.contains(&export_name)
    })
}

/// Names exported by `exporting_file` that a barrel re-exports to a consumer the
/// import graph cannot name symbol by symbol. Two such barrels exist, and a
/// symbol reaching either is live:
///
/// - a **published entry barrel** ([`is_public_entry_file`]): the library
///   publishes through it, so its `export { X } from './m'` is the only consumer
///   of `m`'s `X` and no source file imports it;
/// - a **namespace-imported barrel** ([`ImportIndex::is_namespace_imported`]):
///   `import * as ns from './barrel'` reads the whole namespace, so `ns.X`
///   reaches the origin's `X` at runtime with no per-name usage recorded
///   anywhere — the `Object.keys(ns).forEach(register)` registration pattern.
///
/// Scans each indexed file for re-exports of `exporting_file`, keeps the barrels
/// that qualify, and records each origin name (the `local` side of
/// `export { local as exported } from …`, else the exported name). The entry-file
/// probe — the only step that touches the filesystem — runs solely for a file
/// that re-exports from `exporting_file`, so it costs a walk-up per barrel rather
/// than per indexed file.
///
/// Named re-exports only. A barrel's `export * from './m'` names no symbol, so
/// the symbols it forwards are not collected here: the index already marks the
/// whole origin module namespace-imported for a namespace-imported barrel, and
/// [`ImportIndex::star_reexporters_of`] settles the published-entry case before
/// the per-name scan is reached.
///
/// [`ImportIndex::star_reexporters_of`]: crate::project::import_index::ImportIndex::star_reexporters_of
fn collect_barrel_forwarded_names(
    index: &crate::project::import_index::ImportIndex,
    project: &crate::project::ProjectCtx,
    exporting_file: &Path,
) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    for barrel in index.indexed_paths() {
        let origins: Vec<String> = index
            .get_exports(barrel)
            .iter()
            .filter(|exp| matches!(exp.kind, ExportKind::ReExport))
            .filter(|exp| index.reexport_target(barrel, &exp.name) == Some(exporting_file))
            .map(|exp| exp.local_name.clone().unwrap_or_else(|| exp.name.clone()))
            .collect();
        if origins.is_empty()
            || !(index.is_namespace_imported(barrel) || is_public_entry_file(project, barrel))
        {
            continue;
        }
        out.extend(origins);
    }
    out
}

/// True if the source carries a `@generated` marker in its leading comments.
/// Only scans the first 2KB to keep the cost bounded; generators always emit
/// the marker at the top of the file.
fn is_generated(source: &str) -> bool {
    let mut end = source.len().min(2048);
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    source[..end].contains("@generated")
}

#[derive(Debug)]
pub struct Check;

impl TextCheck for Check {
    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic> {
        if ctx.file.path_segments.in_test_dir {
            return Vec::new();
        }
        if ctx.file.path_segments.in_storybook {
            return Vec::new();
        }
        if is_config_file(ctx.path) {
            return Vec::new();
        }
        if is_in_ui_library(ctx.path) {
            return Vec::new();
        }
        if is_generated(ctx.source) {
            return Vec::new();
        }
        if is_in_fixture_dir(ctx.path) {
            return Vec::new();
        }
        // Files under a demonstration directory (`examples/`, `example/`,
        // `example-apps/`, `demo/`, `demos/`, `samples/`, …) are standalone
        // runnable demo apps: each has its own non-library `package.json` and a
        // nested entry file (e.g. `examples/svelte/.../src/main.ts` exporting
        // `export default app`) that nothing imports. The root-only entry-point
        // check misses these nested mains, so reuse the same sample-dir
        // classifier `unused-file` uses to keep the two rules in agreement.
        if is_sample_dir_path(ctx.path) {
            return Vec::new();
        }
        // Fuzz harness source (`fuzz/`, `fuzz-afl/`, a cargo-fuzz `fuzz_targets/`):
        // each file there is a build root the fuzzer compiles on its own and whose
        // exported entry it then calls with generated input — jsfuzz and
        // `@jazzer.js/core` load `dist/<name>.fuzz.js` and invoke its `fuzz`
        // export exactly as libFuzzer calls a cargo-fuzz target. Having no
        // importer is what makes a file an entry point, so "never imported
        // elsewhere in the project" carries no information here, and both
        // remediations the message offers would delete the target.
        if crate::rules::path_utils::is_fuzz_harness_path(ctx.path) {
            return Vec::new();
        }
        if is_nextra_meta_file(ctx.path) {
            return Vec::new();
        }
        if ctx
            .project
            .nearest_package_json(ctx.path)
            .is_some_and(|pkg| pkg.is_library || pkg.has_bin)
            || ctx.project.is_script_entry_file(ctx.path)
        {
            return Vec::new();
        }
        // CLI-tool config file referenced by path from a `package.json` — a
        // build/lint tool loads it by path (`rollup -c scripts/rollup/config.mjs`,
        // `eslintConfig.extends: ["./scripts/eslint/preset.js"]`, a `lint-staged`
        // `eslint -c …/preset.js` command), never through a module `import`, so
        // its exports have no in-repo importer yet are live. Scans the root and
        // every workspace-root manifest so a monorepo's shared config, referenced
        // from sibling packages by a `../../scripts/…` path, is recognized.
        if ctx.project.is_config_referenced_entry_file(ctx.path) {
            return Vec::new();
        }

        let index = ctx.project.import_index();
        // `dead-export` is structurally cross-project — it needs to see
        // at least one OTHER file to count potential consumers. When
        // comply is invoked on a single file (pre-commit hook over a
        // staged-only diff, ad-hoc `comply src/shared/foo.ts`), the
        // index holds only the checked file and every export looks
        // dead. Skip in that mode; users have a workaround already in
        // place but the rule's premise can't be honoured.
        if index.total_files() < 2 {
            return Vec::new();
        }
        let canon = index.canonical(ctx.path);

        // User-declared entry files (server mains, CLI entries, workers) — never flagged.
        if ctx.project.entrypoints_contains(&canon) {
            return Vec::new();
        }
        // Framework entry FILE/SUFFIX/ROOT_FILE match — always bail out.
        if is_framework_specific_entry_point(&canon, ctx.project) {
            return Vec::new();
        }
        // A file the package publishes: the entry its manifest declares, an
        // ng-packagr public-API barrel, or the barrel at a declared source root.
        // Its exports cross the package boundary, so no in-repo importer is
        // expected.
        if is_public_entry_file(ctx.project, &canon) {
            return Vec::new();
        }
        // A module a published entry barrel republishes wholesale through
        // `export * from './m'` — directly or through a chain of such barrels.
        // The wildcard forwards the module's entire export list across the same
        // package boundary a `export { x } from './m'` in that barrel forwards
        // `x` across, so every export here is public surface with no in-repo
        // importer to expect. Gated on the barrel being a published entry, so a
        // feature-folder barrel wildcard-re-exporting a module confers nothing.
        if index
            .star_reexporters_of(&canon)
            .iter()
            .any(|barrel| is_public_entry_file(ctx.project, barrel))
        {
            return Vec::new();
        }
        // shadcn-style component-registry source file — listed under a
        // `registry.json` manifest's distribution root. The registry CLI copies
        // these files into a consumer's project; they are read as source text by
        // the registry build step, never imported as modules within the repo, so
        // every export is consumed downstream and none is dead.
        if ctx.project.is_in_distributed_registry_dir(&canon) {
            return Vec::new();
        }
        // PartyKit server entry point — a file declared as `main` or
        // `parties.<name>` in `partykit.json`, or (fallback) a `party/`-directory
        // module whose `default` export is a class implementing/extending the
        // PartyKit server type. PartyKit (a realtime framework on Cloudflare
        // Durable Objects) loads these server classes by resolving the entry from
        // `partykit.json`, never through a static TS import, so the file has no
        // in-repo importer yet is a live entry point. The convention fallback is
        // gated on a `partykit.json` existing in the project so a stray `party/`
        // directory in a non-PartyKit project stays subject to the rule.
        if ctx.project.is_partykit_entry_file(&canon)
            || is_partykit_convention_server_file(&canon, ctx.project, ctx.source, ctx.lang)
        {
            return Vec::new();
        }
        // Auto-imported composable/util — a file under a `composables/` or
        // `utils/` directory in a project whose build step auto-imports every
        // export of these files across the app: Nuxt's built-in auto-import, or a
        // plain Vite project using the `unplugin-auto-import` plugin (which scans
        // configured `dirs` such as `composables/`). Such exports are consumed by
        // the auto-import mechanism, never through a static import, and none is
        // dead. Gated on the Nuxt dependency or the `unplugin-auto-import`
        // dependency (root or nearest `package.json`) so such a directory in a
        // project with neither stays subject to the rule.
        if crate::rules::path_utils::is_nuxt_auto_imported_file(&canon)
            && (ctx.project.is_nuxt_for_path(&canon)
                || ctx.project.uses_unplugin_auto_import(&canon))
        {
            return Vec::new();
        }
        // Quasar SSR server entry (`src-ssr/server.{js,ts}`) — the Quasar CLI
        // reads its named exports (`create`, `listen`, `close`, …) by convention
        // to drive the SSR server lifecycle at runtime, never through a static
        // import, so every export has no importer yet is live. Gated on the
        // `quasar` dependency so a same-named file in a non-Quasar project stays
        // subject to the rule.
        if crate::rules::path_utils::is_quasar_ssr_entry_file(&canon)
            && ctx.project.is_quasar_for_path(&canon)
        {
            return Vec::new();
        }
        // Nuxt MCP toolkit server convention file — a module under
        // `server/mcp/{tools,resources,prompts}/`. The `@nuxtjs/mcp-toolkit` Nuxt
        // module auto-discovers and registers these by file-system convention
        // (analogous to Nuxt's `server/api/` route discovery), invoking the
        // module's `export default defineMcp{Tool,Resource,Prompt}(...)` at
        // runtime, never through a static import, so the whole file has no
        // in-repo importer yet is a live entry point. Gated on the
        // `@nuxtjs/mcp-toolkit` dependency (root or nearest `package.json`) so a
        // same-named directory layout in a project without the toolkit stays
        // subject to the rule.
        if crate::rules::path_utils::is_nuxt_mcp_toolkit_file(&canon)
            && ctx.project.uses_nuxt_mcp_toolkit(&canon)
        {
            return Vec::new();
        }
        // Framework entry DIR match — bail out only when no user entrypoints are
        // configured (backward-compat). When entrypoints are set the user wants
        // backend-dir files checked; only the specific file/suffix matches above protect them.
        if ctx.project.entrypoint_globs.is_empty() && is_in_framework_entry_dir(&canon, ctx.project) {
            return Vec::new();
        }
        let exports = index.get_exports(&canon);
        if exports.is_empty() {
            return Vec::new();
        }

        // If any importer uses namespace-import form, treat every export as
        // live — the index doesn't track which properties of `ns.*` are read.
        if index.is_namespace_imported(&canon) {
            return Vec::new();
        }

        // A file under a template-literal dynamic-import directory
        // (`import(\`./locales/${lang}\`)`) is loaded by a computed path: every
        // export is reachable at runtime, but no static import names it.
        if index.is_under_dynamic_import_dir(&canon) {
            return Vec::new();
        }

        let magic = ctx.project.magic_exports_for_path(&canon);

        // Co-occurrence-driven exemptions (yargs command modules, ORM migration
        // modules): a fixed set of named exports is consumed by directory /
        // filename convention at runtime, never through a static import. Each
        // convention fires only when its two gate names co-occur in this set, so
        // a module merely exporting one signature name is not blanket-exempted.
        let export_names: FxHashSet<&str> = exports.iter().map(|e| e.name.as_str()).collect();

        // Serverless function handler: a `handler` export in a file under a
        // `functions/` directory is invoked by the cloud runtime through the
        // deploy config's `handler: "functions/my-fn/index.handler"` string, not
        // by a static TS import, so it has no importer yet is live. Gated on the
        // `functions/` directory so an ordinary lone `handler` export elsewhere
        // is still flagged. Hoisted out of the loop — one path-segment scan.
        let in_serverless_functions_dir = is_in_serverless_functions_dir(&canon);

        // Node.js ESM customization-hooks module: a `.mjs`/`.mts` module loaded
        // by the Node runtime through `--loader`/`--import` (or `register(...)`),
        // which invokes its `resolve`/`load`/`globalPreload` exports by name,
        // never through a static import. Gated on the ESM file convention so an
        // ordinary `resolve`/`load` export in a `.ts`/`.js` file is not exempted;
        // the per-export shape gate below is the second, stronger half. Hoisted
        // out of the loop — one extension check.
        let is_node_loader_hook_file = is_node_loader_hook_file(&canon);

        // The two source scans below each tree-sitter-parse the whole file, so
        // they are computed lazily: only an export that already survived the
        // cheap index checks (almost none, in a healthy project) pays for them.
        //
        // `structurally_consumed`: types/interfaces consumed structurally by
        // other exported functions in the same file. Callers don't have to
        // import the type name — passing an object literal to the exported
        // function is enough — so the type's usage map looks empty but it is
        // not dead.
        //
        // `in_file_referenced`: names referenced anywhere in the file's body
        // (outside their own declaration site). Captures schema chains
        // (`BaseSchema.extend(...)`, `z.infer<typeof BaseSchema>`), object
        // composition, and any other intra-file re-use that doesn't go through
        // the import index.
        let mut structurally_consumed: Option<FxHashSet<String>> = None;
        let mut in_file_referenced: Option<FxHashSet<String>> = None;

        // Classes decorated with a custom-element-registering decorator
        // (`@customElement('tag')`). They are registered in the browser's
        // custom-element registry as a side effect and reached through their HTML
        // tag name, never a static import — so their export is live despite
        // having no importer. Computed lazily, like the scans above.
        let mut custom_element_classes: Option<FxHashSet<String>> = None;

        // Names of this file's symbols a published entry barrel or a
        // namespace-imported barrel re-exports. Either route reaches a consumer
        // for which the import graph records no per-name usage — the package's
        // public surface, or `ns.X` on a wholesale-imported namespace. Computed
        // lazily: only an export that survived every cheap check pays for the
        // per-barrel scan.
        let mut barrel_forwarded: Option<FxHashSet<String>> = None;

        // Names of this file's exports the project's `unplugin-auto-import`
        // configuration injects as globals. The plugin rewrites each use site to
        // add the import at build time, so such an export is deliberately never
        // named by a static import. Computed lazily: only an export that survived
        // every cheap check pays for the configuration scan, and only in a
        // project whose manifest chain declares the plugin.
        let mut auto_imported: Option<FxHashSet<String>> = None;

        // Whether this module is a Cloudflare Worker module-format entry point —
        // an `export default` object carrying a `fetch`/`scheduled`/… lifecycle
        // handler. The Workers runtime resolves the entry from `wrangler.toml`
        // and invokes the default export's handlers by name, never through a
        // static import, so the `default` export (and any separately-exported
        // handler) is live despite having no importer. Computed lazily: only an
        // export named like a handler that survived every cheap check pays for
        // the parse.
        let mut cloudflare_worker_entry: Option<bool> = None;

        // Whether this module is an OXLint custom-plugin entry point — it imports
        // `definePlugin` from `@oxlint/plugins` and `export default`s a
        // `definePlugin(...)` call. OXLint resolves plugin modules from its
        // config and loads the default export at run time, never through a static
        // import, so the `default` export is live despite having no importer.
        // Computed lazily: only a surviving `default` export pays for the parse.
        let mut oxlint_plugin_entry: Option<bool> = None;

        // Whether this module is a TSLint custom-rule entry point — it imports
        // from `tslint` and declares a class named `Rule` that extends
        // `AbstractRule` (or `Rules.AbstractRule`). TSLint discovers rule files by
        // directory and instantiates `new Rule()` at run time, never through a
        // static import, so the `Rule` export is live despite having no importer.
        // Computed lazily: only a surviving `Rule` export pays for the parse.
        let mut tslint_rule_entry: Option<bool> = None;

        // Whether this module is a k6 load-test script — it imports from the `k6`
        // runtime module (`k6` / `k6/*`) and has an `export default`. The k6 CLI
        // reads the `options` export and invokes `default`/`setup`/`teardown` by
        // name, never through a static import, so those exports are live despite
        // having no importer. Computed lazily: only a surviving export named like
        // a k6 magic export pays for the parse.
        let mut k6_script_entry: Option<bool> = None;

        // Names of this module's Convex backend exports — present only when the
        // module imports from `convex/server` (or `convex/_generated/server`) and
        // exposes a `defineSchema(...)` default or a `query`/`mutation`/`action`
        // (or internal-variant) wrapper-call export. The Convex deployment
        // registers each by path and the generated `api.*` types call them, never
        // through a static import, so they are live despite having no importer.
        // Computed lazily: only a surviving export pays for the parse, and the set
        // is scoped to the wrapper-call exports so a plain export stays flagged.
        let mut convex_magic_exports: Option<FxHashSet<String>> = None;

        // Names of this module's Node.js ESM loader-hook exports — the
        // `resolve`/`load`/`globalPreload` hooks declared with the canonical
        // chained-hook signature (`resolve`/`load`'s last parameter is the
        // `nextResolve`/`nextLoad` continuation). The Node runtime invokes them by
        // name through the `--loader`/`--import` machinery, never through a static
        // import, so they are live despite having no importer. Computed lazily and
        // only when the file already matched the ESM hooks convention, so a
        // non-`.mjs`/`.mts` module pays nothing and the set is scoped to the
        // shape-valid hook names so a plain `export const resolve` stays flagged.
        let mut node_loader_hook_exports: Option<FxHashSet<String>> = None;

        let mut diagnostics = Vec::new();
        for export in exports {
            if matches!(export.kind, ExportKind::StarReExport) {
                continue;
            }
            if magic.contains(export.name.as_str()) {
                continue;
            }
            if is_co_occurrence_exempt(&export.name, &export_names) {
                continue;
            }
            // Framework file-system-routing entry point (Next.js Pages/App
            // Router): the convention's reserved exports are consumed by the
            // router by name, never through a static import. Path-convention-
            // based, so it covers monorepo route files whose framework
            // dependency is invisible to nearest-manifest detection.
            if is_framework_route_export(&canon, &export.name) {
                continue;
            }
            if in_serverless_functions_dir && export.name == SERVERLESS_HANDLER_EXPORT {
                continue;
            }
            if !index.get_usages(&canon, &export.name).is_empty() {
                continue;
            }
            // Cloudflare Worker entry: the `default` export (and any
            // separately-exported lifecycle handler) of a module whose
            // `export default` object carries a `fetch`/`scheduled`/… handler is
            // invoked by the Workers runtime by name, never imported. Gated on
            // the export being a handler name so an ordinary module pays nothing.
            if crate::project::CLOUDFLARE_WORKER_HANDLER_EXPORTS.contains(&export.name.as_str()) {
                let is_worker_entry = *cloudflare_worker_entry.get_or_insert_with(|| {
                    crate::project::is_cloudflare_worker_entry_source(ctx.source, ctx.lang)
                });
                if is_worker_entry {
                    continue;
                }
            }
            // OXLint custom plugin entry: the `default` export of a module that
            // imports `definePlugin` from `@oxlint/plugins` and exports
            // `definePlugin(...)` is loaded by OXLint from its config, never
            // imported. Gated on the export being `default` so an ordinary module
            // pays nothing.
            if crate::project::OXLINT_PLUGIN_ENTRY_EXPORTS.contains(&export.name.as_str()) {
                let is_plugin_entry = *oxlint_plugin_entry.get_or_insert_with(|| {
                    crate::project::is_oxlint_plugin_entry_source(ctx.source, ctx.lang)
                });
                if is_plugin_entry {
                    continue;
                }
            }
            // TSLint custom rule: the `Rule` class of a module that imports from
            // `tslint` and declares `class Rule extends AbstractRule` is loaded by
            // TSLint from its rule directory and instantiated as `new Rule()`,
            // never imported. Gated on the export being `Rule` so an ordinary
            // module pays nothing.
            if crate::project::TSLINT_RULE_ENTRY_EXPORTS.contains(&export.name.as_str()) {
                let is_rule_entry = *tslint_rule_entry.get_or_insert_with(|| {
                    crate::project::is_tslint_rule_source(ctx.source, ctx.lang)
                });
                if is_rule_entry {
                    continue;
                }
            }
            // k6 load-test script: the `default` entry function, the `options`
            // runtime config, and the `setup`/`teardown` hooks of a module that
            // imports from `k6`/`k6/*` and has an `export default` are consumed by
            // the k6 CLI by name, never imported. Gated on the export being a k6
            // magic name so an ordinary module pays nothing.
            if crate::project::K6_SCRIPT_MAGIC_EXPORTS.contains(&export.name.as_str()) {
                let is_k6_entry = *k6_script_entry.get_or_insert_with(|| {
                    crate::project::is_k6_script_source(ctx.source, ctx.lang)
                });
                if is_k6_entry {
                    continue;
                }
            }
            // Convex backend function: a `defineSchema(...)` default or a
            // `query`/`mutation`/`action` (or internal-variant) wrapper-call
            // export of a module importing from `convex/server` is registered by
            // the Convex deployment and called via the generated `api.*` types,
            // never imported. Export names are arbitrary, so the exemption is the
            // precise set the source scan returns — a plain export stays flagged.
            let convex_magic = convex_magic_exports.get_or_insert_with(|| {
                crate::project::convex_magic_exports_for_source(ctx.source, ctx.lang)
            });
            if convex_magic.contains(export.name.as_str()) {
                continue;
            }
            // Node.js ESM loader hook: a `resolve`/`load`/`globalPreload` export
            // in an `.mjs`/`.mts` module whose declaration carries the canonical
            // chained-hook signature is invoked by the Node runtime through the
            // `--loader`/`--import` machinery, never imported. Gated on the ESM
            // file convention AND the shape-confirming scan, so an ordinary
            // `resolve`/`load` export does not match.
            if is_node_loader_hook_file
                && crate::project::NODE_LOADER_HOOK_EXPORTS.contains(&export.name.as_str())
            {
                let hooks = node_loader_hook_exports.get_or_insert_with(|| {
                    crate::project::node_loader_hook_exports_for_source(ctx.source, ctx.lang)
                });
                if hooks.contains(export.name.as_str()) {
                    continue;
                }
            }
            let structurally_consumed = structurally_consumed
                .get_or_insert_with(|| collect_structurally_consumed_types(ctx.source, ctx.lang));
            if structurally_consumed.contains(export.name.as_str()) {
                continue;
            }
            let in_file_referenced = in_file_referenced
                .get_or_insert_with(|| collect_in_file_referenced_names(ctx.source, ctx.lang));
            if in_file_referenced.contains(export.name.as_str()) {
                continue;
            }
            let custom_element_classes = custom_element_classes
                .get_or_insert_with(|| collect_custom_element_class_names(ctx.source, ctx.lang));
            if custom_element_classes.contains(export.name.as_str()) {
                continue;
            }
            let barrel_forwarded = barrel_forwarded
                .get_or_insert_with(|| collect_barrel_forwarded_names(index, ctx.project, &canon));
            if barrel_forwarded.contains(export.name.as_str()) {
                continue;
            }
            let auto_imported = auto_imported
                .get_or_insert_with(|| ctx.project.auto_imported_names_for_module(&canon));
            if auto_imported.contains(export.name.as_str()) {
                continue;
            }
            diagnostics.push(Diagnostic {
                path: std::sync::Arc::clone(&ctx.path_arc),
                line: export.line,
                column: 1,
                rule_id: RULE_ID.into(),
                message: format!(
                    "export `{}` is never imported elsewhere in the project. \
                     Remove it or document why it's part of the public surface.",
                    export.name
                ),
                severity: Severity::Error,
                span: None,
            });
        }
        diagnostics
    }
}

/// Collect the names of types/interfaces that appear inside an exported
/// function signature in the same file. Such names are consumed
/// structurally — callers reach them by passing an object literal to the
/// exported function, never by importing the type — so they look unused in
/// the import index even though they're load-bearing.
///
/// The walk only inspects nodes within `export_statement` whose declaration
/// is a function (`function_declaration`, `generator_function_declaration`).
/// Inside those, every `type_identifier` is collected. Type identifiers
/// that appear inside another exported `type_alias_declaration` or
/// `interface_declaration` are deliberately ignored — chaining one
/// "potentially dead" type through another doesn't make either of them live.
fn collect_structurally_consumed_types(source: &str, lang: crate::files::Language) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    let Some(grammar) = ts_language_for(lang) else {
        return out;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return out;
    }
    let Some(tree) = parser.parse(source, None) else {
        return out;
    };
    let bytes = source.as_bytes();
    walk_tree(&tree, |node| {
        if node.kind() != "export_statement" {
            return;
        }
        for child in node.named_children(&mut node.walk()) {
            match child.kind() {
                "function_declaration" | "generator_function_declaration" => {
                    collect_type_identifiers(child, bytes, &mut out);
                }
                _ => {}
            }
        }
    });
    out
}

/// Collect names that occur 2+ times across the file's identifier and
/// type-identifier nodes at module top level (outside function bodies). The
/// declaration of an exported name contributes one occurrence; any additional
/// occurrence at top level means the name is consumed in-file by another
/// declaration (e.g. `BaseSchema.extend(...)`, `z.infer<typeof BaseSchema>`,
/// composition into another exported value).
///
/// Function bodies are excluded so that a type referenced only as a cast
/// inside an unrelated function (`{} as MyType`) does not silence the
/// diagnostic — see `still_flags_type_only_referenced_in_function_body`.
///
/// The heuristic deliberately ignores binding scope. A shadowed parameter
/// sharing a name with an export at top level would silence the diagnostic —
/// a false negative we accept in exchange for never re-flagging an export
/// that's genuinely re-used in the same file.
fn collect_in_file_referenced_names(source: &str, lang: crate::files::Language) -> FxHashSet<String> {
    let mut counts: FxHashMap<String, u32> = FxHashMap::default();
    let Some(grammar) = ts_language_for(lang) else {
        return FxHashSet::default();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return FxHashSet::default();
    }
    let Some(tree) = parser.parse(source, None) else {
        return FxHashSet::default();
    };
    let bytes = source.as_bytes();
    let root = tree.root_node();
    let mut stack: Vec<tree_sitter::Node> = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "identifier" | "type_identifier" | "shorthand_property_identifier" => {
                if let Ok(text) = node.utf8_text(bytes) {
                    *counts.entry(text.to_string()).or_insert(0) += 1;
                }
            }
            _ => {}
        }
        for child in node.named_children(&mut node.walk()) {
            match child.kind() {
                // Skip function bodies — references inside them aren't a sign
                // the exported name is consumed by another module-level export.
                "statement_block" => continue,
                // Skip export clauses (`export { Foo as Bar }`) — the
                // identifiers there are re-export references, not in-file
                // consumers. Counting them would inflate `Foo`'s occurrence
                // count and silence dead-export when neither `Foo` nor `Bar`
                // is imported elsewhere.
                "export_clause" | "export_specifier" => continue,
                _ => {}
            }
            stack.push(child);
        }
    }
    counts
        .into_iter()
        .filter_map(|(name, n)| if n >= 2 { Some(name) } else { None })
        .collect()
}

/// Push the text of every `type_identifier` in `node`'s signature into `out`.
/// Only descends into `formal_parameters` and `return_type` children; skips
/// `statement_block` so that type casts or local variable annotations inside
/// the function body do not silence dead-export for types that appear nowhere
/// in the public signature.
fn collect_type_identifiers(node: tree_sitter::Node, source: &[u8], out: &mut FxHashSet<String>) {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "type_identifier"
            && let Ok(text) = n.utf8_text(source) {
                out.insert(text.to_string());
            }
        for child in n.named_children(&mut n.walk()) {
            if child.kind() == "statement_block" {
                continue;
            }
            stack.push(child);
        }
    }
}

/// Collect the names of classes decorated with a custom-element-registering
/// decorator (`@customElement('tag')`). Such a class is registered in the
/// browser's custom-element registry as a side effect of the decorator and is
/// reached through its HTML tag name, never through a static import — so its
/// export has no importer yet is live.
///
/// Walks every class declaration in the file. The decorators of an exported
/// decorated class (`@customElement('x') export class Foo`) attach to the
/// enclosing `export_statement`, while a non-exported one's attach to the
/// `class_declaration` itself; both placements are inspected. The decorator's
/// callee identifier is matched via the shared `is_custom_element_decorator_name`
/// predicate, so the registered tag string is irrelevant.
fn collect_custom_element_class_names(source: &str, lang: crate::files::Language) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    let Some(grammar) = ts_language_for(lang) else {
        return out;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return out;
    }
    let Some(tree) = parser.parse(source, None) else {
        return out;
    };
    let bytes = source.as_bytes();
    walk_tree(&tree, |node| {
        if node.kind() != "class_declaration" && node.kind() != "abstract_class_declaration" {
            return;
        }
        let Some(name) = node
            .named_children(&mut node.walk())
            .find(|c| c.kind() == "identifier" || c.kind() == "type_identifier")
            .and_then(|id| id.utf8_text(bytes).ok())
        else {
            return;
        };
        let on_class = node
            .named_children(&mut node.walk())
            .any(|c| is_custom_element_decorator(c, bytes));
        let on_export_parent = node
            .parent()
            .filter(|p| p.kind() == "export_statement")
            .is_some_and(|p| {
                p.named_children(&mut p.walk())
                    .any(|c| is_custom_element_decorator(c, bytes))
            });
        if on_class || on_export_parent {
            out.insert(name.to_string());
        }
    });
    out
}

/// True when `node` is a `decorator` whose callee identifier registers a custom
/// element. The callee is the `identifier` child of the decorator's
/// `call_expression` (`@customElement('x')`), or the bare `identifier` child of
/// the decorator (`@customElement`).
fn is_custom_element_decorator(node: tree_sitter::Node, source: &[u8]) -> bool {
    if node.kind() != "decorator" {
        return false;
    }
    let callee = node
        .named_children(&mut node.walk())
        .find_map(|child| match child.kind() {
            "call_expression" => child
                .named_children(&mut child.walk())
                .find(|c| c.kind() == "identifier"),
            "identifier" => Some(child),
            _ => None,
        });
    callee
        .and_then(|id| id.utf8_text(source).ok())
        .is_some_and(is_custom_element_decorator_name)
}

/// True when `path` is a file the project publishes as an entry point, whose
/// exports are therefore consumed across the package boundary rather than by an
/// in-repo importer. Four ways to qualify, in evaluation order:
///
/// - the conventional `main`/`index` directly at the project root
///   ([`is_root_entry_point`]);
/// - the `index` barrel at a source root the project's tsconfig declares, for a
///   package a consumer can name;
/// - the source of an entry its own `package.json` declares, a declared build
///   artifact being inverted back to the source that produces it;
/// - an Angular library's public-API barrel
///   ([`ProjectCtx::is_ng_package_entry_file`]).
///
/// The middle two both come from [`ProjectCtx::is_declared_entry_source`].
///
/// `path` must be the import index's canonical form, which
/// [`ProjectCtx::is_ng_package_entry_file`] requires to be absolute.
fn is_public_entry_file(project: &crate::project::ProjectCtx, path: &Path) -> bool {
    is_root_entry_point(path, project.project_root.as_deref())
        || project.is_declared_entry_source(path)
        || project.is_ng_package_entry_file(path)
}

/// Entry points we deliberately never flag: `main.*` and `index.*` directly
/// at the project root. A nested `index.ts` is expected to be imported and stays
/// subject to the rule unless [`is_public_entry_file`] recognizes it — a barrel
/// at a declared source root is published, one in a feature folder is not.
fn is_root_entry_point(path: &Path, project_root: Option<&Path>) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if stem != "main" && stem != "index" {
        return false;
    }
    let Some(root) = project_root else {
        // No root detected (LSP / single-file) — err on the side of silence
        // for these conventional names.
        return true;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let canon_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    canon_parent == canon_root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::files::{Language, SourceFile};
    use crate::project::ProjectCtx;
    use crate::rules::file_ctx::FileCtx;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn run_on_project(files: &[(&str, &str)], target_rel: &str) -> (TempDir, Vec<Diagnostic>) {
        run_on_project_with_pkg(None, files, target_rel)
    }

    fn run_on_project_with_pkg(
        package_json: Option<&str>,
        files: &[(&str, &str)],
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        run_on_project_inner(package_json, Config::default(), files, target_rel)
    }

    fn run_on_project_with_entrypoints(
        entrypoints: Vec<String>,
        files: &[(&str, &str)],
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        // A minimal package.json anchors project_root at the TempDir root so
        // entrypoints globs like "src/api/server.ts" resolve correctly.
        run_on_project_inner(
            Some(r#"{"name":"test"}"#),
            Config::with_entrypoints(entrypoints),
            files,
            target_rel,
        )
    }

    fn run_on_project_with_pkg_and_entrypoints(
        package_json: &str,
        entrypoints: Vec<String>,
        files: &[(&str, &str)],
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        run_on_project_inner(
            Some(package_json),
            Config::with_entrypoints(entrypoints),
            files,
            target_rel,
        )
    }

    fn run_on_project_inner(
        package_json: Option<&str>,
        config: Config,
        files: &[(&str, &str)],
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        let dir = TempDir::new().unwrap();
        if let Some(package_json) = package_json {
            fs::write(dir.path().join("package.json"), package_json).unwrap();
        }
        let mut source_files: Vec<SourceFile> = Vec::new();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
            let lang = Language::from_path(&p).unwrap();
            source_files.push(SourceFile {
                path: p,
                language: lang,
            });
        }
        let refs: Vec<&SourceFile> = source_files.iter().collect();
        let project = ProjectCtx::load(&refs, &config);

        let target_path: PathBuf = dir.path().join(target_rel);
        let source = fs::read_to_string(&target_path).unwrap();
        let file_ctx = FileCtx::build(&target_path, &source, Language::TypeScript, &project);
        let ctx = CheckCtx {
            path: &target_path,
            path_arc: std::sync::Arc::from(target_path.as_path()),
            source: &source,
            config: &config,
            project: &project,
            file: &file_ctx, lang: crate::files::Language::TypeScript,
            memo: Default::default(),
        };
        let diags = Check.check(&ctx);
        (dir, diags)
    }

    /// Like `run_on_project` but routes through real file discovery
    /// (`crate::files::discover`) instead of a hand-built file list, so the
    /// `SCANNED_CONFIG_DOT_DIRS` walk filter is exercised: a consumer under an
    /// unscanned hidden dir is never discovered nor indexed, exactly as in a
    /// real scan — which a hand-built file list would bypass.
    fn run_on_discovered_project(
        files: &[(&str, &str)],
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        let dir = TempDir::new().unwrap();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
        }
        let config = Config::default();
        let discovered =
            crate::files::discover(&crate::cli::ScanMode::All(dir.path().to_path_buf()))
                .expect("discover");
        let refs: Vec<&SourceFile> = discovered.iter().collect();
        let project = ProjectCtx::load(&refs, &config);

        let target_path: PathBuf = dir.path().join(target_rel);
        let source = fs::read_to_string(&target_path).unwrap();
        let file_ctx = FileCtx::build(&target_path, &source, Language::TypeScript, &project);
        let ctx = CheckCtx {
            path: &target_path,
            path_arc: std::sync::Arc::from(target_path.as_path()),
            source: &source,
            config: &config,
            project: &project,
            file: &file_ctx,
            lang: crate::files::Language::TypeScript,
            memo: Default::default(),
        };
        (dir, Check.check(&ctx))
    }

    #[test]
    fn no_fp_when_export_consumed_from_vitepress_config_dir_issue_7058() {
        // vueuse/vueuse #7058: `scripts/utils.ts` exports `replacer`, consumed
        // only from `packages/.vitepress/plugins/markdownTransform.ts`.
        // `.vitepress` is a scanned config dot-dir, so its importer is discovered
        // and indexed, keeping `replacer` live. `src/index.ts` is an unrelated
        // always-discovered export so the two-file floor holds with or without
        // the fix — isolating `.vitepress` discovery as the single variable.
        let files = &[
            ("scripts/utils.ts", "export function replacer() {}\n"),
            ("src/index.ts", "export const anchor = 1;\n"),
            (
                "packages/.vitepress/plugins/markdownTransform.ts",
                "import { replacer } from '../../../scripts/utils';\nreplacer();\n",
            ),
        ];
        let (_dir, diags) = run_on_discovered_project(files, "scripts/utils.ts");
        assert!(
            diags.is_empty(),
            "replacer is consumed from .vitepress and must not be dead: {diags:?}"
        );
    }

    #[test]
    fn still_flags_genuinely_dead_export_via_discovery_issue_7058() {
        // Control for #7058: with no consumer anywhere, `replacer` is genuinely
        // dead and must still be flagged — the fix must not blanket-suppress.
        let files = &[
            ("scripts/utils.ts", "export function replacer() {}\n"),
            ("src/index.ts", "export const anchor = 1;\n"),
        ];
        let (_dir, diags) = run_on_discovered_project(files, "scripts/utils.ts");
        assert_eq!(
            diags.len(),
            1,
            "an unconsumed export must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("replacer"));
    }

    #[test]
    fn still_dead_when_consumed_only_from_unscanned_dot_dir_issue_7058() {
        // Control for #7058: only `.vitepress` joined the scanned config
        // dot-dirs. A consumer under an arbitrary hidden dir (`.randomcache/`)
        // is still skipped by the walk, so its import never registers and
        // `replacer` stays dead — proving the fix is narrow, not "scan every
        // hidden dir".
        let files = &[
            ("scripts/utils.ts", "export function replacer() {}\n"),
            ("src/index.ts", "export const anchor = 1;\n"),
            (
                ".randomcache/consumer.ts",
                "import { replacer } from '../scripts/utils';\nreplacer();\n",
            ),
        ];
        let (_dir, diags) = run_on_discovered_project(files, "scripts/utils.ts");
        assert_eq!(
            diags.len(),
            1,
            ".randomcache is not a scanned config dir, so replacer stays dead: {diags:?}"
        );
        assert!(diags[0].message.contains("replacer"));
    }

    #[test]
    fn no_fp_when_nearest_package_json_is_marker_only_issue_1823() {
        // Regression for #1823 (mswjs/msw) — `src/core/index.ts`'s nearest
        // manifest is a marker-only `/src/package.json` ({"type":"module"}) with
        // no `main`/`exports`, so library detection would read `is_library=false`
        // and flag every public export. The real library root sits above; the
        // marker is transparent, so the rule sees `is_library=true` and bails.
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"msw","main":"./lib/index.js","exports":{".":"./lib/index.js"}}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("src").join("core")).unwrap();
        fs::write(dir.path().join("src").join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            dir.path().join("src").join("core").join("index.ts"),
            "export const HttpResponse = 42;\n",
        )
        .unwrap();
        // A second source file so the scan is not in single-file mode.
        fs::write(dir.path().join("src").join("other.ts"), "export const z = 1;\n").unwrap();

        let config = Config::default();
        let source_files: Vec<SourceFile> = ["src/core/index.ts", "src/other.ts"]
            .iter()
            .map(|rel| SourceFile {
                path: dir.path().join(rel),
                language: Language::TypeScript,
            })
            .collect();
        let refs: Vec<&SourceFile> = source_files.iter().collect();
        let project = ProjectCtx::load(&refs, &config);

        let target_path = dir.path().join("src").join("core").join("index.ts");
        let source = fs::read_to_string(&target_path).unwrap();
        let file_ctx = FileCtx::build(&target_path, &source, Language::TypeScript, &project);
        let ctx = CheckCtx {
            path: &target_path,
            path_arc: std::sync::Arc::from(target_path.as_path()),
            source: &source,
            config: &config,
            project: &project,
            file: &file_ctx,
            lang: Language::TypeScript,
            memo: Default::default(),
        };
        let diags = Check.check(&ctx);
        assert!(
            diags.is_empty(),
            "library root above a marker-only manifest must exempt exports, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_bazel_ng_package_reexported_symbol_issue_2299() {
        // Regression for #2299 (angular/angular) — in the monorepo a `@angular/*`
        // source package under `packages/<pkg>/` is built by Bazel's `ng_package`
        // rule, so its placeholder `package.json` declares no main/exports/module
        // and its `index.ts` barrel is not at the project root. A deep module's
        // public symbol (`Animation`) is consumed only through the barrel's
        // `export … from './src/animation'`; no source file imports it. The
        // sibling `BUILD.bazel` declaring `ng_package(...)` marks the barrel as the
        // package entry, so the re-exported symbol is live, not dead.
        let dir = TempDir::new().unwrap();
        // Monorepo root: a non-library marker so the package below is not at root.
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"angular-srcs","private":true}"#,
        )
        .unwrap();
        fs::write(dir.path().join("root.ts"), "export const root = 1;\n").unwrap();
        let pkg = dir.path().join("packages").join("animations");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(
            pkg.join("package.json"),
            r#"{"name":"@angular/animations","version":"0.0.0-PLACEHOLDER","dependencies":{"tslib":"^2.3.0"}}"#,
        )
        .unwrap();
        fs::write(
            pkg.join("BUILD.bazel"),
            "load(\"//tools:defaults.bzl\", \"ng_package\")\nng_package(\n    name = \"npm_package\",\n)\n",
        )
        .unwrap();
        fs::write(
            pkg.join("index.ts"),
            "export { Animation } from './src/animation';\n",
        )
        .unwrap();
        fs::write(
            pkg.join("src").join("animation.ts"),
            "export const Animation = 1;\n",
        )
        .unwrap();

        let config = Config::default();
        let rels = [
            "root.ts",
            "packages/animations/index.ts",
            "packages/animations/src/animation.ts",
        ];
        let source_files: Vec<SourceFile> = rels
            .iter()
            .map(|rel| SourceFile {
                path: dir.path().join(rel),
                language: Language::TypeScript,
            })
            .collect();
        let refs: Vec<&SourceFile> = source_files.iter().collect();
        let project = ProjectCtx::load(&refs, &config);

        let target_path = pkg.join("src").join("animation.ts");
        let source = fs::read_to_string(&target_path).unwrap();
        let file_ctx = FileCtx::build(&target_path, &source, Language::TypeScript, &project);
        let ctx = CheckCtx {
            path: &target_path,
            path_arc: std::sync::Arc::from(target_path.as_path()),
            source: &source,
            config: &config,
            project: &project,
            file: &file_ctx,
            lang: Language::TypeScript,
            memo: Default::default(),
        };
        let diags = Check.check(&ctx);
        assert!(
            diags.is_empty(),
            "symbol re-exported by a Bazel ng_package barrel must not be flagged dead, got: {diags:?}"
        );
    }

    #[test]
    fn skips_in_single_file_scan_mode() {
        // Regression for rbaumier/comply#33 — `comply src/shared/foo.ts`
        // sees only one indexed file, so it can't see consumers and
        // every export would falsely look dead. Skip in that mode.
        let files: Vec<(&str, &str)> = vec![
            ("foo.ts", "export function foo() {}"),
        ];
        let (_dir, diags) = run_on_project(&files, "foo.ts");
        assert!(diags.is_empty(), "single-file scan must not run dead-export");
    }

    #[test]
    fn no_fp_for_custom_element_decorated_exported_class_issue_1805() {
        // Regression for #1805 (TanStack/virtual) — `@customElement('my-app')`
        // registers `MyApp` in the browser's custom-element registry as a side
        // effect; it is reached through the `<my-app>` HTML tag, never a static
        // import, so the import graph shows no importer even though it is live.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/main.ts",
                "import { customElement } from 'lit/decorators.js';\n\
                 @customElement('my-app')\n\
                 export class MyApp extends LitElement {}\n",
            ),
            ("src/other.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/main.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("MyApp")),
            "@customElement-decorated exported class must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_undecorated_unused_exported_class_issue_1805() {
        // Negative-space guard for #1805 — an exported class with no registering
        // decorator and no importer is genuinely dead and must still fire, even
        // alongside a custom-element class in a sibling file.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/widget.ts",
                "export class PlainWidget {}\n",
            ),
            (
                "src/main.ts",
                "import { customElement } from 'lit/decorators.js';\n\
                 @customElement('my-app')\n\
                 export class MyApp extends LitElement {}\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/widget.ts");
        assert_eq!(
            diags.len(),
            1,
            "undecorated unused exported class must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("PlainWidget"));
    }

    #[test]
    fn flags_export_with_no_importer() {
        let files: Vec<(&str, &str)> = vec![
            ("tax.ts", "export function computeTax() {}"),
            ("other.ts", "export const y = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "tax.ts");
        assert_eq!(diags.len(), 1, "computeTax is never imported");
        assert_eq!(diags[0].rule_id, "dead-export");
        assert!(
            diags[0].message.contains("computeTax"),
            "message should name the dead export, got: {}",
            diags[0].message
        );
    }

    #[test]
    fn allows_exports_under_template_literal_dynamic_import_dir_issue_1789() {
        // Regression for #1789 (chakra-ui): `steps.tsx` lives under
        // `apps/compositions/src/`, loaded only via the template-literal dynamic
        // import in `example.tsx`. Its exports are live, never flagged dead.
        let files: Vec<(&str, &str)> = vec![
            (
                "apps/www/components/example.tsx",
                "import dynamic from 'next/dynamic';\n\
                 export const ExamplePreview = (props) => {\n\
                   const { name, scope = 'examples' } = props;\n\
                   return dynamic(() =>\n\
                     import(`../../compositions/src/${scope}/${name}`),\n\
                   );\n\
                 };\n",
            ),
            (
                "apps/compositions/src/ui/steps.tsx",
                "export const StepsRoot = 1;\nexport const StepsList = 2;\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "apps/compositions/src/ui/steps.tsx");
        assert!(
            diags.is_empty(),
            "exports under a dynamic-import dir are live: {diags:?}"
        );
    }

    #[test]
    fn allows_exports_consumed_via_import_meta_glob_issue_7042() {
        // Regression for #7042 (vitesse): every `src/modules/*.ts` `install`
        // export is consumed by the `import.meta.glob('./modules/*.ts', { eager:
        // true })` call in `src/main.ts`. Vite eager-imports each matched module
        // and accesses it dynamically (`i.install?.()`), so none is dead.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/main.ts",
                "Object.values(import.meta.glob<{ install: UserModule }>('./modules/*.ts', { eager: true }))\n\
                 .forEach(i => i.install?.(ctx));\n",
            ),
            ("src/modules/nprogress.ts", "export const install = () => {};\n"),
            ("src/modules/pinia.ts", "export const install = () => {};\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/modules/nprogress.ts");
        assert!(diags.is_empty(), "install in a globbed module is live: {diags:?}");
        // The glob matches every module, not merely the first.
        let (_dir2, diags2) = run_on_project(&files, "src/modules/pinia.ts");
        assert!(
            diags2.is_empty(),
            "glob matches every matching module: {diags2:?}"
        );
    }

    #[test]
    fn still_flags_unused_export_not_matched_by_import_meta_glob_issue_7042() {
        // The `import.meta.glob` exemption is keyed on the file's path matching a
        // real glob pattern from a call site. An unused export in a file OUTSIDE
        // the globbed directory, and one nested deeper than the single-segment
        // `*` reaches, are both still flagged dead.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/main.ts",
                "Object.values(import.meta.glob('./modules/*.ts', { eager: true }))\n\
                 .forEach(i => i.install?.(ctx));\n",
            ),
            ("src/modules/nprogress.ts", "export const install = () => {};\n"),
            ("src/helpers/orphan.ts", "export const orphan = () => {};\n"),
            ("src/modules/nested/deep.ts", "export const deep = () => {};\n"),
        ];
        let (_d0, matched) = run_on_project(&files, "src/modules/nprogress.ts");
        assert!(matched.is_empty(), "globbed module stays live: {matched:?}");
        let (_d1, outside) = run_on_project(&files, "src/helpers/orphan.ts");
        assert_eq!(outside.len(), 1, "orphan outside glob dir is dead: {outside:?}");
        assert!(outside[0].message.contains("orphan"));
        let (_d2, nested) = run_on_project(&files, "src/modules/nested/deep.ts");
        assert_eq!(nested.len(), 1, "`*.ts` must not match nested files: {nested:?}");
        assert!(nested[0].message.contains("deep"));
    }

    #[test]
    fn allows_exports_consumed_via_alias_prefixed_import_meta_glob_issue_7493() {
        // Regression for #7493 (nova-admin): `install` in each `src/directives/*.ts`
        // is consumed only through `import.meta.glob<{…}>('@/directives/*.ts', {
        // eager: true })`, where the project's tsconfig maps `@/*` → `src/*`. The
        // aliased glob pattern resolves through the same tsconfig-paths alias as a
        // static `@/…` import, exactly like the relative `'./dir/*.ts'` twin
        // (#7042), so every matched module's export stays live.
        let files: Vec<(&str, &str)> = vec![
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/*"] } } }"#,
            ),
            (
                "src/register.ts",
                "Object.values(import.meta.glob<{ install: (app: App) => void }>('@/directives/*.ts', { eager: true }))\n\
                 .map(i => app.use(i));\n",
            ),
            ("src/directives/copy.ts", "export function install(app) {}\n"),
            ("src/directives/permission.ts", "export function install(app) {}\n"),
            ("src/helpers/orphan.ts", "export const orphan = () => {};\n"),
            ("src/directives/nested/deep.ts", "export const deep = () => {};\n"),
        ];
        // Every file matched by the aliased glob keeps its export live.
        let (_d0, copy) = run_on_project(&files, "src/directives/copy.ts");
        assert!(copy.is_empty(), "copy.ts install is live via aliased glob: {copy:?}");
        let (_d1, permission) = run_on_project(&files, "src/directives/permission.ts");
        assert!(
            permission.is_empty(),
            "glob matches every directive module, not just the first: {permission:?}"
        );
        // The alias resolution is precise, not a blanket exemption: an export
        // outside the globbed directory, and one nested deeper than single-segment
        // `*` reaches, are both still flagged dead.
        let (_d2, orphan) = run_on_project(&files, "src/helpers/orphan.ts");
        assert_eq!(orphan.len(), 1, "orphan outside glob dir is dead: {orphan:?}");
        assert!(orphan[0].message.contains("orphan"));
        let (_d3, nested) = run_on_project(&files, "src/directives/nested/deep.ts");
        assert_eq!(nested.len(), 1, "`*.ts` must not match nested files: {nested:?}");
        assert!(nested[0].message.contains("deep"));
    }

    #[test]
    fn allows_export_imported_elsewhere() {
        let files: Vec<(&str, &str)> = vec![
            ("tax.ts", "export function computeTax() {}"),
            ("app.ts", "import { computeTax } from './tax';"),
        ];
        let (_dir, diags) = run_on_project(&files, "tax.ts");
        assert!(diags.is_empty(), "computeTax is imported, no diagnostic");
    }

    #[test]
    fn ignores_root_entry_points() {
        // `index.ts` at the project root acts as the entry — not flagged.
        let files: Vec<(&str, &str)> = vec![
            ("index.ts", "export function bootstrap() {}"),
            ("other.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "index.ts");
        assert!(diags.is_empty(), "root index.ts must not be flagged");
    }

    #[test]
    fn ignores_test_files() {
        let files: Vec<(&str, &str)> = vec![
            ("tax.test.ts", "export function fixture() {}"),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "tax.test.ts");
        assert!(diags.is_empty(), "test files must not be flagged");
    }

    #[test]
    fn ignores_storybook_csf_story_files_issue_1666() {
        // Regression for #1666 — Storybook Component Story Format files
        // (`*.stories.tsx`) export Stories (named) and a meta object (default)
        // that the Storybook runtime discovers by glob, never through a static
        // import, so the import graph shows no importer. Every export is live.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/components/NotificationList.stories.tsx",
                "export default { component: NotificationList };\n\
                 export const SingleNotification = { args: {} };\n\
                 export const MultipleNotifications = { args: {} };\n\
                 export const InsufficientContrast = { args: {} };\n",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) =
            run_on_project(&files, "src/components/NotificationList.stories.tsx");
        assert!(
            diags.is_empty(),
            "Storybook CSF story exports must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn ignores_storybook_config_default_export_issue_4466() {
        // Regression for #4466 — `.storybook/main.ts` is a Storybook framework
        // configuration file whose default export is consumed by the Storybook
        // CLI by convention, not via a static `import`, so the import graph
        // shows no importer. The default export must not be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                ".storybook/main.ts",
                "const config = { stories: [] };\nexport default config;\n",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, ".storybook/main.ts");
        assert!(
            diags.is_empty(),
            "Storybook config default export must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_dead_export_in_ordinary_file_alongside_stories() {
        // Negative-space guard for #1666 — the Storybook skip is gated on the
        // `.stories.` filename, so a genuinely unused export in an ordinary
        // `.ts` file is still flagged.
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/tax.ts", "export function computeTax() { return 0; }"),
            ("src/lib/other.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/lib/tax.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary unused export must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("computeTax"));
    }

    #[test]
    fn ignores_tanstack_router_lazy_file_imported_by_dash_prefixed_test() {
        // Regression for #78 — TanStack Router `.lazy.tsx` route exports a
        // component that's only consumed by a `-*.test.tsx` sibling. The
        // route file is a framework entry point, so dead-export must not
        // fire on its exports even if no other application file imports
        // them directly.
        let pkg = r#"{ "dependencies": { "@tanstack/react-router": "1.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/app/routes/_authed/index.lazy.tsx",
                "export function DashboardPage() { return null; }\n\
                 export const Route = createLazyFileRoute('/_authed/')({ component: DashboardPage });",
            ),
            (
                "src/app/routes/_authed/-index.test.tsx",
                "import { DashboardPage } from './index.lazy';\nDashboardPage;",
            ),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(pkg),
            &files,
            "src/app/routes/_authed/index.lazy.tsx",
        );
        assert!(
            diags.is_empty(),
            ".lazy.tsx route is a framework entry; dead-export must not fire, got: {diags:?}"
        );
    }

    #[test]
    fn ignores_nextjs_app_router_route_handler_exports_issue_1627() {
        // Regression for #1627 (shadcn-ui/ui) — a Next.js App Router `route.ts`
        // is a file-system-routed entry: its HTTP-method handlers (`GET`/`POST`/…)
        // are invoked by the Next.js runtime per request, and its segment-config
        // exports (`revalidate`, `dynamic`) plus `generateStaticParams` are read by
        // the build, never through a static import. The route-file match must bail
        // out the whole file.
        //
        // Configured entrypoints disable the `/app/` directory bail-out (the user
        // opted into checking backend-dir files), so only the per-file route match
        // protects this handler — the exact condition that surfaced the FP.
        let pkg = r#"{ "dependencies": { "next": "14.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "app/(app)/llm/[[...slug]]/route.ts",
                "import { NextResponse } from 'next/server';\n\
                 export const revalidate = false;\n\
                 export const dynamic = 'force-static';\n\
                 export async function GET() { return new NextResponse('x'); }\n\
                 export function generateStaticParams() { return []; }\n",
            ),
            ("app/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg_and_entrypoints(
            pkg,
            vec!["src/server.ts".to_string()],
            &files,
            "app/(app)/llm/[[...slug]]/route.ts",
        );
        assert!(
            diags.is_empty(),
            "Next.js App Router route.ts is a framework entry; dead-export must not fire, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_get_export_in_non_route_file_issue_1627() {
        // Negative-space guard for #1627 — the route-handler exemption is scoped to
        // the `route.ts` filename. A function named `GET` exported from an ordinary
        // module in the same Next.js project, with no importer, is genuinely dead
        // and must still fire: `GET` is not blanket-magic project-wide.
        let pkg = r#"{ "dependencies": { "next": "14.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/http.ts", "export function GET() { return 0; }\n"),
            ("src/lib/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/lib/http.ts");
        assert_eq!(
            diags.len(),
            1,
            "a `GET` export in a non-route file must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("GET"));
    }

    #[test]
    fn ignores_framework_route_default_exports_without_detection_issue_1320() {
        // Regression for #1320 (cal.com) — Next.js page/API-route default exports
        // and App Router special-file exports are consumed by the file-system
        // router by name, never through a static import. In a monorepo the `next`
        // dependency can be invisible to nearest-manifest detection, so the
        // path-convention exemption must fire WITHOUT a detected framework.
        let files: Vec<(&str, &str)> = vec![
            ("pages/index.tsx", "export default function Index() { return null; }\n"),
            ("pages/api/x.ts", "export default function handler() {}\nexport {};\n"),
            ("app/dashboard/page.tsx", "export default function Page() { return null; }\n"),
            (
                "app/dashboard/route.ts",
                "export async function GET() { return new Response('ok'); }\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        for target in [
            "pages/index.tsx",
            "pages/api/x.ts",
            "app/dashboard/page.tsx",
            "app/dashboard/route.ts",
        ] {
            let (_dir, diags) = run_on_project(&files, target);
            assert!(
                diags.is_empty(),
                "framework route file {target} must not be flagged dead, got: {diags:?}"
            );
        }
    }

    #[test]
    fn still_flags_dead_named_helper_in_pages_router_file_issue_1320() {
        // Negative-space guard for #1320 — the route exemption is scoped to the
        // convention's reserved exports. An ordinary `helper` export in a Pages
        // Router file, with no importer, is genuinely dead and must still fire.
        let files: Vec<(&str, &str)> = vec![
            (
                "pages/about.tsx",
                "export default function About() { return null; }\n\
                 export const helper = () => 1;\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "pages/about.tsx");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary unused export in a Pages Router file must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn still_flags_dead_export_in_non_route_files_issue_1320() {
        // Negative-space guard for #1320 — the exemption is path-convention-gated.
        // A genuinely-unused `export const foo` in `src/utils.ts` and a non-route
        // `export default` in `src/lib/helper.ts` that nothing imports are both
        // still dead.
        let files: Vec<(&str, &str)> = vec![
            ("src/utils.ts", "export const foo = 1;\n"),
            ("src/lib/helper.ts", "export default function helper() {}\n"),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/utils.ts");
        assert_eq!(diags.len(), 1, "unused src/utils.ts export is dead: {diags:?}");
        assert!(diags[0].message.contains("foo"));

        let (_dir, diags) = run_on_project(&files, "src/lib/helper.ts");
        assert_eq!(
            diags.len(),
            1,
            "non-route default export in src/lib/helper.ts is dead: {diags:?}"
        );
        assert!(diags[0].message.contains("default"));
    }

    #[test]
    fn ignores_vue_router_param_parser_export_issue_3383() {
        // Regression for #3383 (vuejs/router) — every `.ts` file under
        // `src/params/` exports a `parser` that Vue Router's file-based routing
        // plugin discovers by file path at build time, never through a static
        // import. With the Vue Router dependency present, the `parser` export is
        // framework-consumed and must not be flagged dead.
        let pkg = r#"{ "dependencies": { "vue-router": "^5.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/params/date.ts",
                "import { defineParamParser } from 'vue-router/experimental';\n\
                 export const parser = defineParamParser({ get: (v) => new Date(v), set: (d) => d.toISOString() });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/params/date.ts");
        assert!(
            diags.is_empty(),
            "Vue Router param parser `parser` is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn ignores_nuxt_server_route_default_export_issue_3314() {
        // Regression for #3314 (nuxt/ui) — Nuxt Nitro's file-system server router
        // consumes the `export default defineEventHandler(...)` of a
        // `server/api/**` module by file path, never through a static import, so
        // the `default` export has no importer yet is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "server/api/completion.post.ts",
                "export default defineEventHandler(async (event) => { return {}; });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "server/api/completion.post.ts");
        assert!(
            diags.is_empty(),
            "Nuxt server route `default` is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn ignores_nuxt_server_middleware_default_export_issue_4494() {
        // Regression for #4494 (sidebase/nuxt-auth) — Nitro's file-system server
        // router registers any `server/middleware/**` module with an
        // `export default defineEventHandler(...)` by file path, never through a
        // static import, so the `default` export has no importer yet is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "server/middleware/auth.ts",
                "export default defineEventHandler(async (event) => { return {}; });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "server/middleware/auth.ts");
        assert!(
            diags.is_empty(),
            "Nuxt server middleware `default` is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_server_middleware_export_without_nuxt_dep_issue_4494() {
        // Negative-space guard for #4494 — the server/middleware exemption is
        // dep-gated. The same `server/middleware/auth.ts` default export in a
        // project with no Nuxt dependency is an ordinary unused export and must
        // still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "server/middleware/auth.ts",
                "export default defineEventHandler(async (event) => { return {}; });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "server/middleware/auth.ts");
        assert_eq!(
            diags.len(),
            1,
            "a server/middleware default export without the Nuxt dep must still be flagged: {diags:?}"
        );
    }

    #[test]
    fn ignores_nuxt_plugin_default_export_issue_4820() {
        // Regression for #4820 (wevm/wagmi) — Nuxt auto-discovers files in the
        // `plugins/` directory and loads their `export default
        // defineNuxtPlugin(...)` by directory convention, never through a static
        // import, so the `default` export has no importer yet is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "plugins/wagmi.ts",
                "export default defineNuxtPlugin((nuxtApp) => { nuxtApp.vueApp.use({}); });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "plugins/wagmi.ts");
        assert!(
            diags.is_empty(),
            "Nuxt plugin `default` is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_plugin_default_export_without_nuxt_dep_issue_4820() {
        // Negative-space guard for #4820 — the `plugins/` exemption is dep-gated.
        // The same `plugins/wagmi.ts` default export in a project with no Nuxt
        // dependency is an ordinary unused export and must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "plugins/wagmi.ts",
                "export default defineNuxtPlugin((nuxtApp) => { nuxtApp.vueApp.use({}); });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "plugins/wagmi.ts");
        assert_eq!(
            diags.len(),
            1,
            "a plugins default export without the Nuxt dep must still be flagged: {diags:?}"
        );
    }

    #[test]
    fn still_flags_named_export_in_nuxt_plugin_file_issue_4820() {
        // Negative-space guard for #4820 — the exemption is scoped to the
        // framework-consumed `default` export. An ordinary named export in a
        // plugin file, with no importer, is genuinely dead and must still fire.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "plugins/wagmi.ts",
                "export default defineNuxtPlugin(() => {});\n\
                 export const helper = () => 1;\n",
            ),
            ("src/util.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "plugins/wagmi.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary named export in a plugin file must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn ignores_nuxt_app_middleware_default_export_issue_6831() {
        // Regression for #6831 (primefaces/primevue) — Nuxt auto-discovers app
        // route middleware in `middleware/` and consumes its `export default
        // defineNuxtRouteMiddleware(...)` by route convention at build time,
        // never through a static import, so the `default` export has no importer
        // yet is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "apps/volt/middleware/route.global.ts",
                "export default defineNuxtRouteMiddleware((to, from) => {});\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "apps/volt/middleware/route.global.ts");
        assert!(
            diags.is_empty(),
            "Nuxt app middleware `default` is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_app_middleware_default_export_without_nuxt_dep_issue_6831() {
        // Negative-space guard for #6831 — the `middleware/` exemption is
        // dep-gated. The same default export in a project with no Nuxt dependency
        // is an ordinary unused export and must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "apps/volt/middleware/route.global.ts",
                "export default defineNuxtRouteMiddleware((to, from) => {});\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "apps/volt/middleware/route.global.ts");
        assert_eq!(
            diags.len(),
            1,
            "a middleware default export without the Nuxt dep must still be flagged: {diags:?}"
        );
    }

    #[test]
    fn still_flags_named_export_in_nuxt_app_middleware_file_issue_6831() {
        // Negative-space guard for #6831 — the exemption is scoped to the
        // framework-consumed `default` export. An ordinary named export in a
        // middleware file, with no importer, is genuinely dead and must still fire.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "apps/volt/middleware/route.global.ts",
                "export default defineNuxtRouteMiddleware(() => {});\n\
                 export const helper = () => 1;\n",
            ),
            ("src/util.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "apps/volt/middleware/route.global.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary named export in a middleware file must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn ignores_vite_fake_server_mock_default_export_issue_4798() {
        // Regression for #4798 (pure-admin/vue-pure-admin) — `vite-plugin-fake-
        // server` glob-discovers every file under `mock/` and registers its
        // `export default defineFakeRoute(...)` as mock API endpoints by directory
        // convention, never through a static import, so the `default` export has
        // no importer yet is live.
        let pkg = r#"{ "dependencies": { "vite-plugin-fake-server": "^2.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "mock/login.ts",
                "import { defineFakeRoute } from 'vite-plugin-fake-server/client';\n\
                 export default defineFakeRoute([{ url: '/api/user/login' }]);\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "mock/login.ts");
        assert!(
            diags.is_empty(),
            "fake-server mock `default` is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_mock_default_export_without_fake_server_dep_issue_4798() {
        // Negative-space guard for #4798 — the `mock/` exemption is dep-gated. The
        // same `mock/login.ts` default export in a project with no
        // `vite-plugin-fake-server` dependency is an ordinary unused export and
        // must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "mock/login.ts",
                "export default [{ url: '/api/user/login' }];\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "mock/login.ts");
        assert_eq!(
            diags.len(),
            1,
            "a mock default export without the fake-server dep must still be flagged: {diags:?}"
        );
    }

    #[test]
    fn still_flags_named_export_in_fake_server_mock_file_issue_4798() {
        // Negative-space guard for #4798 — the exemption is scoped to the
        // framework-consumed `default` export. An ordinary named export in a mock
        // file, with no importer, is genuinely dead and must still fire.
        let pkg = r#"{ "dependencies": { "vite-plugin-fake-server": "^2.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "mock/login.ts",
                "export default defineFakeRoute([]);\n\
                 export const helper = () => 1;\n",
            ),
            ("src/util.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "mock/login.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary named export in a mock file must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn ignores_nuxt_auto_imported_composable_issue_3314() {
        // Regression for #3314 (nuxt/ui) — Nuxt auto-imports every export of a
        // file under a `composables/` directory across the app, so the named
        // export has no importer yet is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "app/composables/useHeader.ts",
                "export function useHeader() { return {}; }\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "app/composables/useHeader.ts");
        assert!(
            diags.is_empty(),
            "Nuxt auto-imported composable export is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn ignores_nuxt_server_utils_auto_imported_export_issue_4482() {
        // Regression for #4482 (sidebase/nuxt-auth) — Nitro auto-imports every
        // export of a file under a `server/utils/` directory into all server
        // route handlers, so the named export has no static importer yet is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "server/utils/session.ts",
                "export function getUser() { return {}; }\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "server/utils/session.ts");
        assert!(
            diags.is_empty(),
            "Nuxt server/utils auto-imported export is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_server_utils_export_without_nuxt_dep_issue_4482() {
        // Negative-space guard for #4482 — the server/utils exemption is dep-gated.
        // The same `server/utils/session.ts` named export in a project with no
        // Nuxt dependency is an ordinary unused export and must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "server/utils/session.ts",
                "export function getUser() { return {}; }\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "server/utils/session.ts");
        assert_eq!(
            diags.len(),
            1,
            "a server/utils export without the Nuxt dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("getUser"));
    }

    #[test]
    fn ignores_nuxt_app_utils_auto_imported_export_issue_4673() {
        // Regression for #4673 (nuxt/nuxt.com) — Nuxt auto-imports every named
        // export of a file under a (client-side) `utils/` directory across the
        // app, including Nuxt 4's `app/utils/`. The export is referenced in a
        // `.vue` template without an `import`, so it has no static importer yet
        // is live.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "app/utils/url.ts",
                "export function getDomain(url: string): string { return url; }\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "app/utils/url.ts");
        assert!(
            diags.is_empty(),
            "Nuxt app/utils auto-imported export is framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_utils_export_without_nuxt_dep_issue_4673() {
        // Negative-space guard for #4673 — the utils exemption is dep-gated. The
        // same `app/utils/url.ts` named export in a project with no Nuxt
        // dependency is an ordinary unused export and must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "app/utils/url.ts",
                "export function getDomain(url: string): string { return url; }\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "app/utils/url.ts");
        assert_eq!(
            diags.len(),
            1,
            "a utils export without the Nuxt dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("getDomain"));
    }

    #[test]
    fn still_flags_unused_export_outside_nuxt_conventions_issue_3314() {
        // Negative-space guard for #3314 — the Nuxt exemptions are scoped to the
        // `server/api`/`server/routes` and `composables/` conventions. A
        // genuinely-unused export in an ordinary path of the same Nuxt project,
        // never imported, is still dead and must fire.
        let pkg = r#"{ "dependencies": { "nuxt": "^3.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/unused.ts", "export function helper() { return 1; }\n"),
            ("src/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/lib/unused.ts");
        assert_eq!(
            diags.len(),
            1,
            "an unused export outside Nuxt conventions must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn still_flags_composable_export_without_nuxt_dep_issue_3314() {
        // Negative-space guard for #3314 — the composables exemption is dep-gated.
        // The same `composables/useHeader.ts` named export in a project with no
        // Nuxt dependency is an ordinary unused export and must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "app/composables/useHeader.ts",
                "export function useHeader() { return {}; }\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "app/composables/useHeader.ts");
        assert_eq!(
            diags.len(),
            1,
            "a composable export without the Nuxt dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("useHeader"));
    }

    #[test]
    fn ignores_unplugin_auto_imported_composable_issue_4462() {
        // Regression for #4462 (antfu/vitesse) — a plain Vite project using
        // `unplugin-auto-import` auto-imports every export of a file under a
        // `composables/` directory across the app, so the named export has no
        // static importer yet is live. The plugin is a devDependency and there is
        // no Nuxt dependency.
        let pkg = r#"{ "devDependencies": { "unplugin-auto-import": "^0.17.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/composables/dark.ts",
                "export const toggleDark = () => {};\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "src/composables/dark.ts");
        assert!(
            diags.is_empty(),
            "unplugin-auto-import composable export is auto-imported: {diags:?}"
        );
    }

    #[test]
    fn still_flags_composable_export_without_auto_import_dep_issue_4462() {
        // Negative-space guard for #4462 — the composables exemption is dep-gated.
        // The same `src/composables/dark.ts` named export in a project with
        // neither Nuxt nor `unplugin-auto-import` is an ordinary unused export and
        // must still be flagged.
        let pkg = r#"{ "devDependencies": { "vite": "^5.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/composables/dark.ts",
                "export const toggleDark = () => {};\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "src/composables/dark.ts");
        assert_eq!(
            diags.len(),
            1,
            "a composable export without an auto-import dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("toggleDark"));
    }

    #[test]
    fn ignores_quasar_ssr_server_entry_exports_issue_4711() {
        // Regression for #4711 (quasarframework/quasar) — the Quasar CLI reads
        // `src-ssr/server.js`'s named exports (`create`, `listen`, `close`, …) by
        // convention to drive the SSR server lifecycle at runtime, never through a
        // static import, so every export has no importer yet is live.
        let pkg = r#"{ "dependencies": { "quasar": "^2.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src-ssr/server.js",
                "export const create = () => {};\n\
                 export const listen = () => {};\n\
                 export const close = () => {};\n\
                 export const serveStaticContent = () => {};\n\
                 export const injectDevMiddleware = () => {};\n\
                 export const renderPreloadTag = () => {};\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src-ssr/server.js");
        assert!(
            diags.is_empty(),
            "Quasar SSR server entry exports are framework-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_server_entry_without_quasar_dep_issue_4711() {
        // Negative-space guard for #4711 — the exemption is dep-gated. The same
        // `src-ssr/server.js` named export in a project with no `quasar`
        // dependency is an ordinary unused export and must still be flagged.
        // `lodash` (not Express, whose own entry-file convention already covers
        // `server.js`) isolates the gate to the Quasar dependency.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src-ssr/server.js",
                "export const create = () => {};\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src-ssr/server.js");
        assert_eq!(
            diags.len(),
            1,
            "a server entry export without the Quasar dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("create"));
    }

    #[test]
    fn ignores_nuxt_mcp_toolkit_default_exports_issue_5121() {
        // Regression for #5121 (nuxt/ui) — the `@nuxtjs/mcp-toolkit` Nuxt module
        // auto-discovers and registers every module under
        // `server/mcp/{tools,resources,prompts}/` by file-system convention and
        // invokes its `export default defineMcp{Tool,Resource,Prompt}(...)` at
        // runtime, never through a static import, so the default export has no
        // importer yet is live.
        let pkg = r#"{ "dependencies": { "@nuxtjs/mcp-toolkit": "^0.17.2", "nuxt": "^4.4.8" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "docs/server/mcp/tools/get-component.ts",
                "export default defineMcpTool({\n  description: 'x',\n  async handler() {}\n});\n",
            ),
            (
                "docs/server/mcp/resources/components.ts",
                "export default defineMcpResource({ uri: 'x' });\n",
            ),
            (
                "docs/server/mcp/prompts/find-component-for-usecase.ts",
                "export default defineMcpPrompt({ name: 'x' });\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        for target in [
            "docs/server/mcp/tools/get-component.ts",
            "docs/server/mcp/resources/components.ts",
            "docs/server/mcp/prompts/find-component-for-usecase.ts",
        ] {
            let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, target);
            assert!(
                diags.is_empty(),
                "Nuxt MCP toolkit default export is framework-consumed ({target}): {diags:?}"
            );
        }
    }

    #[test]
    fn still_flags_mcp_default_export_without_toolkit_dep_issue_5121() {
        // Negative-space guard for #5121 — the exemption is dep-gated. The same
        // `server/mcp/tools/x.ts` default export in a project without the
        // `@nuxtjs/mcp-toolkit` dependency is an ordinary unused export and must
        // still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "server/mcp/tools/get-component.ts",
                "export default { description: 'x' };\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "server/mcp/tools/get-component.ts");
        assert_eq!(
            diags.len(),
            1,
            "an MCP default export without the toolkit dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("default"));
    }

    #[test]
    fn still_flags_parser_export_without_vue_router_dep_issue_3383() {
        // Negative-space guard for #3383 — the exemption is dep-gated. The same
        // `parser` export in a `src/params/` file of a project with no Vue Router
        // dependency is an ordinary unused export and must still be flagged.
        let pkg = r#"{ "dependencies": { "lodash": "^4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/params/date.ts",
                "export const parser = (v) => new Date(v);\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/params/date.ts");
        assert_eq!(
            diags.len(),
            1,
            "a `parser` export without the Vue Router dep must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("parser"));
    }

    #[test]
    fn still_flags_parser_export_outside_params_dir_issue_3383() {
        // Negative-space guard for #3383 — the exemption is scoped to the
        // `params/` directory convention. A `parser` export in an ordinary module
        // of a Vue Router project, with no importer, is genuinely dead and must
        // still be flagged.
        let pkg = r#"{ "dependencies": { "vue-router": "^5.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/lib/format.ts",
                "export const parser = (v) => new Date(v);\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/lib/format.ts");
        assert_eq!(
            diags.len(),
            1,
            "a `parser` export outside `params/` must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("parser"));
    }

    #[test]
    fn ignores_vitest_global_setup_exports_issue_1550() {
        // Regression for #1550 — a Vitest `globalSetup` module's `setup`/`teardown`
        // exports are invoked by the Vitest runtime by name (configured via
        // `test.globalSetup`), never through a static import, so they have no
        // importer yet are live framework entry points.
        let pkg = r#"{ "devDependencies": { "vitest": "^1.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "vitest.config.ts",
                "export default { test: { globalSetup: './global-setup.ts' } };\n",
            ),
            (
                "global-setup.ts",
                "export function setup() {}\nexport function teardown() {}\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "global-setup.ts");
        assert!(
            diags.is_empty(),
            "Vitest globalSetup `setup`/`teardown` are runtime-consumed: {diags:?}"
        );
    }

    #[test]
    fn still_flags_setup_export_in_non_global_setup_module_issue_1550() {
        // Negative-space guard for #1550 — `setup` is a common generic name. A
        // `setup` export from an ordinary module that no Vitest config references
        // as `globalSetup`, with no importer, is genuinely dead and must still
        // fire: the exemption is scoped to config-referenced globalSetup modules.
        let pkg = r#"{ "devDependencies": { "vitest": "^1.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "vitest.config.ts",
                "export default { test: { globalSetup: './global-setup.ts' } };\n",
            ),
            ("global-setup.ts", "export function setup() {}\n"),
            ("src/lib/helpers.ts", "export function setup() {}\n"),
            ("src/lib/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/lib/helpers.ts");
        assert_eq!(
            diags.len(),
            1,
            "a `setup` export in a non-globalSetup module must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("setup"));
    }

    #[test]
    fn ignores_mdx_components_use_mdx_components_export_issue_4391() {
        // Regression for #4391 (t3-env, better-auth docs) — `@next/mdx` requires a
        // `mdx-components.tsx` file exporting `useMDXComponents`, which it discovers
        // by filename at build time. There is no static importer, so the export must
        // not be flagged dead.
        let files: Vec<(&str, &str)> = vec![
            (
                "mdx-components.tsx",
                "export function useMDXComponents(components) { return components; }\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "mdx-components.tsx");
        assert!(
            diags.is_empty(),
            "`useMDXComponents` in `mdx-components.tsx` is consumed by @next/mdx: {diags:?}"
        );
    }

    #[test]
    fn still_flags_other_dead_export_in_mdx_components_file_issue_4391() {
        // Negative-space guard for #4391 — the exemption is scoped to the
        // `useMDXComponents` export. An ordinary unused export in
        // `mdx-components.tsx`, with no importer, is genuinely dead and must fire.
        let files: Vec<(&str, &str)> = vec![
            (
                "mdx-components.tsx",
                "export function useMDXComponents(components) { return components; }\n\
                 export function unusedHelper() {}\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "mdx-components.tsx");
        assert_eq!(
            diags.len(),
            1,
            "a non-`useMDXComponents` unused export in `mdx-components.tsx` is dead: {diags:?}"
        );
        assert!(diags[0].message.contains("unusedHelper"));
    }

    #[test]
    fn still_flags_use_mdx_components_in_non_mdx_components_file_issue_4391() {
        // Negative-space guard for #4391 — the filename gate is required. A
        // `useMDXComponents` export from a file that is NOT `mdx-components.*`, with
        // no importer, is genuinely dead and must still fire.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/utils.tsx",
                "export function useMDXComponents() {}\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/utils.tsx");
        assert_eq!(
            diags.len(),
            1,
            "`useMDXComponents` outside an `mdx-components.*` file is dead: {diags:?}"
        );
        assert!(diags[0].message.contains("useMDXComponents"));
    }

    #[test]
    fn ignores_cloudflare_worker_default_fetch_handler_issue_1561() {
        // Regression for #1561 (prisma bundle-size workers) — a Cloudflare Worker
        // module-format entry exports `default` an object with a `fetch` handler.
        // The Workers runtime resolves the entry from `wrangler.toml` and invokes
        // `fetch` by name; no JavaScript file imports it, so the default export
        // looks dead. It is a framework magic export — never flag it. The file is
        // a nested `index.js` (not at project root), so the root-entry bail-out
        // does not apply; the export-shape detection is what protects it.
        let files: Vec<(&str, &str)> = vec![
            (
                "packages/da-workers-pg/index.js",
                "import { PrismaPg } from '@prisma/adapter-pg';\n\
                 import { PrismaClient } from './client/edge';\n\
                 export default {\n\
                   async fetch(request, env) {\n\
                     const adapter = new PrismaPg({ connectionString: env.DATABASE_URL });\n\
                     const prisma = new PrismaClient({ adapter });\n\
                     const users = await prisma.user.findMany();\n\
                     return new Response(JSON.stringify(users));\n\
                   },\n\
                 };\n",
            ),
            ("packages/util.js", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "packages/da-workers-pg/index.js");
        assert!(
            diags.is_empty(),
            "Cloudflare Worker default-object fetch handler is runtime-consumed: {diags:?}"
        );
    }

    #[test]
    fn ignores_cloudflare_worker_scheduled_and_separately_exported_handler_issue_1561() {
        // #1561 coverage — the shape also matches a default object with shorthand
        // lifecycle handlers (`{ fetch, scheduled }`), and once a module is
        // recognized as a Worker entry its separately-exported handler functions
        // (`export async function scheduled`) are exempt too: the runtime may
        // invoke those by name as well.
        let files: Vec<(&str, &str)> = vec![
            (
                "workers/cron.ts",
                "export default { fetch, scheduled };\n\
                 export async function fetch(req) { return new Response('ok'); }\n\
                 export async function scheduled(event, env, ctx) {}\n",
            ),
            ("workers/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "workers/cron.ts");
        assert!(
            diags.is_empty(),
            "Worker entry default object + separately-exported handlers are live: {diags:?}"
        );
    }

    #[test]
    fn still_flags_ordinary_default_object_without_worker_handler_issue_1561() {
        // Negative-space guard for #1561 — the exemption is keyed on the Worker
        // export *shape* (default object with a lifecycle handler). An ordinary
        // `export default {}` with no `fetch`/`scheduled`/… handler, never
        // imported, is genuinely dead and must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/config.ts",
                "export default { name: 'app', version: 1 };\n",
            ),
            ("src/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/config.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary unused default object with no handler must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("default"));
    }

    #[test]
    fn still_flags_named_export_in_cloudflare_worker_entry_issue_1561() {
        // Negative-space guard for #1561 — only the `default` export and the
        // lifecycle-handler names are runtime-consumed. An ordinary named export
        // in a Worker entry module, with no importer, is genuinely dead and must
        // still be flagged: the exemption is scoped to the handler names.
        let files: Vec<(&str, &str)> = vec![
            (
                "workers/api.ts",
                "export default { async fetch(req) { return new Response('ok'); } };\n\
                 export const unusedHelper = () => 1;\n",
            ),
            ("workers/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "workers/api.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary named export in a Worker entry must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("unusedHelper"));
    }

    #[test]
    fn ignores_oxlint_plugin_default_export_issue_1557() {
        // Regression for #1557 (remix oxlint-plugins) — an OXLint custom plugin
        // imports `definePlugin` from `@oxlint/plugins` and `export default`s a
        // `definePlugin(...)` call. OXLint resolves plugin modules from its
        // config and loads the default export by itself; no JavaScript file
        // imports it, so the default export looks dead. The import-source +
        // call-shape detection is what protects it.
        let files: Vec<(&str, &str)> = vec![
            (
                "scripts/oxlint-plugins/interface-pascal-case-plugin.ts",
                "import { definePlugin, defineRule } from '@oxlint/plugins';\n\
                 export default definePlugin({\n\
                   name: 'interface-pascal-case',\n\
                   rules: {\n\
                     'interface-pascal-case': defineRule({ create() { return {}; } }),\n\
                   },\n\
                 });\n",
            ),
            ("scripts/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) =
            run_on_project(&files, "scripts/oxlint-plugins/interface-pascal-case-plugin.ts");
        assert!(
            diags.is_empty(),
            "OXLint plugin default export is loaded by the linter config at runtime: {diags:?}"
        );
    }

    #[test]
    fn still_flags_ordinary_default_export_without_define_plugin_issue_1557() {
        // Negative-space guard for #1557 — the exemption is keyed on the OXLint
        // plugin shape. An ordinary `export default {}` with no `definePlugin`
        // call and no `@oxlint/plugins` import, never imported, is genuinely dead
        // and must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            ("src/config.ts", "export default { name: 'app' };\n"),
            ("src/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/config.ts");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary unused default export must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("default"));
    }

    #[test]
    fn still_flags_define_plugin_default_without_oxlint_import_issue_1557() {
        // Negative-space guard for #1557 — both signals are required. A
        // `export default definePlugin(...)` whose `definePlugin` does NOT come
        // from `@oxlint/plugins` (here a local helper) is not the OXLint plugin
        // shape, so an unimported default export must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/widget.ts",
                "import { definePlugin } from './local-helpers';\n\
                 export default definePlugin({ name: 'widget' });\n",
            ),
            (
                "src/local-helpers.ts",
                "export function definePlugin(x) { return x; }\ndefinePlugin;\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/widget.ts");
        assert_eq!(
            diags.len(),
            1,
            "a definePlugin default export without the @oxlint/plugins import must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("default"));
    }

    #[test]
    fn ignores_k6_script_magic_exports_issue_1530() {
        // Regression for #1530 (Grafana loadtest) — a k6 load-test script imports
        // from the `k6` runtime module and `export default`s its entry function.
        // The k6 CLI reads the `options` export and invokes
        // `default`/`setup`/`teardown` by name, never through a static import, so
        // those exports look dead. The import-source + export-default shape is what
        // protects them.
        let files: Vec<(&str, &str)> = vec![
            (
                "loadtest/script.ts",
                "import { sleep, check } from 'k6';\n\
                 import http from 'k6/http';\n\
                 export let options = { vus: 10, duration: '30s' };\n\
                 export const setup = () => {};\n\
                 export default (data) => { http.get('x'); sleep(1); };\n\
                 export const teardown = (data) => {};\n",
            ),
            ("loadtest/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "loadtest/script.ts");
        assert!(
            diags.is_empty(),
            "k6 script exports (options/setup/teardown/default) are consumed by the k6 runtime: {diags:?}"
        );
    }

    #[test]
    fn still_flags_options_export_in_non_k6_module_issue_1530() {
        // Negative-space guard for #1530 — the exemption is keyed on the k6 script
        // shape (a `k6`/`k6/*` import). An `export const options` in an ordinary
        // module with no k6 import, never imported, is genuinely dead and must
        // still be flagged.
        let files: Vec<(&str, &str)> = vec![
            ("src/config.ts", "export const options = { vus: 10 };\n"),
            ("src/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/config.ts");
        assert_eq!(
            diags.len(),
            1,
            "an `options` export in a non-k6 module must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("options"));
    }

    #[test]
    fn still_flags_k6_named_exports_without_default_issue_1530() {
        // Negative-space guard for #1530 — both signals are required. A module that
        // imports from `k6` but has no `export default` is not a k6 script shape, so
        // an unimported `options`/`setup` export must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/helpers.ts",
                "import { sleep } from 'k6';\n\
                 export const options = { vus: 1 };\n",
            ),
            ("src/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/helpers.ts");
        assert_eq!(
            diags.len(),
            1,
            "a k6-importing module without an export default is not a k6 script — its unused `options` export must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("options"));
    }

    #[test]
    fn ignores_convex_function_and_schema_exports_issue_1559() {
        // Regression for #1559 — Convex backend modules import their wrappers from
        // `convex/server` and export `query`/`mutation` calls (named, arbitrary
        // names) plus a `defineSchema(...)` default in `schema.ts`. The Convex
        // deployment registers each by path and the generated `api.*` types call
        // them, never through a static import, so they look dead. The
        // import-source + wrapper-call shape is what protects them.
        let files: Vec<(&str, &str)> = vec![
            (
                "convex/myFunctions.ts",
                "import { query, mutation } from 'convex/server';\n\
                 export const listNumbers = query({\n\
                   args: { count: v.number() },\n\
                   handler: async (ctx, args) => { return []; },\n\
                 });\n\
                 export const addNumber = mutation({\n\
                   args: { value: v.number() },\n\
                   handler: async (ctx, args) => {},\n\
                 });\n",
            ),
            (
                "convex/schema.ts",
                "import { defineSchema, defineTable } from 'convex/server';\n\
                 export default defineSchema({\n\
                   numbers: defineTable({ value: v.number(), userId: v.string() }),\n\
                 });\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "convex/myFunctions.ts");
        assert!(
            diags.is_empty(),
            "Convex query/mutation exports are deployment-consumed: {diags:?}"
        );
        let (_dir, diags) = run_on_project(&files, "convex/schema.ts");
        assert!(
            diags.is_empty(),
            "Convex defineSchema default export is consumed by codegen: {diags:?}"
        );
    }

    #[test]
    fn still_flags_query_export_without_convex_import_issue_1559() {
        // Negative-space guard for #1559 — both signals are required. A module with
        // `export const x = query({...})` whose `query` is a local helper, not from
        // `convex/server`, is not a Convex module, so an unimported export must
        // still be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/data.ts",
                "import { query } from './local-query';\n\
                 export const listNumbers = query({ count: 1 });\n",
            ),
            (
                "src/local-query.ts",
                "export function query(x) { return x; }\nquery;\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/data.ts");
        assert_eq!(
            diags.len(),
            1,
            "a query() export without the convex/server import must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("listNumbers"));
    }

    #[test]
    fn still_flags_plain_export_in_convex_module_issue_1559() {
        // Negative-space guard for #1559 — the exemption is scoped to the
        // wrapper-call exports. A plain `export const helper = 5` in a genuine
        // Convex module (not a `query`/`mutation`/`action` call) is not
        // deployment-consumed, so an unimported plain export must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "convex/myFunctions.ts",
                "import { query } from 'convex/server';\n\
                 export const listNumbers = query({ handler: async () => [] });\n\
                 export const helper = 5;\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "convex/myFunctions.ts");
        assert_eq!(
            diags.len(),
            1,
            "a plain non-wrapper export in a Convex module must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn flags_ordinary_dead_export_in_gatsby_project_issue_1700() {
        // Negative-space guard for #1700 — a genuinely unused export in an
        // ordinary source file (not a Gatsby entry/page) is still flagged even
        // when the project is detected as Gatsby.
        let pkg = r#"{ "dependencies": { "gatsby": "5.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/tax.js", "export function computeTax() { return 0; }\n"),
            ("src/lib/other.js", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/lib/tax.js");
        assert_eq!(
            diags.len(),
            1,
            "an ordinary unused export must still be flagged in a Gatsby project: {diags:?}"
        );
        assert!(diags[0].message.contains("computeTax"));
    }

    #[test]
    fn still_flags_on_request_export_in_non_astro_project_issue_1807() {
        // Negative-space guard for #1807 — the Astro middleware exemption is gated
        // on the `astro` dependency. The same `onRequest` shape in a `middleware.ts`
        // of a non-Astro project, with no importer, is genuinely dead and fires.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/middleware.ts",
                "export const onRequest = (context, next) => next();\n",
            ),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/middleware.ts");
        assert_eq!(
            diags.len(),
            1,
            "an `onRequest` export in a non-Astro project must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("onRequest"));
    }

    #[test]
    fn still_flags_get_export_in_non_page_astro_module_issue_1807() {
        // Negative-space guard for #1807 — the HTTP-handler exemption is scoped to
        // `/pages/` files. A `GET` export from an ordinary module (not under
        // `src/pages/`) in an Astro project, with no importer, is genuinely dead.
        let pkg = r#"{ "dependencies": { "astro": "4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/http.ts", "export function GET() { return 0; }\n"),
            ("src/lib/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/lib/http.ts");
        assert_eq!(
            diags.len(),
            1,
            "a `GET` export in a non-page module must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("GET"));
    }

    #[test]
    fn still_flags_ordinary_export_in_astro_page_file_issue_1807() {
        // Negative-space guard for #1807 — the page exemption is scoped to Astro's
        // reserved names. An ordinary `helper` export in the same page file, with
        // no importer, is genuinely dead and must still be flagged.
        let pkg = r#"{ "dependencies": { "astro": "4.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/pages/blog/[slug].ts",
                "export async function getStaticPaths() { return []; }\n\
                 export const helper = () => 1;\n",
            ),
            ("src/util.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg_and_entrypoints(
            pkg,
            vec!["src/util.ts".to_string()],
            &files,
            "src/pages/blog/[slug].ts",
        );
        assert_eq!(
            diags.len(),
            1,
            "an ordinary unused export in an Astro page file must still be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("helper"));
    }

    #[test]
    fn ignores_module_consumed_via_namespace_import() {
        // When `import * as ns from './m'` exists, individual symbol usages
        // are intentionally not linked; flagging every export would be noise.
        let files: Vec<(&str, &str)> = vec![
            ("m.ts", "export const a = 1; export const b = 2;"),
            ("app.ts", "import * as ns from './m';"),
        ];
        let (_dir, diags) = run_on_project(&files, "m.ts");
        assert!(
            diags.is_empty(),
            "namespace importer suppresses dead-export"
        );
    }

    #[test]
    fn no_fp_for_symbol_used_via_reexport_without_import_issue_3277() {
        // Regression for #3277: `entrypoints.ts` exports `generateEntrypoints`;
        // `entrypoints.js` re-exports it in place — `export { … } from
        // './entrypoints.ts'` with NO matching import statement; a consumer
        // imports it through the `.js` barrel. The usage chain is real, so the
        // origin export must not be flagged dead.
        let files: Vec<(&str, &str)> = vec![
            (
                "scripts/entrypoints.ts",
                "export type PackageJson = { name: string };\n\
                 export async function generateEntrypoints(inputs: string[]) { return inputs; }\n",
            ),
            (
                "scripts/entrypoints.js",
                "export { generateEntrypoints, PackageJson } from './entrypoints.ts';\n",
            ),
            (
                "packages/a/build.ts",
                "import { generateEntrypoints, PackageJson } from '../../scripts/entrypoints.js';\n\
                 const p: PackageJson = { name: 'x' };\n\
                 generateEntrypoints([]);\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "scripts/entrypoints.ts");
        assert!(
            diags.is_empty(),
            "symbols re-exported in place (no import) and consumed downstream must not be flagged: {diags:?}"
        );
    }

    #[test]
    fn still_flags_orphan_beside_reexported_symbol_issue_3277() {
        // Negative-space guard for #3277: a genuinely dead `orphan` export
        // sitting next to a re-exported (and consumed) symbol stays flagged.
        // The re-export-without-import propagation must not blanket-exempt the
        // origin file.
        let files: Vec<(&str, &str)> = vec![
            (
                "scripts/entrypoints.ts",
                "export function generateEntrypoints() {}\n\
                 export const orphan = 1;\n",
            ),
            (
                "scripts/entrypoints.js",
                "export { generateEntrypoints } from './entrypoints.ts';\n",
            ),
            (
                "packages/a/build.ts",
                "import { generateEntrypoints } from '../../scripts/entrypoints.js';\n\
                 generateEntrypoints();\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "scripts/entrypoints.ts");
        assert_eq!(
            diags.len(),
            1,
            "only the unused `orphan` export must be flagged: {diags:?}"
        );
        assert!(diags[0].message.contains("orphan"));
    }

    #[test]
    fn flags_multiple_dead_exports_independently() {
        let files: Vec<(&str, &str)> = vec![
            ("m.ts", "export const a = 1;\nexport const b = 2;"),
            ("app.ts", "import { a } from './m';"),
        ];
        let (_dir, diags) = run_on_project(&files, "m.ts");
        assert_eq!(diags.len(), 1, "only `b` should be flagged");
        assert!(diags[0].message.contains('b'));
    }

    #[test]
    fn ignores_components_ui_directory() {
        // shadcn convention: drop-in components installed before any importer
        // exists must not be flagged.
        let files: Vec<(&str, &str)> = vec![
            ("components/ui/button.tsx", "export function Button() {}"),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "components/ui/button.tsx");
        assert!(
            diags.is_empty(),
            "components/ui/* should be skipped: {diags:?}"
        );
    }

    #[test]
    fn ignores_src_components_ui_directory() {
        let files: Vec<(&str, &str)> = vec![
            ("src/components/ui/card.tsx", "export function Card() {}"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/components/ui/card.tsx");
        assert!(
            diags.is_empty(),
            "src/components/ui/* should be skipped: {diags:?}"
        );
    }

    #[test]
    fn ignores_lib_ui_directory() {
        let files: Vec<(&str, &str)> = vec![
            ("lib/ui/avatar.tsx", "export function Avatar() {}"),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "lib/ui/avatar.tsx");
        assert!(diags.is_empty(), "lib/ui/* should be skipped: {diags:?}");
    }

    #[test]
    fn ignores_generated_files() {
        let files: Vec<(&str, &str)> = vec![
            (
                "schema.ts",
                "// @generated by codegen. do not edit.\nexport const TableA = {};",
            ),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "schema.ts");
        assert!(
            diags.is_empty(),
            "@generated files should be skipped: {diags:?}"
        );
    }

    #[test]
    fn ignores_block_comment_generated_marker() {
        let files: Vec<(&str, &str)> = vec![
            ("schema.ts", "/* @generated */\nexport const Settings = {};"),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "schema.ts");
        assert!(
            diags.is_empty(),
            "/* @generated */ should be skipped: {diags:?}"
        );
    }

    #[test]
    fn no_crash_on_multibyte_generated_scan() {
        let files: Vec<(&str, &str)> = vec![
            ("tax.ts", "// مثال عربي\nexport function computeTax() {}"),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "tax.ts");
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn still_flags_components_outside_ui_dir() {
        let files: Vec<(&str, &str)> = vec![
            (
                "components/feature/header.tsx",
                "export function Header() {}",
            ),
            ("app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "components/feature/header.tsx");
        assert_eq!(
            diags.len(),
            1,
            "components/<feature>/ should still be flagged"
        );
    }

    #[test]
    fn skips_type_used_in_exported_function_signature() {
        // Regression for #100 — `FormServerErrorTarget` parameterizes
        // `applyProblemErrorToForm`'s second argument. Callers pass an
        // object literal into the function and never import the type by
        // name, so the import index sees zero usages. The type IS still
        // consumed structurally; dead-export must keep quiet.
        let files: Vec<(&str, &str)> = vec![
            (
                "form-server-errors.ts",
                "export type FormServerErrorTarget = { field: string };\n\
                 export function applyProblemErrorToForm(error: Error, target: FormServerErrorTarget): void {}\n",
            ),
            (
                "app.ts",
                "import { applyProblemErrorToForm } from './form-server-errors';\n\
                 applyProblemErrorToForm(new Error('x'), { field: 'email' });\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "form-server-errors.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("FormServerErrorTarget")),
            "type used structurally by an exported function must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_type_not_referenced_by_any_export() {
        // Sibling guard for #100 — a truly orphan type with no importer
        // and no in-file consumer must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            ("types.ts", "export type Orphan = { a: number };\n"),
            ("other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "types.ts");
        assert_eq!(diags.len(), 1, "orphan type should still be flagged");
        assert!(diags[0].message.contains("Orphan"));
    }

    #[test]
    fn still_flags_type_only_referenced_in_function_body() {
        // Regression — a type that appears only as a cast (`as MyType`) inside
        // a function body, not in the function's signature, must still be
        // flagged as dead. Previously `collect_type_identifiers` walked all
        // descendants including `statement_block`, which caused the body cast
        // to silently suppress the diagnostic.
        let files: Vec<(&str, &str)> = vec![
            (
                "casts.ts",
                "export type BodyOnly = { x: number };\n\
                 export function doStuff() {\n\
                   const v = {} as BodyOnly;\n\
                   return v;\n\
                 }\n",
            ),
            ("other.ts", "import { doStuff } from './casts';\ndoStuff();\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "casts.ts");
        assert!(
            diags.iter().any(|d| d.message.contains("BodyOnly")),
            "type only cast inside body should still be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn skips_schema_reused_via_extend_in_same_file() {
        // Regression for #95 — `TeamCentralCodeSchema` is consumed in-file by
        // `TeamCentralCodeSchema.extend(...)` and `z.infer<typeof TeamCentralCodeSchema>`.
        // Only the derived schema is imported elsewhere; dead-export must not
        // flag the base.
        let files: Vec<(&str, &str)> = vec![
            (
                "schemas.ts",
                "import { z } from 'zod';\n\
                 export const TeamCentralCodeSchema = z.object({ code: z.string() });\n\
                 export type TeamCentralCode = z.infer<typeof TeamCentralCodeSchema>;\n\
                 export const TeamCentralCodeWithCentraleResponseSchema = TeamCentralCodeSchema.extend({ extra: z.string() });\n\
                 export type TeamCentralCodeWithCentraleResponse = z.infer<typeof TeamCentralCodeWithCentraleResponseSchema>;\n",
            ),
            (
                "app.ts",
                "import { TeamCentralCodeWithCentraleResponseSchema } from './schemas';\n\
                 TeamCentralCodeWithCentraleResponseSchema.parse({});\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "schemas.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("TeamCentralCodeSchema")),
            "base schema reused in-file via .extend / z.infer<typeof> must not be flagged, got: {diags:?}"
        );
        assert!(
            diags.iter().all(|d| !d.message.contains("TeamCentralCode\"")),
            "base type reused in-file must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_export_only_re_exported_via_alias() {
        // Regression — `export { Foo as Bar }` used to inflate `Foo`'s
        // in-file reference count to 2, silencing dead-export even when
        // neither `Foo` nor `Bar` is imported by any other file.
        let files: Vec<(&str, &str)> = vec![
            (
                "reexport.ts",
                "export const Foo = 1;\nexport { Foo as Bar };\n",
            ),
            ("other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "reexport.ts");
        let names: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert!(
            diags.iter().any(|d| d.message.contains("`Foo`")),
            "Foo is never imported — should be flagged, got: {names:?}"
        );
        assert!(
            diags.iter().any(|d| d.message.contains("`Bar`")),
            "Bar is never imported — should be flagged, got: {names:?}"
        );
    }

    #[test]
    fn ignores_tanstack_router_non_lazy_route_file_with_dollar_params() {
        // Regression for #382 — `users.$userId.tsx` in a `/routes/` directory
        // is a TanStack Router file-based route. Its `Route` export is a magic
        // export consumed by the router tree, not imported by application
        // files. dead-export must not fire.
        let pkg = r#"{ "dependencies": { "@tanstack/react-router": "1.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/app/routes/users.$userId.tsx",
                "export const Route = createLazyFileRoute('/users/$userId')({});",
            ),
            (
                "src/generated/routeTree.ts",
                "// @generated by @tanstack/router-cli\nexport const routeTree = {};",
            ),
            (
                "src/app/routes/-users.$userId.test.tsx",
                "import { UsersUserIdRoute } from '../../generated/routeTree';\nconst r = UsersUserIdRoute;",
            ),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(pkg),
            &files,
            "src/app/routes/users.$userId.tsx",
        );
        assert!(
            diags.is_empty(),
            "route file in /routes/ is a framework entry — dead-export must not fire: {diags:?}"
        );
    }

    #[test]
    fn ignores_tanstack_start_router_factory_export_issue_495() {
        // Regression for #495 — TanStack Start's `getRouter`/`createRouter`
        // factory in `router.tsx` is consumed only by the gitignored
        // `routeTree.gen.ts` (via `import type { getRouter }` and the
        // `Register` interface). That file is absent from the index, so the
        // export looks dead. It's a framework magic export — never flag it.
        let pkg = r#"{ "dependencies": { "@tanstack/react-start": "1.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/app/router.tsx",
                "export const getRouter = (() => (): Router => buildRouter())();",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/app/router.tsx");
        assert!(
            diags.iter().all(|d| !d.message.contains("getRouter")),
            "TanStack Start router factory must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn ignores_framework_entry_file_names() {
        let files: Vec<(&str, &str)> = vec![
            ("src/routeTree.gen.ts", "export const routeTree = {};"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let pkg = r#"{"dependencies":{"@tanstack/react-router":"1"}}"#;
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/routeTree.gen.ts");
        assert!(
            diags.is_empty(),
            "generated TanStack route tree should be a framework entry point: {diags:?}"
        );
    }

    // Regression tests for issue #446

    #[test]
    fn no_fp_for_factory_in_test_data_dir() {
        // Regression for #1395 — immich's `web/src/test-data/factories/*`
        // factories are imported only from `.spec.ts` files through the
        // SvelteKit `@test-data/*` alias. That alias lives in the generated
        // (gitignored) `.svelte-kit/tsconfig.json`, so the import index can't
        // resolve it and every factory export looks dead. Files under a
        // `test-data/` directory are fixtures consumed from tests — skip them.
        let files: Vec<(&str, &str)> = vec![
            (
                "web/src/test-data/factories/user-factory.ts",
                "export const userFactory = createUserResponseDto();\n\
                 export const userAdminFactory = createUserResponseDto();",
            ),
            (
                // Imports the factory via an unresolvable alias, mirroring the
                // SvelteKit `@test-data/*` setup. The index drops the import,
                // leaving the factory exports with zero recorded usages.
                "web/src/lib/utils.spec.ts",
                "import { userFactory } from '@test-data/factories/user-factory';\nuserFactory;",
            ),
            ("web/src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "web/src/test-data/factories/user-factory.ts");
        assert!(
            diags.is_empty(),
            "factories under test-data/ must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_export_consumed_by_test_file() {
        // Regression for #446 — `renderWithProviders` is exported from a
        // test-helpers file that is NOT itself a test file (no `.test.` in name,
        // not in a `__tests__/` dir). It is imported by test files; dead-export
        // must not fire because test files ARE part of the import graph.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/app/test-helpers/index.ts",
                "export function renderWithProviders() {}",
            ),
            (
                "src/features/user/user.test.ts",
                "import { renderWithProviders } from '../../app/test-helpers';\nrenderWithProviders();",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/app/test-helpers/index.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("renderWithProviders")),
            "test-helper export consumed by test file must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_package_json_script_entry_point() {
        // Regression for #446 — `seedDevData` is exported from a file that is
        // invoked as a CLI entry point via a package.json script
        // (`"seed:dev": "bun run src/db/seed/dev.ts"`). No TS file imports it.
        // The file path matches the script entry point pattern, so dead-export
        // must not fire.
        let pkg = r#"{
            "scripts": {
                "seed:dev": "bun run src/db/seed/dev.ts",
                "delete-user": "bun run src/scripts/deleteUser.ts"
            }
        }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/db/seed/dev.ts",
                "export async function seedDevData(): Promise<void> {}",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/db/seed/dev.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("seedDevData")),
            "CLI entry point export must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_second_package_json_script_entry_point() {
        // Regression for #446 — another script entry point
        let pkg = r#"{
            "scripts": {
                "delete-user": "bun run src/scripts/deleteUser.ts"
            }
        }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/scripts/deleteUser.ts",
                "export async function deleteUser(id: string): Promise<void> {}",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "src/scripts/deleteUser.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("deleteUser")),
            "CLI entry point export must not be flagged, got: {diags:?}"
        );
    }

    // Regression tests for issue #754 — backend dead exports not flagged

    #[test]
    fn flags_dead_export_in_backend_api_schema_when_entrypoints_configured() {
        // Regression for #754 — dead export in src/api/** was silenced by the
        // framework entry-dirs bail-out even though it has zero importers.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/api/features/x/schema/x.ts",
                "export const __DEAD = \"x\";",
            ),
            ("src/api/server.ts", "export const app = {};"),
            ("src/app/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_entrypoints(
            vec!["src/api/server.ts".to_string()],
            &files,
            "src/api/features/x/schema/x.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("__DEAD")),
            "dead export in backend schema must be flagged when entrypoints configured, got: {diags:?}"
        );
    }

    #[test]
    fn flags_dead_export_in_backend_handler_when_entrypoints_configured() {
        let files: Vec<(&str, &str)> = vec![
            (
                "src/api/features/x/list-x.ts",
                "export const __DEAD = \"x\";",
            ),
            ("src/api/server.ts", "export const app = {};"),
            ("src/app/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_entrypoints(
            vec!["src/api/server.ts".to_string()],
            &files,
            "src/api/features/x/list-x.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("__DEAD")),
            "dead export in backend handler must be flagged when entrypoints configured, got: {diags:?}"
        );
    }

    #[test]
    fn does_not_flag_entrypoint_file_itself() {
        // The file listed in entrypoints is the entry — never flagged.
        let files: Vec<(&str, &str)> = vec![
            ("src/api/server.ts", "export const __DEAD = \"x\";"),
            ("src/app/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_entrypoints(
            vec!["src/api/server.ts".to_string()],
            &files,
            "src/api/server.ts",
        );
        assert!(
            diags.is_empty(),
            "entrypoint file itself must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn does_not_flag_backend_export_imported_by_another_file() {
        // A backend export that IS imported — not flagged.
        let files: Vec<(&str, &str)> = vec![
            ("src/api/features/x/schema.ts", "export const UsedSchema = {};"),
            (
                "src/api/features/x/handler.ts",
                "import { UsedSchema } from './schema';",
            ),
            ("src/api/server.ts", "export const app = {};"),
        ];
        let (_dir, diags) = run_on_project_with_entrypoints(
            vec!["src/api/server.ts".to_string()],
            &files,
            "src/api/features/x/schema.ts",
        );
        assert!(
            diags.is_empty(),
            "imported backend export must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn frontend_behavior_unchanged_when_entrypoints_configured() {
        // Frontend dead exports are still flagged when entrypoints is set.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/app/features/x/head.ts",
                "export const __DEAD = \"x\";",
            ),
            ("src/api/server.ts", "export const app = {};"),
            ("src/app/other.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_entrypoints(
            vec!["src/api/server.ts".to_string()],
            &files,
            "src/app/features/x/head.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("__DEAD")),
            "frontend dead export must still be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_yargs_command_module() {
        // Regression for #1417 — redwood's CLI command modules export the
        // yargs command shape (`command`/`description`/`builder`/`handler`).
        // yargs loads these via `commandDir()` / `.command(require(...))`, so
        // there is no static importer; dead-export must not flag them.
        let files: Vec<(&str, &str)> = vec![
            (
                "packages/cli/src/commands/destroy/page/page.js",
                "export const command = 'page <name> [path]'\n\
                 export const description = 'Destroy a page and route component'\n\
                 export const builder = (yargs) => {}\n\
                 export const handler = async ({ name, path }) => {}\n",
            ),
            ("packages/cli/src/index.js", "export const z = 1;"),
        ];
        let (_dir, diags) =
            run_on_project(&files, "packages/cli/src/commands/destroy/page/page.js");
        assert!(
            diags.is_empty(),
            "yargs command module exports must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_ordinary_handler_export() {
        // Sibling guard for #1417 — a module that merely exports a `handler`
        // (no co-occurring `command`) is not a yargs command module and must
        // still be flagged when no importer references it.
        let files: Vec<(&str, &str)> = vec![
            ("handler.ts", "export const handler = () => {};"),
            ("other.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "handler.ts");
        assert_eq!(
            diags.len(),
            1,
            "lone handler export (no command) must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("handler"));
    }

    #[test]
    fn no_fp_for_migration_module() {
        // Regression for #1421 — immich's Kysely migration modules export the
        // canonical `up`/`down` signature. The migration runner discovers them
        // by directory convention and calls them at runtime, so there is no
        // static importer; dead-export must not flag them.
        let files: Vec<(&str, &str)> = vec![
            (
                "server/src/schema/migrations/1746768490606-AddUserPincode.ts",
                "import { Kysely, sql } from 'kysely';\n\
                 export async function up(db: Kysely<any>): Promise<void> {\n\
                   await sql`ALTER TABLE \"users\" ADD \"pinCode\" character varying;`.execute(db);\n\
                 }\n\
                 export async function down(db: Kysely<any>): Promise<void> {\n\
                   await sql`ALTER TABLE \"users\" DROP COLUMN \"pinCode\";`.execute(db);\n\
                 }\n",
            ),
            ("server/src/index.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(
            &files,
            "server/src/schema/migrations/1746768490606-AddUserPincode.ts",
        );
        assert!(
            diags.is_empty(),
            "migration module up/down exports must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_lone_up_export() {
        // Sibling guard for #1421 — a module that exports only `up` (no
        // co-occurring `down`) does not have the migration shape and must still
        // be flagged when no importer references it.
        let files: Vec<(&str, &str)> = vec![
            ("up.ts", "export const up = () => {};"),
            ("other.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "up.ts");
        assert_eq!(
            diags.len(),
            1,
            "lone up export (no down) must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("up"));
    }

    #[test]
    fn yargs_and_migration_share_co_occurrence_mechanism() {
        // The single declarative `CO_OCCURRENCE_EXEMPTIONS` table services BOTH
        // the yargs and the migration convention through one
        // `is_co_occurrence_exempt` check — no per-convention Rust predicate. A
        // migration file (up+down) and a yargs file (command+handler) are both
        // exempt, while a lone `up` (gate not satisfied) is still flagged,
        // proving the gate is the declarative `all(gate)` check, not a
        // hardcoded module shape.
        let migration = vec![
            (
                "db/migrations/0001-init.ts",
                "export async function up() {}\nexport async function down() {}\n",
            ),
            ("db/index.ts", "export const z = 1;"),
        ];
        let (_d1, migration_diags) = run_on_project(&migration, "db/migrations/0001-init.ts");
        assert!(
            migration_diags.is_empty(),
            "up+down migration must be exempt via the shared table, got: {migration_diags:?}"
        );

        let yargs = vec![
            (
                "cli/commands/build.ts",
                "export const command = 'build';\nexport const handler = () => {};\n",
            ),
            ("cli/index.ts", "export const z = 1;"),
        ];
        let (_d2, yargs_diags) = run_on_project(&yargs, "cli/commands/build.ts");
        assert!(
            yargs_diags.is_empty(),
            "command+handler yargs module must be exempt via the shared table, got: {yargs_diags:?}"
        );

        let lone_up = vec![
            ("db/migrations/lone.ts", "export const up = () => {};"),
            ("db/index.ts", "export const z = 1;"),
        ];
        let (_d3, lone_diags) = run_on_project(&lone_up, "db/migrations/lone.ts");
        assert_eq!(
            lone_diags.len(),
            1,
            "lone up (gate not satisfied) must still be flagged, got: {lone_diags:?}"
        );
        assert!(lone_diags[0].message.contains("up"));
    }

    #[test]
    fn no_fp_for_nextra_meta_file() {
        // Regression for #2041 — Nextra's per-directory `_meta.tsx` files export
        // a `default` route-metadata object consumed by Nextra's file-system
        // router by filename convention at build time. No TS file imports them,
        // so the `default` export looks dead; dead-export must not flag it.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/content/ko/_meta.tsx",
                "import type { MetaRecord } from 'nextra'\n\
                 export default {\n\
                   index: { type: 'page', display: 'hidden' },\n\
                   docs: { type: 'page', title: '문서' },\n\
                 } satisfies MetaRecord\n",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/content/ko/_meta.tsx");
        assert!(
            diags.is_empty(),
            "Nextra _meta.tsx default export must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_serverless_lambda_handler_in_functions_dir() {
        // Regression for #1771 — sst's Lambda@Edge handler exports a `handler`
        // symbol invoked by the AWS runtime through the deploy config's
        // `handler: "functions/oac-edge-signer/index.handler"` string, never by
        // a static TS import. The file lives in the per-function `functions/`
        // layout, so dead-export must treat the `handler` export as live.
        let files: Vec<(&str, &str)> = vec![
            (
                "platform/functions/oac-edge-signer/index.ts",
                "import { CloudFrontRequestHandler } from \"aws-lambda\";\n\
                 import crypto from \"node:crypto\";\n\
                 export const handler: CloudFrontRequestHandler = async (event) => {\n\
                   const request = event.Records[0].cf.request;\n\
                   return request;\n\
                 };\n",
            ),
            ("platform/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) =
            run_on_project(&files, "platform/functions/oac-edge-signer/index.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("handler")),
            "serverless handler under functions/ must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_serverless_handler_without_aws_lambda_import() {
        // Regression for #1771 — sst's `ssr-warmer` and `nodejs-runtime`
        // function files export `handler` without importing `aws-lambda`. The
        // `functions/` per-function layout is the signal, so dead-export must
        // not flag the `handler` export regardless of the import set.
        let files: Vec<(&str, &str)> = vec![
            (
                "platform/functions/ssr-warmer/index.ts",
                "export const handler = async (event: { time: string }) => {\n\
                   return event;\n\
                 };\n",
            ),
            ("platform/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "platform/functions/ssr-warmer/index.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("handler")),
            "serverless handler under functions/ must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_non_handler_export_in_functions_dir() {
        // Sibling guard for #1771 — the exemption is scoped to the `handler`
        // name. A genuinely dead non-`handler` export under `functions/` with no
        // importer must still be flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "platform/functions/ssr-warmer/index.ts",
                "export const handler = async () => {};\n\
                 export const __DEAD = \"x\";\n",
            ),
            ("platform/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "platform/functions/ssr-warmer/index.ts");
        assert!(
            diags.iter().any(|d| d.message.contains("__DEAD")),
            "non-handler dead export under functions/ must still be flagged, got: {diags:?}"
        );
        assert!(
            diags.iter().all(|d| !d.message.contains("handler")),
            "handler export must remain exempt, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_handler_export_outside_functions_dir() {
        // Sibling guard for #1771 — the exemption is gated on the `functions/`
        // directory. A lone `handler` export NOT under `functions/` is an
        // ordinary export and must still be flagged when unimported.
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/handler.ts", "export const handler = () => {};"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/lib/handler.ts");
        assert_eq!(
            diags.len(),
            1,
            "handler export outside functions/ must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("handler"));
    }

    #[test]
    fn no_fp_for_node_esm_loader_hooks_issue_2301() {
        // Regression for #2301 (angular/angular) — a Node.js ESM customization-
        // hooks module exports `resolve`/`load`/`globalPreload`, which the Node
        // runtime invokes through the `--loader`/`--import` CLI flag, never
        // through a static TS import. The file is a `.mjs` module and the hooks
        // carry the canonical chained-hook signature, so dead-export must treat
        // all three as live.
        let files: Vec<(&str, &str)> = vec![
            (
                "tools/bazel/node_loader/hooks.mjs",
                "export const resolve = async (specifier, context, nextResolve) => {\n\
                   return nextResolve(specifier, context);\n\
                 };\n\
                 export const load = async (url, context, nextLoad) => {\n\
                   return nextLoad(url, context);\n\
                 };\n\
                 export const globalPreload = () => '';\n",
            ),
            ("tools/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "tools/bazel/node_loader/hooks.mjs");
        assert!(
            diags.is_empty(),
            "Node ESM loader hooks (resolve/load/globalPreload) must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_ordinary_resolve_export_in_ts_file() {
        // Sibling guard for #2301 — `resolve`/`load` are extremely common export
        // names. An ordinary `export const resolve = (x) => x` in a `.ts` file
        // (no `.mjs`/`.mts` convention, wrong signature) that nothing imports
        // must still be flagged: exempting it would be a false negative.
        let files: Vec<(&str, &str)> = vec![
            ("src/utils.ts", "export const resolve = (x: number) => x;\n"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/utils.ts");
        assert_eq!(
            diags.len(),
            1,
            "ordinary resolve export in a .ts file must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("resolve"));
    }

    #[test]
    fn still_flags_resolve_in_mjs_without_chained_hook_signature() {
        // Sibling guard for #2301 — the ESM extension alone is not enough; the
        // chained-hook shape is the second, stronger half of the signal. A
        // `resolve` export in a `.mjs` module whose last parameter is NOT the
        // `nextResolve` continuation is an ordinary export and must still fire.
        let files: Vec<(&str, &str)> = vec![
            ("src/paths.mjs", "export const resolve = (a, b) => a + b;\n"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/paths.mjs");
        assert_eq!(
            diags.len(),
            1,
            "resolve in .mjs without the chained-hook signature must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("resolve"));
    }

    #[test]
    fn still_flags_lone_global_preload_in_mjs() {
        // Sibling guard for #2301 — `globalPreload` has too generic a signature
        // to identify the convention on its own. Without a shape-valid sibling
        // `resolve`/`load` in the same module, a lone `globalPreload` export
        // stays subject to the rule.
        let files: Vec<(&str, &str)> = vec![
            ("src/preload.mjs", "export const globalPreload = () => '';\n"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/preload.mjs");
        assert_eq!(
            diags.len(),
            1,
            "lone globalPreload without a sibling hook must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("globalPreload"));
    }

    #[test]
    fn still_flags_meta_file_without_leading_underscore() {
        // Sibling guard for #2041 — an ordinary `meta.ts` (no leading
        // underscore) is not a Nextra convention file and must still be flagged
        // when its export has no importer.
        let files: Vec<(&str, &str)> = vec![
            ("src/content/meta.ts", "export default { title: 'x' };"),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/content/meta.ts");
        assert_eq!(
            diags.len(),
            1,
            "ordinary meta.ts (no underscore) must still be flagged, got: {diags:?}"
        );
        assert!(diags[0].message.contains("default"));
    }

    #[test]
    fn backend_silenced_without_entrypoints_configured() {
        // Without entrypoints configured, backend files under /api/ dirs are
        // still silenced (backward-compat).
        let pkg = r#"{ "dependencies": { "elysia": "1.0.0" } }"#;
        let files: Vec<(&str, &str)> = vec![
            (
                "src/api/features/x/schema.ts",
                "export const __DEAD = \"x\";",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) =
            run_on_project_with_pkg(Some(pkg), &files, "src/api/features/x/schema.ts");
        assert!(
            diags.is_empty(),
            "without entrypoints, backend /api/ files must remain silenced (backward-compat), got: {diags:?}"
        );
    }

    /// Run dead-export after also writing non-source sidecar files (e.g.
    /// `ng-package.json`) that must NOT be added to the import index.
    fn run_on_project_with_extra(
        extra_files: &[(&str, &str)],
        files: &[(&str, &str)],
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        let dir = TempDir::new().unwrap();
        for (rel, content) in extra_files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
        }
        let mut source_files: Vec<SourceFile> = Vec::new();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
            let lang = Language::from_path(&p).unwrap();
            source_files.push(SourceFile {
                path: p,
                language: lang,
            });
        }
        let refs: Vec<&SourceFile> = source_files.iter().collect();
        let project = ProjectCtx::load(&refs, &Config::default());

        let target_path: PathBuf = dir.path().join(target_rel);
        let source = fs::read_to_string(&target_path).unwrap();
        let file_ctx = FileCtx::build(&target_path, &source, Language::TypeScript, &project);
        let ctx = CheckCtx {
            path: &target_path,
            path_arc: std::sync::Arc::from(target_path.as_path()),
            source: &source,
            config: &Config::default(),
            project: &project,
            file: &file_ctx,
            lang: crate::files::Language::TypeScript,
            memo: Default::default(),
        };
        let diags = Check.check(&ctx);
        (dir, diags)
    }

    #[test]
    fn no_fp_for_ng_packagr_entry_file() {
        // Regression for #1840 — an ng-packagr Angular library declares its
        // public-API entry in `ng-package.json` (`lib.entryFile`), not in
        // `package.json` `main`/`exports` (ng-packagr emits those to the build
        // output). The entry barrel `public_api.ts` re-exports the module, but
        // no source file imports it, so both the entry file's re-export and the
        // re-exported `IonicServerModule` look dead. Neither must be flagged.
        let extra = vec![(
            "packages/angular-server/ng-package.json",
            "{ \"lib\": { \"entryFile\": \"src/public_api.ts\" } }",
        )];
        let files: Vec<(&str, &str)> = vec![
            (
                "packages/angular-server/src/public_api.ts",
                "export { IonicServerModule } from './ionic-server-module';",
            ),
            (
                "packages/angular-server/src/ionic-server-module.ts",
                "export class IonicServerModule {}",
            ),
        ];
        let (_dir, entry_diags) = run_on_project_with_extra(
            &extra,
            &files,
            "packages/angular-server/src/public_api.ts",
        );
        assert!(
            entry_diags.is_empty(),
            "ng-packagr entry file must not be flagged, got: {entry_diags:?}"
        );

        let (_dir2, module_diags) = run_on_project_with_extra(
            &extra,
            &files,
            "packages/angular-server/src/ionic-server-module.ts",
        );
        assert!(
            module_diags.is_empty(),
            "symbol re-exported by the ng-packagr entry barrel must not be flagged, got: {module_diags:?}"
        );
    }

    #[test]
    fn still_flags_dead_export_in_ng_packagr_library() {
        // Sibling guard for #1840 — a symbol that is NOT re-exported by the
        // ng-packagr public-API entry barrel and has no importer is genuinely
        // dead and must still be flagged. Presence of an `ng-package.json` must
        // not blanket-exempt the whole package.
        let extra = vec![(
            "packages/angular-server/ng-package.json",
            "{ \"lib\": { \"entryFile\": \"src/public_api.ts\" } }",
        )];
        let files: Vec<(&str, &str)> = vec![
            (
                "packages/angular-server/src/public_api.ts",
                "export { IonicServerModule } from './ionic-server-module';",
            ),
            (
                "packages/angular-server/src/ionic-server-module.ts",
                "export class IonicServerModule {}",
            ),
            (
                "packages/angular-server/src/internal-helper.ts",
                "export function unusedHelper() {}",
            ),
        ];
        let (_dir, diags) = run_on_project_with_extra(
            &extra,
            &files,
            "packages/angular-server/src/internal-helper.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("unusedHelper")),
            "private symbol not on the public API must still be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn handles_ng_packagr_secondary_entry_point() {
        // ng-packagr secondary entry points live in nested `ng-package.json`
        // files (and their JSONC often carries a trailing comma). The nearest
        // `ng-package.json` to a file in `standalone/` is the nested one, so its
        // `lib.entryFile` is the entry for that subtree.
        let extra = vec![(
            "packages/angular/standalone/ng-package.json",
            "{\n  \"lib\": {\n    \"entryFile\": \"src/index.ts\"\n  },\n}\n",
        )];
        let files: Vec<(&str, &str)> = vec![
            (
                "packages/angular/standalone/src/index.ts",
                "export { StandaloneThing } from './standalone-thing';",
            ),
            (
                "packages/angular/standalone/src/standalone-thing.ts",
                "export class StandaloneThing {}",
            ),
        ];
        let (_dir, diags) = run_on_project_with_extra(
            &extra,
            &files,
            "packages/angular/standalone/src/standalone-thing.ts",
        );
        assert!(
            diags.is_empty(),
            "secondary ng-packagr entry barrel must seed reachability, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_symbol_consumed_through_star_reexport_barrel() {
        // Regression for #1881 — a utility module's export is re-exported via
        // `export * from './misc/getTreeDiff'` in a barrel and consumed by
        // importing the symbol from the barrel. No file imports the source
        // module directly, so without following `export *` chains the symbol
        // looks dead even though it is used transitively.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/utils/misc/getTreeDiff.ts",
                "export function getTreeDiff(prev: unknown, next: unknown): unknown {\n  return [prev, next];\n}\n",
            ),
            (
                "src/utils/index.ts",
                "export * from './misc/getTreeDiff';\n",
            ),
            (
                "src/system/pointer/pointer.ts",
                "import { getTreeDiff } from '../../utils';\ngetTreeDiff(null, null);\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/utils/misc/getTreeDiff.ts");
        assert!(
            diags.iter().all(|d| !d.message.contains("getTreeDiff")),
            "symbol re-exported via `export *` barrel and imported from it must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_symbol_in_star_reexported_module_when_barrel_unused() {
        // Sibling guard — a module re-exported via `export *` from a barrel
        // that nobody imports the symbol from is genuinely dead.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/utils/misc/getTreeDiff.ts",
                "export function getTreeDiff(prev: unknown, next: unknown): unknown {\n  return [prev, next];\n}\n",
            ),
            (
                "src/utils/index.ts",
                "export * from './misc/getTreeDiff';\n",
            ),
            ("src/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/utils/misc/getTreeDiff.ts");
        assert!(
            diags.iter().any(|d| d.message.contains("getTreeDiff")),
            "symbol nobody imports through the barrel is still dead, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_star_reexported_symbol_via_namespace_imported_barrel_issue_7674() {
        // Regression for #7674 — the `directives` barrel `export *`s each
        // directive module and is consumed via a namespace import
        // (`import * as directives from '@/directives'`) then iterated with
        // `Object.keys(directives).forEach(...)` to register every one. No file
        // namespace-imports `./auth` directly, so namespace-import liveness must
        // propagate down the barrel's `export *` chain: every re-exported symbol
        // is reachable as `directives.*` and none is dead.
        let files: Vec<(&str, &str)> = vec![
            ("src/directives/auth/index.ts", "export const auth = 1;\n"),
            ("src/directives/copy/index.ts", "export const copy = 2;\n"),
            (
                "src/directives/index.ts",
                "export * from './auth';\nexport * from './copy';\n",
            ),
            (
                "src/main.ts",
                "import * as directives from './directives';\n\
                 Object.keys(directives).forEach(key => key);\n",
            ),
        ];
        let (_dir, auth_diags) = run_on_project(&files, "src/directives/auth/index.ts");
        assert!(
            auth_diags.is_empty(),
            "`auth` re-exported via `export *` from a namespace-imported barrel must not be flagged, got: {auth_diags:?}"
        );
        let (_dir, copy_diags) = run_on_project(&files, "src/directives/copy/index.ts");
        assert!(
            copy_diags.is_empty(),
            "`copy` re-exported via `export *` from a namespace-imported barrel must not be flagged, got: {copy_diags:?}"
        );
    }

    #[test]
    fn no_fp_for_named_reexport_via_namespace_imported_barrel_issue_7737() {
        // Regression for #7737 — the sibling of #7674 with a NAMED re-export.
        // `export { auth } from './auth'` records no `export *` edge, so
        // namespace-import liveness does not propagate down it, and the namespace
        // import creates no per-name usage for `auth` either. The symbol is still
        // reachable as `ns.auth` at runtime, so it is live.
        let files: Vec<(&str, &str)> = vec![
            ("src/directives/auth.ts", "export const auth = 1;\n"),
            ("src/directives/copy.ts", "export const copy = 2;\n"),
            (
                "src/directives/index.ts",
                "export { auth } from './auth';\nexport { copy } from './copy';\n",
            ),
            (
                "src/main.ts",
                "import * as ns from './directives';\n\
                 Object.keys(ns).forEach(key => key);\n",
            ),
        ];
        for target in ["src/directives/auth.ts", "src/directives/copy.ts"] {
            let (_dir, diags) = run_on_project(&files, target);
            assert!(
                diags.is_empty(),
                "{target} is named-re-exported through a namespace-imported barrel and must not be flagged, got: {diags:?}"
            );
        }
    }

    #[test]
    fn still_flags_dead_export_beside_a_namespace_imported_barrel_issue_7737() {
        // Negative-space guard for #7737: the exemption follows the barrel's real
        // named re-export edges. A module the barrel does not re-export gets no
        // liveness from the namespace import, and a symbol the barrel forwards
        // under a different name does not cover its unforwarded siblings.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/directives/auth.ts",
                "export const auth = 1;\nexport const helper = 2;\n",
            ),
            ("src/directives/orphan.ts", "export const orphan = 3;\n"),
            ("src/directives/index.ts", "export { auth } from './auth';\n"),
            (
                "src/main.ts",
                "import * as ns from './directives';\n\
                 Object.keys(ns).forEach(key => key);\n",
            ),
        ];
        let (_dir, auth_diags) = run_on_project(&files, "src/directives/auth.ts");
        assert_eq!(
            auth_diags.len(),
            1,
            "only `auth` is forwarded; `helper` stays dead, got: {auth_diags:?}"
        );
        assert!(auth_diags[0].message.contains("helper"));
        let (_dir, orphan_diags) = run_on_project(&files, "src/directives/orphan.ts");
        assert_eq!(
            orphan_diags.len(),
            1,
            "a module the barrel does not re-export stays dead, got: {orphan_diags:?}"
        );
    }

    #[test]
    fn no_fp_for_js_fuzz_target_export_issue_8120() {
        // Regression for #8120 (chessops) — `fuzz/src/uci.fuzz.ts` is a bundle
        // entry point: esbuild compiles it as its own root and jsfuzz calls the
        // resulting bundle's `fuzz` export with each generated input. Nothing
        // imports it because nothing is supposed to.
        let files: Vec<(&str, &str)> = vec![
            (
                "fuzz/src/uci.fuzz.ts",
                "export const fuzz = (data: Buffer): void => { parse(data.toString()); };\n",
            ),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "fuzz/src/uci.fuzz.ts");
        assert!(
            diags.is_empty(),
            "a fuzz target's harness entry export must not be flagged dead, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_dead_export_outside_the_fuzz_dir_issue_8120() {
        // Negative-space guard for #8120: the exemption is a path-segment match on
        // the harness directory. The same unimported export in ordinary source
        // stays dead, and a `fuzzy/` directory is not a fuzz harness.
        let files: Vec<(&str, &str)> = vec![
            ("src/util.ts", "export const helper = 1;\n"),
            ("fuzzy/match.ts", "export const fuzz = 2;\n"),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        for target in ["src/util.ts", "fuzzy/match.ts"] {
            let (_dir, diags) = run_on_project(&files, target);
            assert_eq!(diags.len(), 1, "{target} must still be flagged, got: {diags:?}");
        }
    }

    #[test]
    fn no_fp_for_vitepress_custom_theme_entry_issue_7135() {
        // Regression for #7135 — `.vitepress` is a scanned config dot-dir, so the
        // custom-theme entry is indexed; VitePress resolves
        // `.vitepress/theme/index.ts` by path and loads its `default` export
        // (a `Theme` object), never through a static import.
        let files: Vec<(&str, &str)> = vec![
            (
                "docs/.vitepress/theme/index.ts",
                "import Layout from './Layout.vue';\nexport default { Layout };\n",
            ),
            ("docs/.vitepress/theme/Layout.vue", "<template><div /></template>\n"),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "docs/.vitepress/theme/index.ts");
        assert!(
            diags.is_empty(),
            "the VitePress custom-theme entry's default export must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_dead_named_export_in_vitepress_theme_entry_issue_7135() {
        // Negative-space guard for #7135: only the `default` export is the theme
        // VitePress loads. A named helper beside it, imported by nobody, is dead —
        // and a `theme/index.ts` outside `.vitepress` is an ordinary barrel.
        let files: Vec<(&str, &str)> = vec![
            (
                "docs/.vitepress/theme/index.ts",
                "export default { Layout: null };\nexport const unusedHelper = 1;\n",
            ),
            ("src/theme/index.ts", "export default { palette: 1 };\n"),
            ("src/other.ts", "export const z = 1;\nz;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "docs/.vitepress/theme/index.ts");
        assert_eq!(diags.len(), 1, "the named helper is dead, got: {diags:?}");
        assert!(diags[0].message.contains("unusedHelper"));
        let (_dir, plain_diags) = run_on_project(&files, "src/theme/index.ts");
        assert_eq!(
            plain_diags.len(),
            1,
            "a `theme/index.ts` outside `.vitepress` is an ordinary module, got: {plain_diags:?}"
        );
    }

    #[test]
    fn still_flags_dead_export_not_reached_by_namespace_imported_barrel_issue_7674() {
        // Negative-space guard for #7674: a module NOT re-exported via `export *`
        // from the namespace-imported barrel gets no propagated liveness and
        // stays flagged. The propagation must follow real `export *` edges, not
        // blanket-exempt every export once any barrel is namespace-imported.
        let files: Vec<(&str, &str)> = vec![
            ("src/directives/auth/index.ts", "export const auth = 1;\n"),
            ("src/directives/index.ts", "export * from './auth';\n"),
            ("src/orphan.ts", "export const orphan = 1;\n"),
            (
                "src/main.ts",
                "import * as directives from './directives';\n\
                 Object.keys(directives).forEach(key => key);\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/orphan.ts");
        assert!(
            diags.iter().any(|d| d.message.contains("orphan")),
            "an export not reachable via `export *` from the namespace-imported barrel is still dead, got: {diags:?}"
        );
    }

    #[test]
    fn propagates_namespace_liveness_transitively_through_nested_star_barrels_issue_7674() {
        // Transitive control for #7674: barrel A `export *`s barrel B, which
        // `export *`s the leaf module M. A is namespace-imported, so M's exports
        // must be live across BOTH `export *` hops.
        let files: Vec<(&str, &str)> = vec![
            ("src/leaf.ts", "export const widget = 1;\n"),
            ("src/inner/index.ts", "export * from '../leaf';\n"),
            ("src/outer/index.ts", "export * from '../inner';\n"),
            (
                "src/main.ts",
                "import * as everything from './outer';\n\
                 Object.keys(everything).forEach(key => key);\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/leaf.ts");
        assert!(
            diags.is_empty(),
            "leaf export reached through two nested `export *` barrels from a namespace import must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn namespace_liveness_propagation_terminates_on_cyclic_star_chain_issue_7674() {
        // Cycle guard for #7674: two barrels `export *` each other. A namespace
        // import of one must propagate liveness without looping forever; the
        // traversal's visited set bounds the cyclic `export *` chain.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/a.ts",
                "export const fromA = 1;\nexport * from './b';\n",
            ),
            (
                "src/b.ts",
                "export const fromB = 2;\nexport * from './a';\n",
            ),
            (
                "src/main.ts",
                "import * as everything from './a';\n\
                 Object.keys(everything).forEach(key => key);\n",
            ),
        ];
        let (_dir, diags) = run_on_project(&files, "src/b.ts");
        assert!(
            diags.is_empty(),
            "export in a module reached through a cyclic `export *` chain from a namespace import must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_bin_package_internal_export() {
        // Regression for #1141 — azure-sdk-for-js's `@azure/dev-tool` is a
        // CLI-tool workspace package (declares `bin`, no `main`/`exports`/
        // `module`). Its `src/**` is the tool's implementation; sibling packages
        // consume it by invoking the `dev-tool` binary, never by ES-importing its
        // util modules. Internal helpers like `isMigrationSuspended` are wired up
        // by the command framework and referenced only inside function bodies, so
        // they have no static importer and look dead. A package that publishes a
        // `bin` entry is consumed as a binary — dead-export must not flag its
        // source exports.
        let extra = vec![(
            "common/tools/dev-tool/package.json",
            r#"{ "name": "@azure/dev-tool", "bin": { "dev-tool": "launch.ts" } }"#,
        )];
        let files: Vec<(&str, &str)> = vec![
            (
                "common/tools/dev-tool/src/util/migrations.ts",
                "export async function isMigrationSuspended(): Promise<boolean> {\n  return false;\n}\n\
                 export async function run(): Promise<void> {\n  if (await isMigrationSuspended()) return;\n}\n",
            ),
            ("sdk/storage/storage-blob/src/index.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_extra(
            &extra,
            &files,
            "common/tools/dev-tool/src/util/migrations.ts",
        );
        assert!(
            diags.is_empty(),
            "bin-package internal exports must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn still_flags_dead_export_in_non_bin_package() {
        // Sibling guard for #1141 — a regular package (no `bin`, no
        // `main`/`exports`/`module`) with a genuinely unused export must still be
        // flagged. The `bin` exemption must not blanket-silence ordinary packages.
        let extra = vec![(
            "packages/lib/package.json",
            r#"{ "name": "@scope/lib" }"#,
        )];
        let files: Vec<(&str, &str)> = vec![
            ("packages/lib/src/dead.ts", "export function unused() {}"),
            ("packages/lib/src/index.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project_with_extra(
            &extra,
            &files,
            "packages/lib/src/dead.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("unused")),
            "genuinely dead export in a non-bin package must still be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_vitest_workspace_default_export() {
        // Regression for #1141 — `vitest.workspace.ts` exports `default` as the
        // Vitest workspace configuration. Vitest loads this file by convention
        // (filename), never through a TS `import`, so the `default` export has no
        // static importer and looks dead. dead-export must not flag it.
        let files: Vec<(&str, &str)> = vec![
            (
                "vitest.workspace.ts",
                "export default ['packages/*'];\n",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "vitest.workspace.ts");
        assert!(
            diags.is_empty(),
            "vitest.workspace.ts default export must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn no_fp_for_export_in_declare_module_augmentation_issue_1731() {
        // Regression for #1731 (pinia) — an `export interface` inside a
        // `declare module '...'` block is a TypeScript module augmentation: the
        // compiler merges it into the augmented module's types, so it is never
        // imported by name. dead-export must not flag it.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/augment.ts",
                "import { RouteLocationNormalizedLoaded } from 'vue-router';\n\
                 declare module 'pinia' {\n\
                   export interface PiniaCustomProperties {\n\
                     get route(): RouteLocationNormalizedLoaded\n\
                   }\n\
                 }\n",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/augment.ts");
        assert!(
            diags.is_empty(),
            "export inside declare module augmentation must not be flagged, got: {diags:?}"
        );
    }

    #[test]
    fn flags_top_level_export_alongside_declare_module_augmentation() {
        // Negative-space guard for #1731 — the augmentation exemption is scoped
        // to exports nested in a `declare module` block. A genuinely unused
        // top-level export in the same file is still flagged.
        let files: Vec<(&str, &str)> = vec![
            (
                "src/augment.ts",
                "declare module 'pinia' {\n\
                   export interface PiniaCustomProperties {\n\
                     count: number\n\
                   }\n\
                 }\n\
                 export const unusedHelper = 1;\n",
            ),
            ("src/app.ts", "export const z = 1;"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/augment.ts");
        assert_eq!(
            diags.len(),
            1,
            "only the top-level unusedHelper is dead, got: {diags:?}"
        );
        assert!(
            diags[0].message.contains("unusedHelper"),
            "message should name the top-level dead export, got: {}",
            diags[0].message
        );
    }

    // Regression #1800 (wagmi): a monorepo whose root `package.json` declares no
    // framework, with Next.js listed only in a nested sub-package
    // (`playgrounds/next/package.json`). The App Router file's `metadata` and
    // `default` exports are consumed by Next.js's file-system router, never via a
    // static import — they must not be flagged even though the framework is
    // invisible to root-anchored detection.
    #[test]
    fn no_fp_for_nextjs_app_router_in_nested_package_issue_1800() {
        let extra = vec![
            ("package.json", r#"{"name":"workspace","private":true}"#),
            (
                "playgrounds/next/package.json",
                r#"{"name":"@wagmi/next-playground","dependencies":{"next":"^15.0.0"}}"#,
            ),
        ];
        let files: Vec<(&str, &str)> = vec![
            (
                "playgrounds/next/src/app/layout.tsx",
                "export const metadata = { title: 'Create Wagmi' };\n\
                 export default function RootLayout() { return null; }\n",
            ),
            // A second file gives the index more than one entry so the rule runs.
            ("packages/lib/src/index.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_extra(&extra, &files, "playgrounds/next/src/app/layout.tsx");
        assert!(
            diags.is_empty(),
            "Next.js App Router exports under a nested sub-package must not be flagged, got: {diags:?}"
        );
    }

    // Negative-space guard for #1800: when NO framework dep exists anywhere
    // (neither root nor any sub-package), an unimported export under an `app/`
    // directory is genuinely dead and must still be flagged. Confirms the
    // nested-detection fallback does not blanket-exempt every `app/` file.
    #[test]
    fn flags_dead_export_in_app_dir_without_framework_issue_1800() {
        let extra = vec![
            ("package.json", r#"{"name":"workspace","private":true}"#),
            ("packages/lib/package.json", r#"{"name":"@scope/lib"}"#),
        ];
        let files: Vec<(&str, &str)> = vec![
            ("packages/lib/src/app/helper.ts", "export function unusedHelper() {}\n"),
            ("packages/lib/src/app/other.ts", "export const z = 1;\n"),
        ];
        let (_dir, diags) =
            run_on_project_with_extra(&extra, &files, "packages/lib/src/app/helper.ts");
        assert_eq!(
            diags.len(),
            1,
            "a dead export under app/ with no framework anywhere must still fire, got: {diags:?}"
        );
        assert!(
            diags[0].message.contains("unusedHelper"),
            "message should name the dead export, got: {}",
            diags[0].message
        );
    }

    #[test]
    fn ignores_knip_config_default_export_issue_1558() {
        // Regression for #1558 — `knip.ts` exports its config as `export default`;
        // the Knip tool reads the file by name and never `import`s it.
        let files: Vec<(&str, &str)> = vec![
            ("knip.ts", "export default { entry: ['src/index.ts'] };\n"),
            ("src/util.ts", "export const helper = () => 1;\nhelper;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "knip.ts");
        assert!(
            diags.is_empty(),
            "knip.ts config default export must not be flagged, got: {diags:?}"
        );
    }

    // Regression for #2201 (TanStack/virtual) — a demo app's entry file under a
    // top-level `examples/` directory exports its mounted instance by the Vite
    // `export default app` convention; nothing imports it, but it is a runnable
    // demo entry, not dead code. Nested `examples/.../src/main.ts` is missed by
    // the root-only `is_root_entry_point` and the example's non-library
    // `package.json`, so the sample-dir guard must carry it.
    #[test]
    fn no_fp_for_export_in_examples_dir_main_issue_2201() {
        let files: Vec<(&str, &str)> = vec![
            (
                "examples/svelte/infinite-scroll/src/main.ts",
                "import App from './App.svelte'\n\
                 const app = new App({ target: document.getElementById('app')! })\n\
                 export default app\n",
            ),
            ("src/index.ts", "export const used = 1;\nused;\n"),
        ];
        let (_dir, diags) =
            run_on_project(&files, "examples/svelte/infinite-scroll/src/main.ts");
        assert!(
            diags.is_empty(),
            "an export in a top-level examples/ demo entry must not be flagged: {diags:?}"
        );
    }

    // Negative-space guard for #2201 — the sample-dir exemption is scoped to
    // demonstration directories. An unimported export in an ordinary source
    // file (not under examples/demo/sample) is genuinely dead and still fires.
    #[test]
    fn still_flags_unimported_export_in_normal_source_issue_2201() {
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/foo.ts", "export const orphan = 1;\n"),
            ("src/index.ts", "export const used = 1;\nused;\n"),
        ];
        let (_dir, diags) = run_on_project(&files, "src/lib/foo.ts");
        assert!(
            diags.iter().any(|d| d.message.contains("orphan")),
            "an unimported export in a normal source file must still be flagged: {diags:?}"
        );
    }

    // Regression for #7043 (antfu-collective/vitesse) — `src/main.ts` is the
    // Vite application entry point: root `index.html` references it via
    // `<script type="module" src="/src/main.ts">` and ViteSSG imports its
    // `createApp` export by convention, so there is no static importer. The
    // Vite `src_files` entry-point signal must exempt it.
    #[test]
    fn no_fp_for_export_in_vite_src_main_entry_issue_7043() {
        let files: Vec<(&str, &str)> = vec![
            (
                "src/main.ts",
                "export const createApp = ViteSSG(App, { routes: [] }, (ctx) => {})\n",
            ),
            ("src/other.ts", "export const used = 1;\nused;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(r#"{"name":"app","devDependencies":{"vite":"^5.0.0"}}"#),
            &files,
            "src/main.ts",
        );
        assert!(
            diags.is_empty(),
            "an export in a Vite src/main.ts entry point must not be flagged: {diags:?}"
        );
    }

    // #7043 — `src/index.ts` is equally a canonical Vite entry-point stem.
    #[test]
    fn no_fp_for_export_in_vite_src_index_entry_issue_7043() {
        let files: Vec<(&str, &str)> = vec![
            ("src/index.ts", "export const createApp = ViteSSG(App)\n"),
            ("src/other.ts", "export const used = 1;\nused;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(r#"{"name":"app","devDependencies":{"vite":"^5.0.0"}}"#),
            &files,
            "src/index.ts",
        );
        assert!(
            diags.is_empty(),
            "an export in a Vite src/index.ts entry point must not be flagged: {diags:?}"
        );
    }

    // Negative-space guard for #7043 — the exemption is gated on Vite being a
    // detected dependency. Without Vite, `src/main.ts` is an ordinary module
    // and an unimported export is genuinely dead.
    #[test]
    fn still_flags_export_in_non_vite_src_main_issue_7043() {
        let files: Vec<(&str, &str)> = vec![
            ("src/main.ts", "export const orphan = 1;\n"),
            ("src/other.ts", "export const used = 1;\nused;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(r#"{"name":"app"}"#),
            &files,
            "src/main.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("orphan")),
            "an unimported export in a non-Vite src/main.ts must still be flagged: {diags:?}"
        );
    }

    // Negative-space guard for #7043 — the stem gate is `main`/`index` only. A
    // Vite `src/utils.ts` is an ordinary module; an unimported export is dead.
    #[test]
    fn still_flags_export_in_vite_src_non_entry_stem_issue_7043() {
        let files: Vec<(&str, &str)> = vec![
            ("src/utils.ts", "export const orphan = 1;\n"),
            ("src/main.ts", "export const createApp = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(r#"{"name":"app","devDependencies":{"vite":"^5.0.0"}}"#),
            &files,
            "src/utils.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("orphan")),
            "an unimported export in a Vite src/utils.ts must still be flagged: {diags:?}"
        );
    }

    // Negative-space guard for #7043 — the parent-dir gate is exactly
    // `<root>/src/`. A `src/lib/main.ts` is nested one level deeper and is an
    // ordinary module, so an unimported export is dead.
    #[test]
    fn still_flags_export_in_vite_nested_src_lib_main_issue_7043() {
        let files: Vec<(&str, &str)> = vec![
            ("src/lib/main.ts", "export const orphan = 1;\n"),
            ("src/main.ts", "export const createApp = 1;\n"),
        ];
        let (_dir, diags) = run_on_project_with_pkg(
            Some(r#"{"name":"app","devDependencies":{"vite":"^5.0.0"}}"#),
            &files,
            "src/lib/main.ts",
        );
        assert!(
            diags.iter().any(|d| d.message.contains("orphan")),
            "an unimported export in a Vite src/lib/main.ts must still be flagged: {diags:?}"
        );
    }

    /// The `retejs/rete` tree from #8355: a published library whose build tool
    /// generates the dist manifest, so the checked-in `package.json` names no
    /// entry and `tsconfig.json` is the only place the source root appears.
    fn rete_files(package_json: &str) -> (String, Vec<(&'static str, &'static str)>) {
        (
            package_json.to_string(),
            vec![
                ("tsconfig.json", r#"{ "include": ["src", "test"] }"#),
                (
                    "src/scope.ts",
                    "export type Pipe<T> = (data: T) => Promise<T | undefined>;\n\
                     export class Scope<T> { pipes: Pipe<T>[] = []; }\n\
                     export class Signal<T> { pipes: Pipe<T>[] = []; }\n\
                     export function useHelper(): number { return 1; }\n",
                ),
                (
                    "src/index.ts",
                    "export type { Pipe } from './scope'\n\
                     export { Scope, Signal } from './scope'\n",
                ),
            ],
        )
    }

    #[test]
    fn no_fp_for_public_barrel_at_the_declared_source_root_issue_8355() {
        // `retejs/rete`: `src/index.ts` is the package's whole published API and
        // nothing in the repo imports it — a barrel is not imported by its own
        // package. `tsconfig.json` names `src` as a source root, so the barrel is
        // the entry point the project declares, and the symbols it re-exports are
        // the published surface.
        let no_manifest_entry = r#"{"name":"rete","version":"2.0.6",
            "scripts":{"build":"rete build -c rete.config.ts"},
            "devDependencies":{"rete-cli":"^2.1.0"}}"#;
        let (pkg, files) = rete_files(no_manifest_entry);
        let (_d0, barrel) = run_on_project_with_pkg(Some(&pkg), &files, "src/index.ts");
        assert!(barrel.is_empty(), "the published barrel is not dead: {barrel:?}");

        let (_d1, scope) = run_on_project_with_pkg(Some(&pkg), &files, "src/scope.ts");
        let names: Vec<&str> = scope.iter().map(|d| d.message.as_str()).collect();
        assert!(
            !names.iter().any(|m| m.contains("`Scope`") || m.contains("`Signal`")),
            "symbols the entry barrel re-exports are published, not dead: {names:?}"
        );
        // rete's ninth diagnostic, the true positive: `useHelper` is not in the
        // barrel and nothing imports it.
        assert_eq!(scope.len(), 1, "only the unexported-through-the-barrel symbol is dead: {names:?}");
        assert!(scope[0].message.contains("useHelper"), "{names:?}");
    }

    #[test]
    fn verdict_does_not_hinge_on_a_declared_build_artifact_path_issue_8355() {
        // #8355's `r240` reduction, whose every export is published through the
        // barrel: adding `"main": "dist/index.js"` — a path absent from the
        // source tree, `dist/` being gitignored — used to move it from five
        // diagnostics to zero. The published surface is the same either way, so
        // the two verdicts must be the same. They reach it by different routes —
        // the source-root barrel without the key, the whole-package library bail
        // with it — which is the point: the verdict must not depend on which.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            (
                "src/scope.ts",
                "export type Pipe<T> = (data: T) => Promise<T | undefined>;\n\
                 export class Scope<T> { pipes: Pipe<T>[] = []; }\n\
                 export class Signal<T> { pipes: Pipe<T>[] = []; }\n",
            ),
            (
                "src/index.ts",
                "export type { Pipe } from './scope'\n\
                 export { Scope, Signal } from './scope'\n",
            ),
        ];
        let without_entry = r#"{"name":"r240","version":"2.0.6",
            "devDependencies":{"rete-cli":"^2.1.0"}}"#;
        let with_entry = r#"{"name":"r240","version":"2.0.6","main":"dist/index.js",
            "devDependencies":{"rete-cli":"^2.1.0"}}"#;
        for target in ["src/index.ts", "src/scope.ts"] {
            let (_d0, before) = run_on_project_with_pkg(Some(without_entry), &files, target);
            let (_d1, after) = run_on_project_with_pkg(Some(with_entry), &files, target);
            let before: Vec<&str> = before.iter().map(|d| d.message.as_str()).collect();
            let after: Vec<&str> = after.iter().map(|d| d.message.as_str()).collect();
            assert!(
                before.is_empty(),
                "{target}: the package's published surface is not dead: {before:?}"
            );
            assert_eq!(
                before, after,
                "{target}: declaring an absent build artifact must not change the verdict"
            );
        }
    }

    #[test]
    fn declared_build_artifact_resolves_to_its_source_issue_8355() {
        // `browser` is an entry field that does not mark the package a library,
        // so the rule really runs: the artifact `dist/gateway.js` is absent from
        // the tree and has to be inverted to the source that produces it,
        // `src/gateway.ts`. That source is not an `index`, so the inversion is
        // the only route to it. A barrel nested below the source root is not an
        // entry point and stays subject to the rule.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            ("src/gateway.ts", "export const publicThing = 1;\n"),
            ("src/components/index.ts", "export const nestedThing = 2;\n"),
            ("src/other.ts", "export const plain = 3;\n"),
        ];
        let pkg = r#"{"name":"lib","version":"1.0.0","browser":"dist/gateway.js"}"#;

        let (_d0, entry) = run_on_project_with_pkg(Some(pkg), &files, "src/gateway.ts");
        assert!(entry.is_empty(), "the source of `dist/gateway.js` is the entry: {entry:?}");

        let (_d1, nested) = run_on_project_with_pkg(Some(pkg), &files, "src/components/index.ts");
        assert_eq!(nested.len(), 1, "a nested barrel is not an entry point: {nested:?}");
        let (_d2, other) = run_on_project_with_pkg(Some(pkg), &files, "src/other.ts");
        assert_eq!(other.len(), 1, "an ordinary module stays subject to the rule: {other:?}");
    }

    #[test]
    fn out_dir_prefixed_artifact_maps_through_the_root_dir_issue_8355() {
        // With both `outDir` and `rootDir` declared the inversion is exact: strip
        // `dist/`, join the remainder onto `source/`. The sibling module under the
        // same output directory is not an entry point.
        let files: Vec<(&str, &str)> = vec![
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "outDir": "dist", "rootDir": "source" } }"#,
            ),
            ("source/api/client.ts", "export const request = 1;\n"),
            ("source/api/internal.ts", "export const secret = 2;\n"),
        ];
        let pkg = r#"{"name":"lib","version":"1.0.0","browser":"dist/api/client.js"}"#;

        let (_d0, entry) = run_on_project_with_pkg(Some(pkg), &files, "source/api/client.ts");
        assert!(entry.is_empty(), "`dist/api/client.js` inverts to its source: {entry:?}");
        let (_d1, sibling) = run_on_project_with_pkg(Some(pkg), &files, "source/api/internal.ts");
        assert_eq!(sibling.len(), 1, "a sibling of the entry source is not an entry: {sibling:?}");
    }

    #[test]
    fn root_dir_selects_the_source_root_over_a_conventional_src_issue_8355() {
        // The source root is whichever directory the project declares, not a
        // hardcoded `src`: under `"rootDir": "source"` the barrel at `source/` is
        // the entry point and a same-named one under `src/` is not.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "compilerOptions": { "rootDir": "source" } }"#),
            ("source/index.ts", "export const declaredEntry = 1;\n"),
            ("src/index.ts", "export const notTheRoot = 2;\n"),
        ];
        let pkg = r#"{"name":"lib","version":"1.0.0"}"#;

        let (_d0, declared) = run_on_project_with_pkg(Some(pkg), &files, "source/index.ts");
        assert!(declared.is_empty(), "`rootDir` names the source root: {declared:?}");
        let (_d1, other) = run_on_project_with_pkg(Some(pkg), &files, "src/index.ts");
        assert_eq!(other.len(), 1, "`src` is not a source root here: {other:?}");
    }

    #[test]
    fn include_root_other_than_src_is_a_source_root_issue_8355() {
        // `"include": ["lib"]` makes `lib/index.ts` the entry point; a sibling
        // module inside the same root is unaffected.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["lib/**/*.ts"] }"#),
            ("lib/index.ts", "export const declaredEntry = 1;\n"),
            ("lib/helpers.ts", "export const helper = 2;\n"),
        ];
        let pkg = r#"{"name":"lib","version":"1.0.0"}"#;

        let (_d0, entry) = run_on_project_with_pkg(Some(pkg), &files, "lib/index.ts");
        assert!(entry.is_empty(), "`include` names `lib` as a source root: {entry:?}");
        let (_d1, helpers) = run_on_project_with_pkg(Some(pkg), &files, "lib/helpers.ts");
        assert_eq!(helpers.len(), 1, "a module inside the source root is not an entry: {helpers:?}");
    }

    #[test]
    fn unmappable_declared_artifact_keeps_the_conventional_entry_issue_8355() {
        // A bundler may merge several sources into one artifact, so `dist/all.js`
        // inverts to nothing. Failing to invert must not cost the source root's
        // own barrel its entry status.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            ("src/index.ts", "export const publicThing = 1;\n"),
            ("src/other.ts", "export const plain = 2;\n"),
        ];
        let pkg = r#"{"name":"lib","version":"1.0.0","browser":"dist/all.js"}"#;

        let (_d0, entry) = run_on_project_with_pkg(Some(pkg), &files, "src/index.ts");
        assert!(entry.is_empty(), "the conventional entry survives: {entry:?}");
        let (_d1, other) = run_on_project_with_pkg(Some(pkg), &files, "src/other.ts");
        assert_eq!(other.len(), 1, "an ordinary module stays subject to the rule: {other:?}");
    }

    #[test]
    fn entry_barrel_reexport_exemption_is_scoped_to_entry_barrels_issue_8355() {
        // Only a *published entry* barrel's re-export marks a symbol live. A
        // feature-folder barrel that nothing imports leaves the symbols it
        // re-exports dead, exactly as before.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            ("src/index.ts", "export const unrelated = 1;\n"),
            ("src/feature/index.ts", "export { helper } from './impl'\n"),
            ("src/feature/impl.ts", "export const helper = () => {};\n"),
        ];
        let pkg = r#"{"name":"lib","version":"1.0.0"}"#;

        let (_d0, impl_diags) = run_on_project_with_pkg(Some(pkg), &files, "src/feature/impl.ts");
        assert_eq!(
            impl_diags.len(),
            1,
            "a non-entry barrel's re-export does not publish a symbol: {impl_diags:?}"
        );
        assert!(impl_diags[0].message.contains("helper"), "{impl_diags:?}");
    }

    #[test]
    fn unversioned_app_barrel_at_a_declared_source_root_stays_flagged_issue_8355() {
        // An application: private, no version, no build script, no entry field.
        // Its tsconfig declares `src` a source root all the same, but nothing can
        // depend on this manifest by name, so `src/index.ts` is reached only from
        // inside the repo and an export nobody imports is still dead.
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            ("src/index.ts", "export const unusedThing = 1;\n"),
            ("src/other.ts", "export const plain = 2;\n"),
        ];
        let pkg = r#"{"name":"app","private":true}"#;

        let (_d0, barrel) = run_on_project_with_pkg(Some(pkg), &files, "src/index.ts");
        assert_eq!(barrel.len(), 1, "an unversioned manifest publishes nothing: {barrel:?}");

        // The same tree with a version is a package a consumer can name, and its
        // source-root barrel becomes the entry.
        let versioned = r#"{"name":"app","private":true,"version":"1.0.0"}"#;
        let (_d1, published) = run_on_project_with_pkg(Some(versioned), &files, "src/index.ts");
        assert!(published.is_empty(), "a versioned package publishes its barrel: {published:?}");
    }

    /// #8451's repro: a versioned manifest declaring no `main`/`exports`, whose
    /// `src/index.ts` barrel publishes `./helper` wholesale and `./named` by
    /// name. Both symbols reach a consumer of the package by the same route.
    fn wildcard_barrel_files() -> Vec<(&'static str, &'static str)> {
        vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            (
                "src/index.ts",
                "export * from './helper';\nexport { named } from './named';\n",
            ),
            ("src/helper.ts", "export const helper = 1;\n"),
            ("src/named.ts", "export const named = 2;\n"),
        ]
    }

    #[test]
    fn no_fp_for_module_wildcard_reexported_by_the_entry_barrel_issue_8451() {
        // The entry barrel forwards `helper` with `export *` and `named` with
        // `export { … } from`. Both cross the package boundary through that one
        // barrel, so neither is dead — the re-export *form* must not decide.
        let pkg = r#"{"name":"starlib","version":"1.0.0"}"#;
        let files = wildcard_barrel_files();

        let (_d0, helper) = run_on_project_with_pkg(Some(pkg), &files, "src/helper.ts");
        assert!(
            helper.is_empty(),
            "a module the entry barrel wildcard-re-exports is published: {helper:?}"
        );
        let (_d1, named) = run_on_project_with_pkg(Some(pkg), &files, "src/named.ts");
        assert!(named.is_empty(), "the named re-export stays published: {named:?}");
    }

    #[test]
    fn wildcard_reexport_exemption_follows_barrel_chains_issue_8451() {
        // `src/index.ts` wildcard-re-exports `src/utils/index.ts`, which
        // wildcard-re-exports `src/utils/misc/x.ts`. The terminal module's
        // exports reach the package boundary through the chain.
        let pkg = r#"{"name":"starlib","version":"1.0.0"}"#;
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            ("src/index.ts", "export * from './utils';\n"),
            ("src/utils/index.ts", "export * from './misc/x';\n"),
            ("src/utils/misc/x.ts", "export const deepThing = 1;\n"),
        ];

        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/utils/misc/x.ts");
        assert!(
            diags.is_empty(),
            "a chain of wildcard re-exports still ends at the published barrel: {diags:?}"
        );
    }

    #[test]
    fn wildcard_reexport_exemption_is_scoped_to_published_barrels_issue_8451() {
        // A feature-folder barrel is not a published entry, so wildcard-
        // re-exporting through it publishes nothing and the origin stays dead.
        let pkg = r#"{"name":"starlib","version":"1.0.0"}"#;
        let files: Vec<(&str, &str)> = vec![
            ("tsconfig.json", r#"{ "include": ["src"] }"#),
            ("src/index.ts", "export const root = 1;\n"),
            ("src/components/index.ts", "export * from './a';\n"),
            ("src/components/a.ts", "export const a = 2;\n"),
        ];

        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/components/a.ts");
        assert_eq!(
            diags.len(),
            1,
            "a nested barrel confers no published surface: {diags:?}"
        );
        assert!(diags[0].message.contains("`a`"), "{diags:?}");
    }

    #[test]
    fn dropping_the_wildcard_reexport_restores_the_diagnostic_issue_8451() {
        // Scoped to what the barrel actually forwards: with the `export *` gone,
        // `helper` reaches no consumer and is dead again.
        let pkg = r#"{"name":"starlib","version":"1.0.0"}"#;
        let mut files = wildcard_barrel_files();
        files[1].1 = "export { named } from './named';\n";

        let (_dir, diags) = run_on_project_with_pkg(Some(pkg), &files, "src/helper.ts");
        assert_eq!(
            diags.len(),
            1,
            "a module the barrel does not forward is still dead: {diags:?}"
        );
        assert!(diags[0].message.contains("`helper`"), "{diags:?}");
    }

    /// #8050's repro, reduced from `yudaocode/yudao-ui-admin-vue3`: the
    /// `AutoImport({ imports: … })` call lives in `build/vite/index.ts`, a
    /// directory the file walk excludes, and registers hooks under
    /// `src/hooks/web/` — no `composables`/`utils` segment anywhere.
    /// `auto_import_files` are staged on disk without being indexed, exactly as
    /// the real scan sees them.
    fn auto_import_files(imports_map: &str) -> Vec<(&'static str, String)> {
        vec![
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#.to_string(),
            ),
            (
                "build/vite/index.ts",
                format!(
                    "import AutoImport from 'unplugin-auto-import/vite'\n\
                     export function createVitePlugins() {{\n\
                     \x20 return [AutoImport({{ imports: ['vue', {imports_map}] }})]\n\
                     }}\n"
                ),
            ),
        ]
    }

    fn auto_import_sources() -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "src/hooks/web/useTable.ts",
                "export const useTable = (config: unknown) => ({ config });\n",
            ),
            (
                "src/hooks/web/useCrudSchemas.ts",
                "export const useCrudSchemas = (schema: unknown) => ({ allSchemas: schema });\n\
                 export const sortTableColumns = (a: number, b: number) => a - b;\n",
            ),
            (
                "src/views/activity.data.ts",
                "export const { allSchemas } = useCrudSchemas({ name: 'x' });\n\
                 export function buildTable() {\n  return useTable({ a: 1 });\n}\n",
            ),
            (
                "src/main.ts",
                "import { allSchemas, buildTable } from '@/views/activity.data';\n\
                 console.log(allSchemas, buildTable());\n",
            ),
        ]
    }

    fn run_with_auto_import_config(
        package_json: &str,
        imports_map: &str,
        target_rel: &str,
    ) -> (TempDir, Vec<Diagnostic>) {
        let mut extra: Vec<(&str, String)> = auto_import_files(imports_map);
        extra.push(("package.json", package_json.to_string()));
        let extra: Vec<(&str, &str)> = extra
            .iter()
            .map(|(rel, content)| (*rel, content.as_str()))
            .collect();
        run_on_project_with_extra(&extra, &auto_import_sources(), target_rel)
    }

    const AUTO_IMPORT_PKG: &str = r#"{"name":"admin","private":true,
        "devDependencies":{"unplugin-auto-import":"^0.16.0","vite":"^4.0.0"}}"#;
    const YUDAO_IMPORTS_MAP: &str =
        "{ '@/hooks/web/useTable': ['useTable'], '@/hooks/web/useCrudSchemas': ['useCrudSchemas'] }";

    #[test]
    fn no_fp_for_config_registered_auto_import_outside_composables_issue_8050() {
        // The plugin injects `useTable` / `useCrudSchemas` at every call site, so
        // no static import names them by design. The registration is read from
        // the configuration, so the hooks' directory does not matter.
        let (_d0, table) =
            run_with_auto_import_config(AUTO_IMPORT_PKG, YUDAO_IMPORTS_MAP, "src/hooks/web/useTable.ts");
        assert!(table.is_empty(), "a registered auto-import is live: {table:?}");

        // Precision: only the names the configuration lists. `sortTableColumns`
        // sits in a registered module but is not registered itself, so it is not
        // auto-imported and nothing else references it.
        let (_d1, schemas) = run_with_auto_import_config(
            AUTO_IMPORT_PKG,
            YUDAO_IMPORTS_MAP,
            "src/hooks/web/useCrudSchemas.ts",
        );
        assert_eq!(
            schemas.len(),
            1,
            "only the registered name is exempt: {schemas:?}"
        );
        assert!(schemas[0].message.contains("`sortTableColumns`"), "{schemas:?}");
    }

    #[test]
    fn auto_import_exemption_needs_the_module_in_the_config_issue_8050() {
        // The same tree with the plugin configured for a different module: the
        // exemption is driven by the configuration, not by the directory, so
        // `useTable` is dead again.
        let other_module = "{ '@/hooks/web/useMessage': ['useMessage'] }";
        let (_dir, diags) =
            run_with_auto_import_config(AUTO_IMPORT_PKG, other_module, "src/hooks/web/useTable.ts");
        assert_eq!(diags.len(), 1, "an unregistered module stays dead: {diags:?}");
        assert!(diags[0].message.contains("`useTable`"), "{diags:?}");
    }

    #[test]
    fn auto_import_exemption_needs_the_plugin_dependency_issue_8050() {
        // Without the dependency the `AutoImport` call is not this project's
        // build step, so the same configuration text confers nothing.
        let no_plugin = r#"{"name":"admin","private":true,"devDependencies":{"vite":"^4.0.0"}}"#;
        let (_dir, diags) =
            run_with_auto_import_config(no_plugin, YUDAO_IMPORTS_MAP, "src/hooks/web/useTable.ts");
        assert_eq!(diags.len(), 1, "no plugin dependency, no exemption: {diags:?}");
        assert!(diags[0].message.contains("`useTable`"), "{diags:?}");
    }
}
