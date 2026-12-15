//! ESLint core rules delegated to oxlint.

use crate::diagnostic::Severity;
use crate::rules::backend::{Backend, PostFilter};
use crate::rules::meta::RuleMeta;
use crate::rules::{RuleDef, TS_FAMILY, oxlint_and_clippy, oxlint_delegate};
use std::sync::Arc;

// comply-ignore: max-function-lines — this is a flat data table, not logic; splitting it would scatter related rule entries across files for no readability gain.
pub fn register_all() -> Vec<RuleDef> {
    vec![
        entry(
            "eqeqeq",
            "eqeqeq",
            Severity::Error,
            "Use === over == to avoid type coercion surprises.",
            "Replace `==` with `===` (and `!=` with `!==`). Loose equality \
             triggers implicit coercion rules that hide bugs.",
        ),
        entry(
            "no-var",
            "no-var",
            Severity::Error,
            "Never declare variables with `var`.",
            "Replace `var` with `const` (or `let` only when the binding \
             actually needs to be reassigned).",
        ),
        entry(
            "prefer-const",
            "prefer-const",
            Severity::Error,
            "Prefer `const` over `let` when the binding is never reassigned.",
            "Change `let` to `const` for bindings that are assigned once. \
             The intent becomes explicit and accidental reassignment becomes \
             a compile error.",
        ),
        entry_with_clippy(
            "no-else-return",
            "no-else-return",
            "clippy::redundant_else",
            Severity::Error,
            "Prefer guard clauses over else-after-return.",
            "Remove the `else` after a `return` and de-indent the trailing \
             block. Early returns keep the happy path at the leftmost level.",
        ),
        // `max-params` is handled natively — see `src/rules/max_params/`.
        // The native version exempts fixed-signature library callbacks
        // (TanStack Query `onError`/`queryFn`/etc.) and keeps the same
        // clippy delegation for Rust.
        entry_with_clippy(
            "max-depth",
            "max-depth",
            "clippy::excessive_nesting",
            Severity::Error,
            "Nesting beyond 2 levels is a smell.",
            "Flatten via early return, extract a helper, or invert the \
             condition. Deep nesting hides the happy path.",
        ),
        entry(
            "no-useless-catch",
            "no-useless-catch",
            Severity::Error,
            "A catch that only rethrows is pointless.",
            "If the catch block just rethrows the original error, remove it \
             — the error propagates identically without the ceremony.",
        ),
        // --- v1.1 additions ---
        // `id-length` is handled natively — see `src/rules/id_length/`.
        entry_with_filter(
            "no-param-reassign",
            "no-param-reassign",
            Severity::Error,
            "Reassigning function parameters mutates the caller's data.",
            "Copy the argument into a local `let` if you need to mutate it. \
             Mutating params silently surprises callers.",
            Some(Arc::new(NoParamReassignFilter)),
        ),
        entry(
            "no-empty",
            "no-empty",
            Severity::Error,
            "Empty blocks — including empty `catch` — must be justified.",
            "Either handle the case or add a comment naming why the block \
             is intentionally empty. Silent empty blocks rot into bugs.",
        ),
        // --- Biome-parity additions: rules Biome flags that comply lacked. ---
        entry(
            "no-self-assign",
            "no-self-assign",
            Severity::Error,
            "Assigning a variable to itself does nothing.",
            "Remove the `x = x` assignment or fix the typo — you likely \
             meant a different value or property.",
        ),
        entry(
            "max-nested-callbacks",
            "max-nested-callbacks",
            Severity::Error,
            "Deeply nested callbacks are unreadable.",
            "Flatten nested callbacks by extracting named functions or \
             switching to async/await. Past three levels the control flow \
             is hard to follow.",
        ),
        entry(
            "no-dupe-keys",
            "no-dupe-keys",
            Severity::Error,
            "Duplicate object keys silently overwrite each other.",
            "Remove or rename the duplicate key. Later keys win, so the \
             earlier value is silently discarded.",
        ),
        entry(
            "no-import-assign",
            "no-import-assign",
            Severity::Error,
            "Imported bindings are read-only.",
            "Don't assign to an imported binding or namespace. Imports are \
             immutable live bindings; assigning to them throws in modules.",
        ),
        entry_with_filter(
            "no-template-curly-in-string",
            "no-template-curly-in-string",
            Severity::Error,
            "`${...}` in a regular string is not interpolated.",
            "Switch the quotes to backticks to make it a template literal, \
             or remove the `${}` if it was meant literally. In a normal \
             string it stays verbatim text.",
            Some(Arc::new(NoTemplateCurlyInStringFilter)),
        ),
        entry(
            "no-sequences",
            "no-sequences",
            Severity::Error,
            "The comma operator hides multiple expressions in one.",
            "Split comma-separated expressions into separate statements. \
             The comma operator evaluates each and returns the last, which \
             surprises most readers.",
        ),
        entry(
            "no-extra-label",
            "no-extra-label",
            Severity::Error,
            "A label on a loop with no nested target is useless.",
            "Remove the label when `break`/`continue` would target the same \
             loop anyway. Labels only earn their keep when breaking out of \
             an outer loop.",
        ),
        entry(
            "constructor-super",
            "constructor-super",
            Severity::Error,
            "Derived classes must call `super()`; base classes must not.",
            "Add a `super(...)` call in any class that `extends` another, \
             and remove `super()` from classes with no superclass. The \
             wrong shape throws at runtime.",
        ),
        entry(
            "no-setter-return",
            "no-setter-return",
            Severity::Error,
            "A setter's return value is discarded.",
            "Remove the `return value` from the setter — it has no effect. \
             Use a plain method if you need to return something.",
        ),
        entry(
            "no-async-promise-executor",
            "no-async-promise-executor",
            Severity::Error,
            "The `Promise` executor must not be `async`.",
            "Remove `async` from the `new Promise(async (resolve) => ...)` \
             executor. Errors thrown inside an async executor are swallowed \
             and never reject the promise.",
        ),
        entry(
            "no-duplicate-case",
            "no-duplicate-case",
            Severity::Error,
            "Duplicate `case` labels make later branches dead.",
            "Remove or correct the duplicate `case` value. The second \
             identical label can never be reached.",
        ),
        entry(
            "no-div-regex",
            "no-div-regex",
            Severity::Error,
            "A regex starting with `/=` reads like a division.",
            "Escape the leading equals sign as `/\\=.../`. A bare `/=` at \
             the start of a regex literal is easy to misread as the `/=` \
             operator.",
        ),
        entry(
            "no-lone-blocks",
            "no-lone-blocks",
            Severity::Error,
            "A standalone block with no block-scoped declarations is dead \
             structure.",
            "Remove the redundant `{ }`. A bare block only matters when it \
             scopes `let`/`const`/`class`; otherwise it just adds \
             indentation.",
        ),
        entry(
            "no-const-assign",
            "no-const-assign",
            Severity::Error,
            "A `const` binding cannot be reassigned.",
            "Reassigning a `const` throws a TypeError at runtime. Declare \
             the variable with `let` if it genuinely needs to change.",
        ),
        entry(
            "no-multi-assign",
            "no-multi-assign",
            Severity::Error,
            "Chained assignments hide what is being set.",
            "Split `a = b = c` into separate statements. Chained assignment \
             obscures which variables are declared and which are mutated.",
        ),
        entry_with_filter(
            "no-console",
            "no-console",
            Severity::Error,
            "`console` calls leak into production.",
            "Remove the `console.*` call or route it through a real logger. \
             Stray console output clutters production logs and can leak \
             data.",
            Some(Arc::new(NoConsoleFilter)),
        ),
        entry(
            "no-fallthrough",
            "no-fallthrough",
            Severity::Error,
            "A `switch` case must not silently fall through.",
            "Add a `break`/`return`, or an explicit `// fallthrough` \
             comment when it is intentional. Accidental fallthrough runs \
             the next case's code.",
        ),
        entry(
            "no-self-compare",
            "no-self-compare",
            Severity::Error,
            "Comparing a value with itself is trivially true or false.",
            "Replace `x === x` with the intended operands. The only real \
             use, NaN detection, is clearer as `Number.isNaN(x)`.",
        ),
        entry(
            "no-useless-rename",
            "no-useless-rename",
            Severity::Error,
            "Renaming a binding to the same name is redundant.",
            "Simplify `{ foo: foo }` to `{ foo }` in imports, exports, and \
             destructuring. Renaming a binding to itself is pure noise.",
        ),
        entry(
            "vars-on-top",
            "vars-on-top",
            Severity::Error,
            "`var` declarations should sit at the top of their scope.",
            "Move `var` declarations to the top of the function so the code \
             matches their hoisted semantics — or better, switch to \
             `let`/`const`.",
        ),
        entry(
            "no-multi-str",
            "no-multi-str",
            Severity::Error,
            "Escaping a newline to span a string is error-prone.",
            "Use a template literal or string concatenation instead of a \
             `\\` line continuation. A trailing space after the backslash \
             silently breaks it.",
        ),
        entry(
            "operator-assignment",
            "operator-assignment",
            Severity::Error,
            "Prefer compound assignment operators.",
            "Replace `x = x + 1` with `x += 1`, and likewise for the other \
             operators. Shorthand states the intent and avoids repeating \
             the target.",
        ),
        entry(
            "no-constant-binary-expression",
            "no-constant-binary-expression",
            Severity::Error,
            "A binary expression with a constant operand has no effect.",
            "Fix the expression — a constant side means a comparison or \
             short-circuit always resolves the same way, which is usually a \
             typo such as `a === b === c`.",
        ),
        entry(
            "no-func-assign",
            "no-func-assign",
            Severity::Error,
            "A function declaration must not be reassigned.",
            "Don't assign to the name of a `function` declaration. \
             Overwriting it is almost always a bug; use a separate variable \
             instead.",
        ),
        entry(
            "no-irregular-whitespace",
            "no-irregular-whitespace",
            Severity::Error,
            "Irregular whitespace characters break tooling.",
            "Replace non-standard whitespace such as a non-breaking or \
             zero-width space with a regular space. Invisible characters \
             cause confusing parse and diff errors.",
        ),
        entry_with_filter(
            "no-unassigned-vars",
            "no-unassigned-vars",
            Severity::Error,
            "A variable that is read but never assigned is always \
             undefined.",
            "Assign the variable a value or remove it. A `let`/`var` that \
             is only ever read holds `undefined`, usually a forgotten \
             assignment.",
            Some(Arc::new(NoUnassignedVarsFilter)),
        ),
        entry(
            "no-empty-pattern",
            "no-empty-pattern",
            Severity::Error,
            "An empty destructuring pattern binds nothing.",
            "Replace the empty `{}`/`[]` with the names you meant to \
             extract, or drop the destructuring. `const {} = x` is almost \
             always a mistake.",
        ),
        entry_with_filter(
            "no-new",
            "no-new",
            Severity::Error,
            "`new` used only for side effects throws the object away.",
            "Assign the `new X()` result to a variable, or call a plain \
             function if you only want side effects. A bare `new` signals a \
             misused constructor.",
            Some(Arc::new(NoNewFilter)),
        ),
        entry_with_filter(
            "no-dupe-else-if",
            "no-dupe-else-if",
            Severity::Error,
            "An `else if` condition already covered by an earlier branch \
             never runs.",
            "Change or remove the `else if` condition. An earlier branch of \
             the chain already matches every case it covers, so its body is \
             dead code.",
            Some(Arc::new(NoDupeElseIfFilter)),
        ),
        entry(
            "no-ex-assign",
            "no-ex-assign",
            Severity::Error,
            "Don't reassign the caught exception.",
            "Use a new local variable instead of assigning to the `catch \
             (e)` binding. Overwriting it loses the original error and \
             confuses debugging.",
        ),
        entry(
            "no-label-var",
            "no-label-var",
            Severity::Error,
            "A label must not share a name with an in-scope variable.",
            "Rename the label or the variable. Reusing the same name makes \
             `break name` ambiguous to readers.",
        ),
        entry(
            "no-unreachable",
            "no-unreachable",
            Severity::Error,
            "Code after a terminating statement never runs.",
            "Remove the unreachable statements after a \
             `return`/`throw`/`break`/`continue`, or fix the control flow \
             that strands them.",
        ),
        entry(
            "no-unused-labels",
            "no-unused-labels",
            Severity::Error,
            "A label that is never referenced is dead.",
            "Remove the unused label. If you meant to jump to it, add the \
             matching `break`/`continue`.",
        ),
        entry(
            "no-class-assign",
            "no-class-assign",
            Severity::Error,
            "A class binding must not be reassigned.",
            "Don't assign to a `class` declaration's name. Reassigning it \
             shadows the class and is almost always a mistake.",
        ),
        entry(
            "no-debugger",
            "no-debugger",
            Severity::Error,
            "`debugger` statements must not be committed.",
            "Remove the `debugger` statement. It halts execution wherever \
             devtools are open and never belongs in shipped code.",
        ),
        entry(
            "no-obj-calls",
            "no-obj-calls",
            Severity::Error,
            "Global namespace objects are not callable.",
            "Don't call `Math()`, `JSON()`, `Reflect()`, and the like — \
             they are namespaces, not functions, so calling them throws a \
             TypeError.",
        ),
        entry(
            "no-this-before-super",
            "no-this-before-super",
            Severity::Error,
            "`this` must not be used before `super()` in a derived \
             constructor.",
            "Move every `this` access after the `super()` call. Touching \
             `this` before the base constructor runs throws a \
             ReferenceError.",
        ),
        entry(
            "yoda",
            "yoda",
            Severity::Error,
            "Yoda conditions read backwards.",
            "Write `value === 'literal'`, not `'literal' === value`. \
             Putting the variable first reads naturally.",
        ),
        entry(
            "object-shorthand",
            "object-shorthand",
            Severity::Error,
            "Use shorthand for object properties and methods.",
            "Write `{ foo }` instead of `{ foo: foo }` and `{ method() {} \
             }` instead of `{ method: function () {} }`. Shorthand is the \
             consistent, modern form.",
        ),
        entry(
            "no-alert",
            "no-alert",
            Severity::Error,
            "`alert`, `confirm`, and `prompt` block the UI thread.",
            "Replace `alert`/`confirm`/`prompt` with a non-blocking UI \
             component. These browser dialogs freeze the page and rarely \
             belong in shipped code.",
        ),
        entry(
            "no-extra-boolean-cast",
            "no-extra-boolean-cast",
            Severity::Error,
            "Redundant boolean casts add noise.",
            "Drop the extra `!!` or `Boolean()` in a context that already \
             coerces to boolean, such as an `if` condition. It is pure \
             noise.",
        ),
        entry(
            "symbol-description",
            "symbol-description",
            Severity::Error,
            "Every `Symbol()` should carry a description.",
            "Pass a description to `Symbol('...')`. The description is the \
             only thing that identifies a symbol when debugging.",
        ),
        entry(
            "no-compare-neg-zero",
            "no-compare-neg-zero",
            Severity::Error,
            "Comparing against `-0` is misleading.",
            "Replace `x === -0` with `Object.is(x, -0)`. The `===` operator \
             treats `-0` and `0` as equal, so the comparison never does \
             what it looks like.",
        ),
        entry(
            "no-eq-null",
            "no-eq-null",
            Severity::Error,
            "Use `===`/`!==` when comparing with `null`.",
            "Replace `== null` with `=== null`. Loose `== null` quietly \
             matches both `null` and `undefined`; make that intent explicit \
             instead.",
        ),
    ]
}

// Entry-builder helpers used by `register_all` above.

fn entry(
    id: &'static str,
    oxlint_key: &'static str,
    severity: Severity,
    description: &'static str,
    remediation: &'static str,
) -> RuleDef {
    oxlint_delegate(
        RuleMeta {
            id,
            description,
            remediation,
            severity,
            doc_url: None,
            categories: &["typescript"],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        },
        oxlint_key,
        TS_FAMILY,
    )
}

/// Same shape as `entry()` but also binds the rule to a clippy lint on Rust.
fn entry_with_clippy(
    id: &'static str,
    oxlint_key: &'static str,
    clippy_lint: &'static str,
    severity: Severity,
    description: &'static str,
    remediation: &'static str,
) -> RuleDef {
    oxlint_and_clippy(
        RuleMeta {
            id,
            description,
            remediation,
            severity,
            doc_url: None,
            categories: &["typescript"],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        },
        oxlint_key,
        clippy_lint,
    )
}

/// Same shape as `entry()` but attaches a `PostFilter` to the oxlint backend.
fn entry_with_filter(
    id: &'static str,
    oxlint_key: &'static str,
    severity: Severity,
    description: &'static str,
    remediation: &'static str,
    post_filter: Option<Arc<dyn PostFilter>>,
) -> RuleDef {
    RuleDef {
        meta: RuleMeta {
            id,
            description,
            remediation,
            severity,
            doc_url: None,
            categories: &["typescript"],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        },
        backends: TS_FAMILY
            .iter()
            .map(|&lang| {
                (
                    lang,
                    Backend::Oxlint {
                        rule: oxlint_key,
                        post_filter: post_filter.as_ref().map(Arc::clone),
                    },
                )
            })
            .collect(),
    }
}

// ── no-console post-filter ─────────────────────────────────────────────────
//
// `console` is the wrong tool on the server (a structured logger should be
// used) but the correct, standard output primitive in two cases this filter
// drops the diagnostic for:
//
// 1. The file is browser-targeted, where no server logger exists. A file is
//    browser-targeted when any of these hold:
//    a. Its extension is `tsx`/`jsx` (JSX renders into the DOM).
//    b. It carries a `"use client"` / `'use client'` directive.
//    c. It imports a browser-only frontend package (see `BROWSER_PACKAGES`).
//       `react-dom/server` is server-side rendering and is not a browser signal.
//
// 2. The file runs in a terminal, where its output *is* its interface:
//    a. The nearest `package.json` declares a `bin` entry — the file belongs to
//       a CLI-tool package whose product is terminal output, so `console.log` /
//       `console.error` are the deliberate stdout/stderr API, not stray debug
//       logging. This matches how teams disable `no-console` for CLI packages.
//    b. The file is repo automation: a `package.json` `scripts` entry names it,
//       or only such entries import it (`ProjectCtx::is_script_tooling_module`).
//       A `npm run build` task's progress and warnings are what the developer
//       reads in the terminal; there is no log sink to route them to.
//    c. The file is a benchmark harness, whose printed measurements are the
//       entire product of running it, or it sits in a top-level CLI/automation
//       directory of the project, executed directly and never imported.
//
// A third drop is about the `console` member itself rather than the file: the
// diagnostic survives only when the member is *invoked*. Reading the reference
// (`const orig = console.warn`) or writing over it (`console.warn = jest.fn()`,
// the test mock install/restore idiom) moves the function around without
// writing anything, so there is no output to remove.
//
// Stray `console.*` calls are still flagged everywhere stdout is not the
// product (web bundles, libraries, server code without a `bin`).

struct NoConsoleFilter;

impl PostFilter for NoConsoleFilter {
    fn keep(&self, diag: &crate::diagnostic::Diagnostic, source: Option<&str>) -> bool {
        if is_browser_targeted(&diag.path, source)
            || crate::rules::path_utils::is_benchmark_path(&diag.path)
        {
            return false;
        }
        let Some(src) = source else {
            return true;
        };
        let Some(offset) = byte_offset(src, diag.line, diag.column) else {
            return true;
        };
        console_member_at_offset_is_invoked(src, &diag.path, offset)
    }

    fn keep_with_project(
        &self,
        diag: &crate::diagnostic::Diagnostic,
        source: Option<&str>,
        project: &crate::project::ProjectCtx,
    ) -> bool {
        if is_cli_tool_package(&diag.path, project)
            || project.is_script_tooling_module(&diag.path)
            || is_in_top_level_script_dir(&diag.path, project)
        {
            return false;
        }
        self.keep(diag, source)
    }
}

/// True when `path` sits in a top-level CLI/automation/benchmark directory of
/// the project (`<root>/scripts/`, `<root>/bin/`, `<root>/benchmarks/`, …).
/// Those files are run directly by a shell or a build runner, so the terminal is
/// the only place their output can go. Anchored at the project root, so a nested
/// `src/scripts/util.ts` library helper stays subject to the rule.
fn is_in_top_level_script_dir(
    path: &std::path::Path,
    project: &crate::project::ProjectCtx,
) -> bool {
    project
        .project_root
        .as_deref()
        .is_some_and(|root| crate::rules::path_utils::is_top_level_script_dir_path(path, root))
}

/// Re-parse `src` and report whether the `console.<member>` expression covering
/// byte `offset` (the position oxlint anchors a `no-console` diagnostic on — the
/// `console` identifier) is invoked: it is the callee of a call
/// (`console.log(x)`, `console['log'](x)`), the tag of a tagged template, or the
/// root of a property chain that is (`console.log.apply(null, args)`).
///
/// Only an invocation writes to the console. The same member expression in any
/// other role — assignment target (`console.warn = jest.fn()`), read into a
/// binding (`const orig = console.warn`), argument — passes the function around
/// without producing output, so nothing is there to remove. Returns `true` when
/// no `console` member expression covers the offset, so an unresolved position
/// keeps the diagnostic.
fn console_member_at_offset_is_invoked(src: &str, path: &std::path::Path, offset: usize) -> bool {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::GetSpan;

    let allocator = Allocator::default();
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let parse_ret = Parser::new(&allocator, src, source_type).parse();
    let semantic = SemanticBuilder::new().build(&parse_ret.program).semantic;

    // The smallest `console.*` member expression covering the offset is the one
    // oxlint flagged; in `console.log.apply(…)` the outer `.apply` access is not
    // rooted on the `console` identifier, so the object filter already pins the
    // inner one.
    let offset = offset as u32;
    let target = semantic
        .nodes()
        .iter()
        .filter(|node| is_console_member_expression(node.kind()))
        .filter(|node| {
            let span = node.kind().span();
            span.start <= offset && offset < span.end
        })
        .min_by_key(|node| node.kind().span().size());
    let Some(target) = target else {
        return true;
    };
    member_chain_is_invoked(target, &semantic)
}

/// True when `kind` is a member expression whose object is the `console`
/// identifier — `console.warn` and `console['warn']` alike.
fn is_console_member_expression(kind: crate::rules::backend::AstKind) -> bool {
    use crate::rules::backend::AstKind;
    use oxc_ast::ast::Expression;

    let object = match kind {
        AstKind::StaticMemberExpression(member) => &member.object,
        AstKind::ComputedMemberExpression(member) => &member.object,
        _ => return false,
    };
    matches!(object, Expression::Identifier(ident) if ident.name == "console")
}

/// True when `member` — or the property-access chain rooted on it — is invoked.
/// Walks up while each parent is a member expression reading the current node as
/// its object (`console.log` → `console.log.apply`), then reports whether that
/// top node sits in callee or tag position.
fn member_chain_is_invoked(
    member: &oxc_semantic::AstNode,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    use crate::rules::backend::AstKind;
    use oxc_span::GetSpan;

    let nodes = semantic.nodes();
    let mut current = member;
    loop {
        let span = current.kind().span();
        let parent = nodes.parent_node(current.id());
        match parent.kind() {
            AstKind::CallExpression(call) => return call.callee.span() == span,
            AstKind::TaggedTemplateExpression(tagged) => return tagged.tag.span() == span,
            AstKind::StaticMemberExpression(outer) if outer.object.span() == span => {}
            AstKind::ComputedMemberExpression(outer) if outer.object.span() == span => {}
            _ => return false,
        }
        current = parent;
    }
}

/// True when the nearest `package.json` to `path` declares a `bin` field — the
/// file is part of a CLI-tool package whose stdout/stderr is its product, so
/// `console.*` is the intended output API.
fn is_cli_tool_package(path: &std::path::Path, project: &crate::project::ProjectCtx) -> bool {
    project
        .nearest_package_json(path)
        .is_some_and(|pkg| pkg.has_bin)
}

/// Browser-only frontend packages: importing one means the file runs in a
/// browser, where `console` is the standard logging primitive.
const BROWSER_PACKAGES: &[&str] = &[
    "react",
    "react-dom",
    "preact",
    "solid-js",
    "vue",
    "@sentry/react",
    "@sentry/browser",
    "@sentry/vue",
    "@tanstack/react-router",
];

fn is_browser_targeted(path: &std::path::Path, source: Option<&str>) -> bool {
    if matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("tsx") | Some("jsx")
    ) {
        return true;
    }
    let Some(src) = source else {
        return false;
    };
    if src.contains("\"use client\"") || src.contains("'use client'") {
        return true;
    }
    import_specifiers(src).any(is_browser_package)
}

fn is_browser_package(spec: &str) -> bool {
    if spec.starts_with("react-dom/server") {
        return false;
    }
    BROWSER_PACKAGES
        .iter()
        .any(|&pkg| spec == pkg || spec.starts_with(&format!("{pkg}/")))
}

/// Yields each module specifier referenced by `from "..."`, bare
/// `import "..."`, `require("...")`, and dynamic `import("...")`.
///
/// Only lines that look like a module-loading statement are scanned, so a
/// `from "vue"` that merely appears inside a string or template literal is not
/// mistaken for an import.
fn import_specifiers(src: &str) -> impl Iterator<Item = &str> {
    src.lines().filter_map(line_specifier)
}

/// Extracts the module specifier from a single import-like line, if any.
fn line_specifier(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let looks_like_import =
        trimmed.starts_with("import") || line.contains("import(") || line.contains("require(");
    if !looks_like_import {
        return None;
    }
    const MARKERS: &[&str] = &["from ", "import ", "import(", "require("];
    let mut rest = line;
    loop {
        let (marker_pos, marker) = MARKERS
            .iter()
            .filter_map(|&m| rest.find(m).map(|p| (p, m)))
            .min_by_key(|&(p, _)| p)?;
        let after_marker = &rest[marker_pos + marker.len()..];
        let candidate = after_marker.trim_start_matches(['(', ' ']);
        rest = after_marker;
        if let Some(spec) = quoted_specifier(candidate) {
            return Some(spec);
        }
    }
}

/// Extracts the contents of a leading `"..."` / `'...'` string literal.
fn quoted_specifier(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let quote = *bytes.first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let end = s[1..].find(quote as char)?;
    Some(&s[1..1 + end])
}

// ── no-template-curly-in-string post-filter ────────────────────────────────
//
// The rule flags `${...}` inside a regular (non-template) string, where the
// real bug is a single/double-quoted string that should have been a backtick
// template literal: `"Hi ${name}"`. The rule's premise is that the author meant
// to interpolate an *in-scope* binding but forgot the backticks.
//
// Two false positives are dropped:
//
//   1. Code-as-data registries (e.g. shadcn-vue's `registry-examples.ts`) store
//      source code as JSON string data. That source frequently contains a
//      *backtick* template literal — `` `$ ${expr}` `` — and the `${...}` there
//      is intentional code-as-data, not a non-interpolated placeholder. Dropped
//      when a backtick precedes the `${`, i.e. the placeholder is bracketed by
//      an embedded template literal.
//
//   2. Library DSL placeholders (e.g. DynamoDB OneTable schemas:
//      `pk: {value: 'user#${email}'}`) where `${field}` is the library's own
//      runtime-substitution syntax, not JS interpolation. The tell: the
//      identifier inside `${...}` resolves to no binding in scope at that
//      location. Converting to a backtick template literal would interpolate
//      nothing (or a different in-scope `email`), so it cannot be the
//      forgot-backticks mistake — it's an intentional literal placeholder. This
//      generalizes to any DSL using `${}` with non-variable placeholders.
//
// A genuine `const name = ...; "Hi ${name}"` bug — `name` resolves to an
// in-scope binding — is still flagged.
//
// Load-bearing oxlint contract: the diagnostic's `(line, column)` points at the
// opening quote of the string literal, and `column` is a 1-based UTF-8 byte
// offset. A wrong assumption fails safe — the position lands off the quote,
// `string_literal_at` returns `None` (or no `StringLiteral` node starts at the
// offset), and the diagnostic is kept, never masked.

struct NoTemplateCurlyInStringFilter;

impl PostFilter for NoTemplateCurlyInStringFilter {
    fn keep(&self, diag: &crate::diagnostic::Diagnostic, source: Option<&str>) -> bool {
        let Some(src) = source else {
            return true;
        };
        let Some(content) = string_literal_at(src, diag.line, diag.column) else {
            return true;
        };
        if has_backtick_before_placeholder(content) {
            return false;
        }
        let Some(offset) = byte_offset(src, diag.line, diag.column) else {
            return true;
        };
        any_placeholder_resolves_to_binding(src, &diag.path, offset)
    }
}

/// Byte offset of the `(line, column)` position (both 1-based) into `src`.
fn byte_offset(src: &str, line: usize, column: usize) -> Option<usize> {
    let mut lines = src.split_inclusive('\n');
    let preceding: usize = lines
        .by_ref()
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let content_len = lines.next()?.trim_end_matches(['\r', '\n']).len();
    preceding.checked_add(column.checked_sub(1)?.min(content_len))
}

/// Extracts the raw content of the string literal whose opening quote sits at
/// `(line, column)` — the position oxlint reports for this rule. Scans forward
/// from the opening quote to its matching close, honoring `\`-escapes (so an
/// escaped quote inside the value does not end it). Returns `None` if the
/// position is not on a `"`/`'` quote or the string is unterminated.
fn string_literal_at(src: &str, line: usize, column: usize) -> Option<&str> {
    let start = byte_offset(src, line, column)?;
    let bytes = src.as_bytes();
    let quote = *bytes.get(start)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => return Some(&src[start + 1..i]),
            _ => i += 1,
        }
    }
    None
}

/// True when a backtick appears before the first `${` placeholder in `content`,
/// i.e. the placeholder is inside an embedded template literal (code-as-data),
/// not an accidentally non-interpolated regular string.
fn has_backtick_before_placeholder(content: &str) -> bool {
    let Some(placeholder) = content.find("${") else {
        return false;
    };
    content[..placeholder].contains('`')
}

/// Re-parse `src` and report whether any `${...}` placeholder in the string
/// literal whose opening quote sits at byte `offset` references an in-scope
/// binding (variable / parameter / import) at that location.
///
/// `true` (keep the diagnostic) means the placeholder *would* interpolate a real
/// binding had backticks been used — the genuine forgot-backticks bug. `false`
/// (drop) means no placeholder resolves to anything in scope, so the `${...}` is
/// an intentional library-DSL literal placeholder. Failing safe: if the source
/// is unreadable, the position does not land on a `StringLiteral`, or no
/// placeholder holds a parseable leading identifier, returns `true` (keep).
fn any_placeholder_resolves_to_binding(src: &str, path: &std::path::Path, offset: usize) -> bool {
    use oxc_allocator::Allocator;
    use oxc_ast::AstKind;
    use oxc_parser::Parser;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::GetSpan;

    let allocator = Allocator::default();
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let parse_ret = Parser::new(&allocator, src, source_type).parse();
    let semantic = SemanticBuilder::new().build(&parse_ret.program).semantic;

    // The smallest `StringLiteral` whose span covers the diagnostic offset is the
    // one oxlint flagged; its span includes the opening quote, so the reported
    // position lands at (or just inside) the literal. A position that resolves to
    // no `StringLiteral` keeps the diagnostic — never a wrong drop.
    let offset = offset as u32;
    let Some(node) = semantic
        .nodes()
        .iter()
        .filter(|node| matches!(node.kind(), AstKind::StringLiteral(_)))
        .filter(|node| {
            let span = node.kind().span();
            span.start <= offset && offset < span.end
        })
        .min_by_key(|node| node.kind().span().size())
    else {
        return true;
    };
    let AstKind::StringLiteral(lit) = node.kind() else {
        return true;
    };

    let scoping = semantic.scoping();
    let scope_id = node.scope_id();
    let mut saw_identifier = false;
    for name in placeholder_leading_identifiers(lit.value.as_str()) {
        saw_identifier = true;
        if scoping
            .find_binding(scope_id, oxc_str::Ident::from(name))
            .is_some()
        {
            return true;
        }
    }
    // No placeholder resolves to a binding: drop only when at least one carried a
    // parseable identifier (a DSL placeholder). With no identifier at all there
    // is nothing to judge, so keep.
    !saw_identifier
}

/// Yields the leading identifier of each `${...}` placeholder in `value`, e.g.
/// `email` from `${email}`, `user` from `${user.id}`. A placeholder whose
/// expression does not start with an identifier (`${1 + 2}`, `${ }`) yields
/// nothing. The leading identifier is what a template literal would resolve
/// first, so it is the binding the forgot-backticks bug would interpolate.
fn placeholder_leading_identifiers(value: &str) -> impl Iterator<Item = &str> {
    let mut rest = value;
    std::iter::from_fn(move || {
        loop {
            let start = rest.find("${")?;
            let after = &rest[start + 2..];
            let trimmed = after.trim_start();
            let len = trimmed
                .char_indices()
                .take_while(|&(i, c)| {
                    if i == 0 {
                        c == '_' || c == '$' || c.is_alphabetic()
                    } else {
                        c == '_' || c == '$' || c.is_alphanumeric()
                    }
                })
                .map(|(i, c)| i + c.len_utf8())
                .last()
                .unwrap_or(0);
            rest = after;
            if len > 0 {
                return Some(&trimmed[..len]);
            }
        }
    })
}

/// Drops exact duplicates: native `no-identical-conditions` already reports them.
struct NoDupeElseIfFilter;

impl PostFilter for NoDupeElseIfFilter {
    fn keep(&self, diag: &crate::diagnostic::Diagnostic, source: Option<&str>) -> bool {
        let Some(src) = source else {
            return true;
        };
        let Some(offset) =
            byte_offset(src, diag.line, diag.column).and_then(|o| u32::try_from(o).ok())
        else {
            return true;
        };
        !is_in_identical_condition(src, &diag.path, offset)
    }
}

/// True when byte `offset` falls inside a condition `no-identical-conditions` flags.
fn is_in_identical_condition(src: &str, path: &std::path::Path, offset: u32) -> bool {
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    crate::oxc_helpers::with_semantic(src, source_type, |semantic| {
        semantic.nodes().iter().any(|node| {
            crate::rules::no_identical_conditions::duplicate_condition_spans(node, semantic, src)
                .iter()
                .any(|span| span.start <= offset && offset < span.end)
        })
    })
}

// ── no-new post-filter ──────────────────────────────────────────────────────
//
// `no-new` flags any `new X()` used as a statement (result discarded), reading
// it as a constructor misused for side effects. Two discards are legitimate and
// dropped here:
//
//   1. Throw-assertion callback: the test asserts that *constructing* `X`
//      throws, so the new value is meant to be thrown away
//      (`expect(() => { new Foo() }).to.throw()`,
//      `assert.throws(() => { new Foo() })`, Jest `.toThrow()`).
//   2. Try/catch feature-detection probe: the `new X()` statement sits directly
//      in the `try` block of a `try`/`catch`, where the constructor's throw is
//      the probe signal and the instance is intentionally discarded
//      (`try { new WebAssembly.Module(bytes); } catch { /* unsupported */ }`).
//      The surrounding `catch` is what proves the author relies on the throw.
//
// Unlike the native `no-constructor-side-effects` rule, the delegated diagnostic
// arrives from oxlint with no AST, so the filter re-parses the file and locates
// the `NewExpression` at the diagnostic position, then runs the structural
// checks. A genuine side-effect-only `new Foo();` outside any throw assertion or
// try/catch is still flagged, as is a `new Foo();` in a try block with no catch
// handler (a `finally`-only try is resource cleanup, not a throw probe). Failing
// safe: if the source is unreadable or the position does not resolve to a
// `NewExpression`, the diagnostic is kept.

struct NoNewFilter;

impl PostFilter for NoNewFilter {
    fn keep(&self, diag: &crate::diagnostic::Diagnostic, source: Option<&str>) -> bool {
        let Some(src) = source else {
            return true;
        };
        let Some(offset) = byte_offset(src, diag.line, diag.column) else {
            return true;
        };
        !new_at_offset_is_exempt(src, &diag.path, offset)
    }
}

/// Re-parse `src` and report whether the `NewExpression` covering byte `offset`
/// (the position oxlint reports for a `no-new` diagnostic — the `new` keyword)
/// is a legitimate discard: the subject of a throw assertion or a statement of a
/// try/catch feature-detection probe. Returns `false` when no
/// `NewExpression` covers the offset, so an unresolved position keeps the
/// diagnostic.
fn new_at_offset_is_exempt(src: &str, path: &std::path::Path, offset: usize) -> bool {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::GetSpan;

    let allocator = Allocator::default();
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let parse_ret = Parser::new(&allocator, src, source_type).parse();
    let semantic = SemanticBuilder::new().build(&parse_ret.program).semantic;

    // The smallest `NewExpression` whose span contains the diagnostic offset is
    // the one oxlint flagged; nested `new` arguments would have wider-or-equal
    // outer spans, so the minimal span is the precise match.
    let offset = offset as u32;
    let target = semantic
        .nodes()
        .iter()
        .filter(|node| {
            matches!(
                node.kind(),
                crate::rules::backend::AstKind::NewExpression(_)
            )
        })
        .filter(|node| {
            let span = node.kind().span();
            span.start <= offset && offset < span.end
        })
        .min_by_key(|node| node.kind().span().size());
    let Some(target) = target else {
        return false;
    };
    crate::rules::throw_assertion::new_is_throw_assertion_subject(target.id(), &semantic)
        || new_is_try_catch_probe(target.id(), &semantic)
}

/// True when the `NewExpression` identified by `new_node_id` is the expression
/// of an `ExpressionStatement` that is a statement of a `try` block whose
/// `TryStatement` has a `catch` handler. The constructor's throw-or-not is the
/// probe signal there, so discarding the instance is intentional.
///
/// Restricted to the `try` block itself: a `new` in the `catch` body sits under
/// a `CatchClause` (not the `TryStatement`), and a `finally`-only try has no
/// handler, so neither is exempted.
fn new_is_try_catch_probe(
    new_node_id: oxc_semantic::NodeId,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    use crate::rules::backend::AstKind;

    let nodes = semantic.nodes();
    let stmt = nodes.parent_node(new_node_id);
    if !matches!(stmt.kind(), AstKind::ExpressionStatement(_)) {
        return false;
    }
    let block_node = nodes.parent_node(stmt.id());
    let AstKind::BlockStatement(block) = block_node.kind() else {
        return false;
    };
    let AstKind::TryStatement(try_stmt) = nodes.parent_node(block_node.id()).kind() else {
        return false;
    };
    // The try block and the `finally` block are both direct `BlockStatement`
    // children of the `TryStatement` (the catch body hangs off a `CatchClause`),
    // so confirm by identity that this is the `try` block, not the finalizer.
    try_stmt.handler.is_some() && std::ptr::eq(try_stmt.block.as_ref(), block)
}

// ── no-unassigned-vars post-filter ──────────────────────────────────────────
//
// `no-unassigned-vars` flags a `let`/`var` that is read but never assigned. The
// false positive: a TypeScript definite-assignment assertion (`let x!: T`). The
// `!` is the developer's explicit promise to the type checker that the binding
// is assigned before it is read through a channel the analyzer cannot see —
// e.g. a JSX/Solid `ref={el => (x = el)}` callback that populates a DOM
// reference at mount time. The `!` is the canonical opt-out signal, so a
// declarator carrying it must not be reported.
//
// The delegated diagnostic arrives from oxlint with no AST, anchored on the
// binding identifier. The filter re-parses the file, finds the
// `VariableDeclarator` covering that position, and drops the diagnostic when
// its `definite` flag (the `!`) is set. A plain `let x: T;` with no `!` and
// never assigned is still flagged. Failing safe: if the source is unreadable or
// the position does not resolve to a declarator, the diagnostic is kept.

struct NoUnassignedVarsFilter;

impl PostFilter for NoUnassignedVarsFilter {
    fn keep(&self, diag: &crate::diagnostic::Diagnostic, source: Option<&str>) -> bool {
        let Some(src) = source else {
            return true;
        };
        let Some(offset) = byte_offset(src, diag.line, diag.column) else {
            return true;
        };
        !declarator_at_offset_is_definite(src, &diag.path, offset)
    }
}

/// Re-parse `src` and report whether the `VariableDeclarator` covering byte
/// `offset` (the binding-identifier position oxlint reports for a
/// `no-unassigned-vars` diagnostic) carries a definite-assignment assertion
/// (`let x!: T`). Returns `false` when no declarator covers the offset, so an
/// unresolved position keeps the diagnostic.
fn declarator_at_offset_is_definite(src: &str, path: &std::path::Path, offset: usize) -> bool {
    use oxc_allocator::Allocator;
    use oxc_ast::AstKind;
    use oxc_parser::Parser;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::GetSpan;

    let allocator = Allocator::default();
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let parse_ret = Parser::new(&allocator, src, source_type).parse();
    let semantic = SemanticBuilder::new().build(&parse_ret.program).semantic;

    // The smallest `VariableDeclarator` whose span contains the offset is the
    // one oxlint flagged; with `let a!: T, b: U` the comma-separated declarators
    // have disjoint spans, so the minimal span pins the exact binding.
    let offset = offset as u32;
    semantic
        .nodes()
        .iter()
        .filter_map(|node| match node.kind() {
            AstKind::VariableDeclarator(decl) => Some(decl),
            _ => None,
        })
        .filter(|decl| {
            let span = decl.span();
            span.start <= offset && offset < span.end
        })
        .min_by_key(|decl| decl.span().size())
        .is_some_and(|decl| decl.definite)
}

// ── no-param-reassign post-filter ───────────────────────────────────────────
//
// `no-param-reassign` flags any reassignment of a function parameter, reading
// it as accidental mutation of the caller's data. The false positive: the
// Node.js SDK overload-normalization idiom (pervasive in google-api-nodejs-
// client codegen), where a function declares `(params, options, callback)` and,
// when called with fewer arguments, realigns the positional slots by reassigning
// parameters inside a `typeof <param> === 'function'` guard:
//
//   if (typeof paramsOrCallback === 'function') {
//     callback = paramsOrCallback;   // ← flagged
//     params = {};                   // ← flagged
//   }
//
// Here the reassignment is the deliberate overload-resolution mechanism, not the
// accidental mutation the rule targets. The structural anchor: the assignment
// sits in the truthy branch of an `if`/`?:`/`&&` guard whose test is a
// `typeof <param>` comparison (`=== 'function'`, `=== 'undefined'`,
// `=== undefined`, or their `!==` forms) where the probed identifier resolves to
// a parameter of the enclosing function. An ordinary `function f(x){ x = x * 2 }`
// mutation has no such guard and is still flagged.
//
// The delegated diagnostic arrives from oxlint with no AST, anchored on the
// assignment-target identifier, so the filter re-parses the file and locates the
// `AssignmentExpression` covering that position. Failing safe: an unreadable
// source or an unresolved position keeps the diagnostic.

struct NoParamReassignFilter;

impl PostFilter for NoParamReassignFilter {
    fn keep(&self, diag: &crate::diagnostic::Diagnostic, source: Option<&str>) -> bool {
        let Some(src) = source else {
            return true;
        };
        let Some(offset) = byte_offset(src, diag.line, diag.column) else {
            return true;
        };
        !assignment_at_offset_is_overload_normalization(src, &diag.path, offset)
    }
}

/// Re-parse `src` and report whether the `AssignmentExpression` covering byte
/// `offset` (the target-identifier position oxlint reports for a
/// `no-param-reassign` diagnostic) is an overload-normalization assignment — one
/// guarded by an enclosing `typeof <param>` test. Returns `false` when no
/// `AssignmentExpression` covers the offset, so an unresolved position keeps the
/// diagnostic.
fn assignment_at_offset_is_overload_normalization(
    src: &str,
    path: &std::path::Path,
    offset: usize,
) -> bool {
    use crate::rules::backend::AstKind;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::GetSpan;

    let allocator = Allocator::default();
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let parse_ret = Parser::new(&allocator, src, source_type).parse();
    let semantic = SemanticBuilder::new().build(&parse_ret.program).semantic;

    // The smallest `AssignmentExpression` whose span contains the offset is the
    // one oxlint flagged; a nested assignment (`a = (b = c)`) has a wider outer
    // span, so the minimal span pins the exact assignment.
    let offset = offset as u32;
    let target = semantic
        .nodes()
        .iter()
        .filter(|node| matches!(node.kind(), AstKind::AssignmentExpression(_)))
        .filter(|node| {
            let span = node.kind().span();
            span.start <= offset && offset < span.end
        })
        .min_by_key(|node| node.kind().span().size());
    let Some(target) = target else {
        return false;
    };
    assignment_is_typeof_param_guarded(target.id(), &semantic)
}

/// True when the assignment identified by `assign_id` sits in the truthy branch
/// of a guard whose test feature-detects a parameter of the enclosing function
/// via `typeof` (`typeof p === 'function'`, `typeof p === undefined`, the `!==`
/// forms, …). Mirrors the truthy-branch walk of `is_typeof_existence_guarded`
/// but resolves the probed identifier to a `FormalParameter` declaration so an
/// arbitrary local `typeof` guard does not exempt the assignment.
///
/// The walk stops at the nearest enclosing function: the reassigned parameter
/// belongs to that function, so a guard in an *outer* function (which would
/// probe an outer-function parameter) must not exempt the inner mutation.
fn assignment_is_typeof_param_guarded(
    assign_id: oxc_semantic::NodeId,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    use crate::rules::backend::AstKind;
    use oxc_ast::ast::Expression;
    use oxc_span::GetSpan;

    let nodes = semantic.nodes();
    let mut child_span = nodes.get_node(assign_id).kind().span();
    for ancestor in nodes.ancestors(assign_id) {
        if matches!(
            ancestor.kind(),
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
        ) {
            return false;
        }
        let test: &Expression = match ancestor.kind() {
            AstKind::IfStatement(stmt)
                if crate::oxc_helpers::span_contains(stmt.consequent.span(), child_span) =>
            {
                &stmt.test
            }
            AstKind::ConditionalExpression(cond)
                if crate::oxc_helpers::span_contains(cond.consequent.span(), child_span) =>
            {
                &cond.test
            }
            AstKind::LogicalExpression(logical)
                if logical.operator == oxc_ast::ast::LogicalOperator::And
                    && crate::oxc_helpers::span_contains(logical.right.span(), child_span) =>
            {
                &logical.left
            }
            _ => {
                child_span = ancestor.kind().span();
                continue;
            }
        };
        if test_is_typeof_param_check(test, semantic) {
            return true;
        }
        child_span = ancestor.kind().span();
    }
    false
}

/// True when `expr` contains a `typeof <param>` comparison whose probed
/// identifier resolves to a function parameter. Recurses through the comparison
/// itself, a logical `&&`, and parentheses — the positions that preserve the
/// guard's domination over the truthy branch.
fn test_is_typeof_param_check(
    expr: &oxc_ast::ast::Expression,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    use oxc_ast::ast::Expression;
    match expr {
        Expression::BinaryExpression(bin) => {
            typeof_operand_is_param(&bin.left, semantic)
                || typeof_operand_is_param(&bin.right, semantic)
        }
        Expression::LogicalExpression(logical)
            if logical.operator == oxc_ast::ast::LogicalOperator::And =>
        {
            test_is_typeof_param_check(&logical.left, semantic)
                || test_is_typeof_param_check(&logical.right, semantic)
        }
        Expression::ParenthesizedExpression(paren) => {
            test_is_typeof_param_check(&paren.expression, semantic)
        }
        _ => false,
    }
}

/// True when `expr` is `typeof <ident>` and `<ident>` resolves to a
/// `FormalParameter` declaration — the overload-normalization signal.
fn typeof_operand_is_param(
    expr: &oxc_ast::ast::Expression,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    use oxc_ast::ast::Expression;
    let Expression::UnaryExpression(unary) = expr else {
        return false;
    };
    if unary.operator != oxc_ast::ast::UnaryOperator::Typeof {
        return false;
    }
    let Expression::Identifier(ident) = &unary.argument else {
        return false;
    };
    identifier_resolves_to_parameter(ident, semantic)
}

/// True when `ident` resolves to a binding whose declaration is a
/// `FormalParameter`.
fn identifier_resolves_to_parameter(
    ident: &oxc_ast::ast::IdentifierReference,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    use crate::rules::backend::AstKind;
    let scoping = semantic.scoping();
    let Some(symbol_id) = ident
        .reference_id
        .get()
        .and_then(|ref_id| scoping.get_reference(ref_id).symbol_id())
    else {
        return false;
    };
    let decl_id = scoping.symbol_declaration(symbol_id);
    matches!(semantic.nodes().kind(decl_id), AstKind::FormalParameter(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::{Diagnostic, Severity};
    use std::borrow::Cow;
    use std::path::Path;

    fn diag(path: &str) -> Diagnostic {
        Diagnostic {
            path: Arc::from(Path::new(path)),
            line: 1,
            column: 1,
            rule_id: Cow::Borrowed("no-console"),
            message: "Unexpected console statement.".into(),
            severity: Severity::Error,
            span: None,
        }
    }

    const FILTER: NoConsoleFilter = NoConsoleFilter;

    // ── frontend (dropped) — exact findings from issue #4040 ─────────────────

    #[test]
    fn drops_tsx_component_importing_react() {
        let src = "import { useState } from \"react\";\nconsole.error(\"Async filter search failed\", searchError);\n";
        let d = diag("src/app/components/data-table/async-multi-select.tsx");
        assert!(!FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn drops_tsx_component_by_extension() {
        // `.tsx` alone is a browser signal even without a known import.
        let src = "export const Grouped = () => null;\nconsole.error(\"failed\");\n";
        let d = diag("src/app/components/data-table/async-multi-select-grouped.tsx");
        assert!(!FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn drops_ts_file_importing_sentry_react() {
        let src = "import type { Breadcrumb } from \"@sentry/react\";\nconsole.debug(\"Sentry replay integration failed to load\", error);\n";
        let d = diag("src/app/lib/sentry.ts");
        assert!(!FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn drops_tsx_route_importing_tanstack_router() {
        let src = "import { createRootRoute } from \"@tanstack/react-router\";\nconsole.warn(\"Failed to load toast chunk, notifications disabled\", error);\n";
        let d = diag("src/app/routes/__root.tsx");
        assert!(!FILTER.keep(&d, Some(src)));
    }

    // ── server (kept) — exact finding from issue #4040 ───────────────────────

    #[test]
    fn keeps_ts_server_file_without_browser_signal() {
        let src = "import process from \"node:process\";\nimport * as Sentry from \"@sentry/bun\";\nimport { z } from \"zod\";\nconsole.warn(\"[ErrorReporter] No Sentry DSN configured\");\n";
        let d = diag("src/api/sentry.ts");
        assert!(FILTER.keep(&d, Some(src)));
    }

    // ── CLI output abstraction (dropped) — issue #5013 (oclif/core) ──────────

    /// Write a `package.json` at `dir` and a source file under `dir/src`, then
    /// run the project-aware filter so `nearest_package_json` resolves the real
    /// manifest. Returns whether the diagnostic is kept.
    fn keep_in_project(pkg_json: &str, rel_file: &str, source: &str) -> bool {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("package.json"), pkg_json).unwrap();
        let file = dir.path().join(rel_file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, source).unwrap();
        crate::oxc_helpers::reset_file_caches();
        let project = crate::project::ProjectCtx::empty();
        let d = Diagnostic {
            path: Arc::from(file.as_path()),
            line: 1,
            column: 1,
            rule_id: Cow::Borrowed("no-console"),
            message: "Unexpected console statement.".into(),
            severity: Severity::Error,
            span: None,
        };
        FILTER.keep_with_project(&d, Some(source), &project)
    }

    #[test]
    fn drops_console_in_cli_output_abstraction_with_bin() {
        // Issue #5013 — oclif/core's `src/ux/write.ts` wraps `console.log` as the
        // CLI's stdout primitive. The package declares `bin`, so it's a CLI tool
        // whose terminal output is the product.
        let pkg = r#"{"name":"@oclif/core","bin":{"oclif":"./bin/run.js"}}"#;
        let source = "export const stdout = (str) => {\n  console.log(str)\n}\n";
        assert!(!keep_in_project(pkg, "src/ux/write.ts", source));
    }

    #[test]
    fn drops_console_error_in_cli_error_handler_with_bin() {
        // Issue #5013 — `src/errors/handle.ts` prints the error to stderr before
        // exiting, the standard CLI error-output path.
        let pkg = r#"{"name":"@oclif/core","bin":"./bin/run.js"}"#;
        let source = "if (shouldPrint) {\n  console.error(pretty ?? stack)\n}\n";
        assert!(!keep_in_project(pkg, "src/errors/handle.ts", source));
    }

    // ── repo automation (dropped) — issue #8097 ──────────────────────────────

    #[test]
    fn drops_console_in_a_file_an_npm_script_runs() {
        // libphonenumber-js publishes a library (no `bin`) yet runs
        // `build-scripts/generate.js` from `scripts` — its progress output is
        // the only interface the developer has while `npm run gen` works.
        let pkg =
            r#"{"name":"libphonenumber-js","scripts":{"gen":"node build-scripts/generate.js"}}"#;
        let source = "console.log('generating metadata')\n";
        assert!(!keep_in_project(pkg, "build-scripts/generate.js", source));
    }

    #[test]
    fn keeps_console_in_a_file_no_npm_script_runs() {
        // Negative space: the same path with nothing in `scripts` naming it is
        // still flagged — the exemption is earned by the manifest, not by the
        // directory name.
        let pkg = r#"{"name":"libphonenumber-js","scripts":{"test":"mocha"}}"#;
        let source = "console.log('generating metadata')\n";
        assert!(keep_in_project(pkg, "build-scripts/generate.js", source));
    }

    // ── benchmarks and top-level script dirs (dropped) — issue #8171 ─────────

    /// Load a real project — import index and project root included — from
    /// `(relative-path, contents)` pairs, then run the project-aware filter on a
    /// diagnostic anchored at the start of `rel_file`.
    fn keep_in_loaded_project(files: &[(&str, &str)], rel_file: &str) -> bool {
        let (dir, project) = crate::project::load_with_files(files);
        let file = dir.path().join(rel_file);
        let source = std::fs::read_to_string(&file).unwrap();
        crate::oxc_helpers::reset_file_caches();
        FILTER.keep_with_project(&diag(file.to_str().unwrap()), Some(&source), &project)
    }

    const LUXON_PKG: &str = r#"{"name":"luxon","main":"./src/luxon.js"}"#;
    const BENCH_SRC: &str = "console.log('elapsed', ms);\n";

    #[test]
    fn drops_console_in_a_benchmark_harness() {
        // moment/luxon: `benchmarks/info.js` prints timings — that output is the
        // entire product of running it.
        for rel in [
            "benchmarks/info.js",
            "bench/x.js",
            "benchmark/x.js",
            "parse.bench.js",
        ] {
            assert!(
                !keep_in_loaded_project(&[("package.json", LUXON_PKG), (rel, BENCH_SRC)], rel),
                "benchmark harness {rel} must not be flagged"
            );
        }
    }

    #[test]
    fn drops_console_in_a_top_level_script_dir() {
        assert!(!keep_in_loaded_project(
            &[
                ("package.json", LUXON_PKG),
                ("scripts/precompile.js", BENCH_SRC)
            ],
            "scripts/precompile.js",
        ));
    }

    #[test]
    fn keeps_console_in_a_nested_scripts_helper() {
        // Negative space: the top-level anchor is what earns the exemption — a
        // `src/scripts/` library helper is product code.
        assert!(keep_in_loaded_project(
            &[
                ("package.json", LUXON_PKG),
                ("src/scripts/util.js", BENCH_SRC)
            ],
            "src/scripts/util.js",
        ));
    }

    #[test]
    fn drops_console_in_a_task_an_npm_script_runs() {
        // luxon's `tasks/buildAll.js`, wired as `"build": "babel-node
        // tasks/buildAll.js"` — a build task's progress output is its UI.
        let pkg = r#"{"name":"luxon","scripts":{"build":"babel-node tasks/buildAll.js"}}"#;
        assert!(!keep_in_project(pkg, "tasks/buildAll.js", BENCH_SRC));
    }

    #[test]
    fn keeps_console_in_a_task_no_npm_script_runs() {
        // The exemption is earned by the manifest: `tasks/` alone is not a
        // top-level script directory.
        let pkg = r#"{"name":"luxon","main":"./src/luxon.js"}"#;
        assert!(keep_in_project(pkg, "tasks/buildAll.js", BENCH_SRC));
    }

    #[test]
    fn keeps_console_in_library_without_bin() {
        // Negative space: the SAME `console.log` in a published library (no `bin`)
        // is still flagged — stdout is not the product there.
        let pkg = r#"{"name":"some-lib","main":"./dist/index.js"}"#;
        let source = "export function helper() {\n  console.log(\"debug\")\n}\n";
        assert!(keep_in_project(pkg, "src/helper.ts", source));
    }

    // ── focused unit tests ───────────────────────────────────────────────────

    #[test]
    fn drops_ts_file_with_use_client_directive() {
        let src = "\"use client\";\nconsole.log(\"hi\");\n";
        let d = diag("src/app/widget.ts");
        assert!(!FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn keeps_ts_file_importing_react_dom_server() {
        // SSR entry — server-side, not a browser signal.
        let src =
            "import { renderToString } from \"react-dom/server\";\nconsole.log(\"render\");\n";
        let d = diag("src/server/render.ts");
        assert!(FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn keeps_ts_file_importing_react_redux() {
        // `react-redux` must not match the `react` prefix.
        let src = "import { useSelector } from \"react-redux\";\nconsole.log(\"state\");\n";
        let d = diag("src/store/hooks.ts");
        assert!(FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn extracts_require_and_dynamic_import_specifiers() {
        let src = "const v = require('vue');\nconst lazy = () => import(\"solid-js\");\n";
        assert!(import_specifiers(src).any(|s| s == "vue"));
        assert!(import_specifiers(src).any(|s| s == "solid-js"));
    }

    #[test]
    fn keeps_server_file_mentioning_package_in_string_literal() {
        // `from "vue"` inside a string is not an import — must not flip the file
        // to browser-targeted.
        let src = "const msg = `migrated from \"vue\" to bun`;\nconsole.log(msg);\n";
        let d = diag("src/api/migrate.ts");
        assert!(FILTER.keep(&d, Some(src)));
    }

    // ── console member not invoked (dropped) — issue #8141 ───────────────────

    fn diag_at(path: &str, line: usize, column: usize) -> Diagnostic {
        Diagnostic {
            line,
            column,
            ..diag(path)
        }
    }

    /// minisearch's `src/MiniSearch.test.js` mock idiom: capture the real
    /// `console.warn`, install a spy, restore it afterwards.
    const MOCK_INSTALL_SRC: &str = concat!(
        "let original: typeof console.warn;\n",
        "beforeEach(() => {\n",
        "  original = console.warn;\n",
        "  console.warn = jest.fn();\n",
        "});\n",
        "afterEach(() => {\n",
        "  console.warn = original;\n",
        "});\n",
    );

    #[test]
    fn drops_console_warn_read_into_a_binding() {
        let d = diag_at("src/index.test.ts", 3, 14);
        assert!(!FILTER.keep(&d, Some(MOCK_INSTALL_SRC)));
    }

    #[test]
    fn drops_console_warn_overwritten_by_a_mock() {
        let d = diag_at("src/index.test.ts", 4, 3);
        assert!(!FILTER.keep(&d, Some(MOCK_INSTALL_SRC)));
    }

    #[test]
    fn drops_console_warn_restored_from_a_binding() {
        let d = diag_at("src/index.test.ts", 7, 3);
        assert!(!FILTER.keep(&d, Some(MOCK_INSTALL_SRC)));
    }

    #[test]
    fn keeps_console_call_in_a_test_file() {
        // Negative space: a stray call in a test file is still noise worth
        // reporting — the discriminator is the call, not the path.
        let src = "it(\"works\", () => {\n  console.log(\"x\");\n});\n";
        let d = diag_at("src/index.test.ts", 2, 3);
        assert!(FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn keeps_computed_console_call() {
        let src = "export function report(e) {\n  console['error'](e);\n}\n";
        let d = diag_at("src/report.ts", 2, 3);
        assert!(FILTER.keep(&d, Some(src)));
    }

    #[test]
    fn keeps_console_method_invoked_through_a_property_chain() {
        // `console.log.apply(...)` still writes output, so the chain root counts
        // as invoked.
        let src = "export function report(args) {\n  console.log.apply(null, args);\n}\n";
        let d = diag_at("src/report.ts", 2, 3);
        assert!(FILTER.keep(&d, Some(src)));
    }

    // ── no-template-curly-in-string post-filter ──────────────────────────────

    fn tcs_diag(path: &str, line: usize, column: usize) -> Diagnostic {
        Diagnostic {
            path: Arc::from(Path::new(path)),
            line,
            column,
            rule_id: Cow::Borrowed("no-template-curly-in-string"),
            message: "Template placeholders will not interpolate in regular strings".into(),
            severity: Severity::Error,
            span: None,
        }
    }

    #[test]
    fn tcs_drops_code_as_data_string_with_embedded_template_literal() {
        // shadcn-vue registry: component source stored as a JSON string value;
        // the `${...}` belongs to a backtick template literal inside that code.
        // oxlint points at the opening quote of the `content` string (col 14).
        let src = "    content: \"<script setup lang=\\\"ts\\\">\\n:y-formatter=\\\"(tick) => `$ ${new Intl.NumberFormat('us').format(tick)}`\\\"\\n</script>\",\n";
        let d = tcs_diag("deprecated/www/src/registry/registry-examples.ts", 1, 14);
        assert!(!NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn tcs_keeps_genuine_meant_a_template_literal_bug() {
        // The real bug: a double-quoted string that should be a backtick
        // template literal. `name` is an in-scope binding the author meant to
        // interpolate but forgot the backticks. No backtick precedes `${name}`.
        let src = "const name = u.name; const s = \"Hi ${name}\";\n";
        let col = src.find('"').unwrap() + 1;
        let d = tcs_diag("src/greet.ts", 1, col);
        assert!(NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn tcs_keeps_single_quoted_genuine_bug() {
        let src = "const count = items.length; const s = 'total ${count} items';\n";
        let col = src.find('\'').unwrap() + 1;
        let d = tcs_diag("src/cart.ts", 1, col);
        assert!(NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn tcs_keeps_placeholder_resolving_to_a_parameter() {
        // A parameter is an in-scope binding too — still the forgot-backticks bug.
        let src = "function greet(name) { return \"Hi ${name}\"; }\n";
        let col = src.find('"').unwrap() + 1;
        let d = tcs_diag("src/greet.ts", 1, col);
        assert!(NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn tcs_drops_onetable_dsl_placeholder_no_in_scope_binding() {
        // DynamoDB OneTable schema DSL: `${email}` is the library's own runtime
        // substitution syntax, not JS interpolation. `email` here is an object
        // property key, not a binding — it resolves to nothing in scope, so
        // backticks would interpolate nothing. Intentional literal placeholder.
        let src = "const models = { User: { pk: { value: 'user#${email}' }, email: { required: true } } };\n";
        let col = src.find('\'').unwrap() + 1;
        let d = tcs_diag("test/mock.ts", 1, col);
        assert!(!NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn tcs_drops_onetable_composite_key_placeholders() {
        // Composite-key pattern `${pk}#${sk}` where neither `pk` nor `sk` is a
        // binding in scope — both are DSL placeholders, so the diagnostic drops.
        let src = "const schema = { value: '${pk}#${sk}' };\n";
        let col = src.find('\'').unwrap() + 1;
        let d = tcs_diag("test/schema.ts", 1, col);
        assert!(!NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn tcs_keeps_when_no_source_available() {
        let d = tcs_diag("src/x.ts", 1, 1);
        assert!(NoTemplateCurlyInStringFilter.keep(&d, None));
    }

    #[test]
    fn tcs_keeps_backtick_after_placeholder_only() {
        // A trailing backtick that does not bracket the placeholder is not the
        // code-as-data shape, and `y` is an in-scope binding — keep.
        let src = "const y = 1; const s = \"x ${y} `\";\n";
        let col = src.find("\"x ").unwrap() + 1;
        let d = tcs_diag("src/x.ts", 1, col);
        assert!(NoTemplateCurlyInStringFilter.keep(&d, Some(src)));
    }

    #[test]
    fn extracts_placeholder_leading_identifiers() {
        let ids: Vec<&str> =
            placeholder_leading_identifiers("user#${email}-${user.id}-${1 + 2}").collect();
        assert_eq!(ids, vec!["email", "user"]);
    }

    // ── no-new filter tests ──────────────────────────────────────────────────

    /// Build a `no-new` diagnostic pointing at the (single) `new` keyword in
    /// `src`, mirroring oxlint's reported position (1-based line/column on the
    /// `new` token).
    fn no_new_diag(path: &str, src: &str) -> Diagnostic {
        let idx = src.find("new ").expect("source must contain a `new` token");
        let line = src[..idx].bytes().filter(|&b| b == b'\n').count() + 1;
        let line_start = src[..idx].rfind('\n').map_or(0, |p| p + 1);
        let column = idx - line_start + 1;
        Diagnostic {
            path: Arc::from(Path::new(path)),
            line,
            column,
            rule_id: Cow::Borrowed("no-new"),
            message: "Do not use 'new' for side effects.".into(),
            severity: Severity::Error,
            span: None,
        }
    }

    #[test]
    fn no_new_dropped_in_chai_expect_to_throw() {
        // Regression for #5100 — node-oidc-provider Chai `.to.throw()` idiom.
        let src =
            "expect(() => {\n  new Configuration({ features: { foo: {} } });\n}).to.throw('x');\n";
        let d = no_new_diag("test/configuration.test.js", src);
        assert!(!NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_dropped_in_assert_throws() {
        let src = "assert.throws(() => {\n  new Foo();\n});\n";
        let d = no_new_diag("test/foo.test.js", src);
        assert!(!NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_dropped_in_jest_to_throw() {
        let src = "expect(() => {\n  new Foo();\n}).toThrow();\n";
        let d = no_new_diag("test/foo.test.ts", src);
        assert!(!NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_kept_for_genuine_side_effect_statement() {
        // A side-effect-only `new` outside any throw assertion still flags.
        let src = "function f() {\n  new Logger('global');\n}\n";
        let d = no_new_diag("src/log.ts", src);
        assert!(NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_kept_in_plain_callback() {
        // A `new` in a non-throw-assertion callback is a genuine discard.
        let src = "arr.forEach(() => {\n  new X();\n});\n";
        let d = no_new_diag("src/each.ts", src);
        assert!(NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_kept_when_source_unavailable() {
        let d = no_new_diag("src/x.ts", "function f() {\n  new X();\n}\n");
        assert!(NoNewFilter.keep(&d, None));
    }

    #[test]
    fn no_new_dropped_in_try_catch_wasm_probe() {
        // Regression for #5461 — wasm-feature-detect's canonical probe: the
        // constructor's throw is the feature signal, the instance is discarded.
        let src = "export default () => {\n  try {\n    new WebAssembly.Module(bytes);\n    return true;\n  } catch (e) {\n    return false;\n  }\n};\n";
        let d = no_new_diag("src/detectors/multi-memory/index.js", src);
        assert!(!NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_dropped_in_try_catch_with_empty_catch() {
        // A bare `catch {}` still proves reliance on the constructor's throw.
        let src = "try {\n  new Foo();\n} catch {}\n";
        let d = no_new_diag("src/probe.ts", src);
        assert!(!NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_kept_in_try_with_finally_only() {
        // A `finally`-only try is resource cleanup, not a throw probe — no catch
        // handler means the discard is not justified.
        let src = "try {\n  new Foo();\n} finally {\n  cleanup();\n}\n";
        let d = no_new_diag("src/cleanup.ts", src);
        assert!(NoNewFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_new_kept_in_catch_block() {
        // A `new` in the catch body is a genuine side-effect discard, not a probe.
        let src = "try {\n  doWork();\n} catch (e) {\n  new Logger('err');\n}\n";
        let d = no_new_diag("src/log.ts", src);
        assert!(NoNewFilter.keep(&d, Some(src)));
    }

    // ── no-unassigned-vars filter tests ──────────────────────────────────────

    /// Build a `no-unassigned-vars` diagnostic pointing at the binding
    /// identifier `name` in `src`, mirroring oxlint's reported position (1-based
    /// line/column on the variable name).
    fn no_unassigned_diag(path: &str, src: &str, name: &str) -> Diagnostic {
        let idx = src
            .find(name)
            .expect("source must contain the binding name");
        let line = src[..idx].bytes().filter(|&b| b == b'\n').count() + 1;
        let line_start = src[..idx].rfind('\n').map_or(0, |p| p + 1);
        let column = idx - line_start + 1;
        Diagnostic {
            path: Arc::from(Path::new(path)),
            line,
            column,
            rule_id: Cow::Borrowed("no-unassigned-vars"),
            message: format!("'{name}' is always 'undefined' because it's never assigned."),
            severity: Severity::Error,
            span: None,
        }
    }

    #[test]
    fn no_unassigned_dropped_for_definite_assertion() {
        // Regression for #5492 — solidjs/solid: `let div!: T` populated via a
        // JSX `ref={div}` callback the analyzer cannot see.
        let src = "function f() {\n  let div!: HTMLDivElement;\n  return div.innerHTML;\n}\n";
        let d = no_unassigned_diag("test/dynamic.spec.tsx", src, "div");
        assert!(!NoUnassignedVarsFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_unassigned_dropped_for_definite_assertion_first_in_list() {
        // `let div!: T, disposer: () => void` — only the `div` declarator carries
        // the `!`; the minimal-span declarator pins the right one.
        let src =
            "function f() {\n  let div!: HTMLDivElement, disposer: () => void;\n  return div;\n}\n";
        let d = no_unassigned_diag("test/dynamic.spec.tsx", src, "div");
        assert!(!NoUnassignedVarsFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_unassigned_kept_for_plain_never_assigned_let() {
        // A plain `let x: T;` with no `!` and never assigned still flags.
        let src = "function g() {\n  let plain: string;\n  return plain.length;\n}\n";
        let d = no_unassigned_diag("src/g.ts", src, "plain");
        assert!(NoUnassignedVarsFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_unassigned_kept_for_plain_let_after_definite_in_list() {
        // In `let div!: T, plain: U`, the non-definite `plain` declarator still
        // flags even though its sibling carries the assertion.
        let src =
            "function f() {\n  let div!: HTMLDivElement, plain: string;\n  return plain;\n}\n";
        let d = no_unassigned_diag("test/dynamic.spec.tsx", src, "plain");
        assert!(NoUnassignedVarsFilter.keep(&d, Some(src)));
    }

    #[test]
    fn no_unassigned_kept_when_source_unavailable() {
        let src = "function f() {\n  let div!: HTMLDivElement;\n  return div;\n}\n";
        let d = no_unassigned_diag("src/x.tsx", src, "div");
        assert!(NoUnassignedVarsFilter.keep(&d, None));
    }

    // ── no-param-reassign filter tests ───────────────────────────────────────

    /// Build a `no-param-reassign` diagnostic pointing at the assignment-target
    /// identifier whose `<ident> =` reassignment text first appears in `src`,
    /// mirroring oxlint's reported position (1-based line/column on the LHS name).
    /// Matches a plain `=` assignment, skipping `==`/`===` comparisons that share
    /// the `<ident> =` prefix.
    fn no_param_reassign_diag(path: &str, src: &str, target: &str) -> Diagnostic {
        let needle = format!("{target} =");
        let idx = src
            .match_indices(&needle)
            .find(|(i, _)| src.as_bytes().get(i + needle.len()) != Some(&b'='))
            .map(|(i, _)| i)
            .expect("source must contain the reassignment");
        let line = src[..idx].bytes().filter(|&b| b == b'\n').count() + 1;
        let line_start = src[..idx].rfind('\n').map_or(0, |p| p + 1);
        let column = idx - line_start + 1;
        Diagnostic {
            path: Arc::from(Path::new(path)),
            line,
            column,
            rule_id: Cow::Borrowed("no-param-reassign"),
            message: format!("Assignment to function parameter '{target}'."),
            severity: Severity::Error,
            span: None,
        }
    }

    #[test]
    fn npr_dropped_for_callback_overload_normalization() {
        // Regression for #5514 — google-api-nodejs-client codegen: `callback` is
        // reassigned from an earlier positional param inside a `typeof` guard that
        // realigns the overloaded `(params, options, callback)` signature.
        let src = "async function aboutGet(\n  paramsOrCallback?: unknown,\n  optionsOrCallback?: unknown,\n  callback?: unknown\n) {\n  if (typeof paramsOrCallback === 'function') {\n    callback = paramsOrCallback;\n  }\n  return callback;\n}\n";
        let d = no_param_reassign_diag("src/apis/drive/v3.ts", src, "callback");
        assert!(!NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_dropped_for_param_reset_to_empty_object_in_guard() {
        // The same guard also resets the params slot to `{}`; that assignment is
        // part of the normalization and must not flag either.
        let src = "function f(paramsOrCallback?: unknown, callback?: unknown) {\n  let params = paramsOrCallback;\n  if (typeof paramsOrCallback === 'function') {\n    callback = paramsOrCallback;\n    paramsOrCallback = {};\n  }\n  return params;\n}\n";
        let d = no_param_reassign_diag("src/sdk.ts", src, "paramsOrCallback");
        assert!(!NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_dropped_for_typeof_undefined_guard() {
        // `typeof p === 'undefined'` is the other half of the overload idiom
        // (supplying a default when an optional slot is omitted).
        let src = "function f(options?: unknown, callback?: unknown) {\n  if (typeof options === 'undefined') {\n    callback = options;\n  }\n  return callback;\n}\n";
        let d = no_param_reassign_diag("src/sdk.ts", src, "callback");
        assert!(!NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_kept_for_plain_param_mutation() {
        // The genuine foot-gun: a parameter mutated with no overload guard.
        let src = "function double(x: number) {\n  x = x * 2;\n  return x;\n}\n";
        let d = no_param_reassign_diag("src/math.ts", src, "x");
        assert!(NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_kept_for_mutation_in_non_typeof_guard() {
        // A param reassigned inside an ordinary `if` (no `typeof` probe) is still
        // accidental mutation, not overload normalization.
        let src = "function f(x: number, flag: boolean) {\n  if (flag) {\n    x = 0;\n  }\n  return x;\n}\n";
        let d = no_param_reassign_diag("src/f.ts", src, "x");
        assert!(NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_kept_for_typeof_guard_on_non_parameter() {
        // The probed identifier must be a parameter. A `typeof local === ...`
        // guard on a local binding does not exempt a param mutation in its branch.
        let src = "function f(x: number) {\n  const local = getThing();\n  if (typeof local === 'function') {\n    x = 0;\n  }\n  return x;\n}\n";
        let d = no_param_reassign_diag("src/f.ts", src, "x");
        assert!(NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_kept_when_source_unavailable() {
        let src = "function double(x: number) {\n  x = x * 2;\n  return x;\n}\n";
        let d = no_param_reassign_diag("src/math.ts", src, "x");
        assert!(NoParamReassignFilter.keep(&d, None));
    }

    #[test]
    fn npr_kept_for_inner_function_param_under_outer_typeof_guard() {
        // A genuine mutation of an INNER function's own param must still flag even
        // when it sits inside a `typeof <outerParam>` guard of the OUTER function:
        // the guard belongs to a different function and does not normalize the
        // inner overload. The walk stops at the inner function boundary.
        let src = "function outer(cb?: unknown) {\n  if (typeof cb === 'function') {\n    function inner(x: number) {\n      x = 5;\n    }\n    inner(1);\n  }\n}\n";
        let d = no_param_reassign_diag("src/nested.ts", src, "x");
        assert!(NoParamReassignFilter.keep(&d, Some(src)));
    }

    #[test]
    fn npr_kept_for_param_mutation_in_else_branch_of_typeof_guard() {
        // The structural anchor is the truthy branch only. A param mutated in the
        // `else` of a `typeof <param>` guard is not overload normalization and is
        // still flagged.
        let src = "function f(p?: unknown, x?: number) {\n  if (typeof p === 'function') {\n    p();\n  } else {\n    x = 0;\n  }\n  return x;\n}\n";
        let d = no_param_reassign_diag("src/else.ts", src, "x");
        assert!(NoParamReassignFilter.keep(&d, Some(src)));
    }
}
