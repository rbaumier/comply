// comply type-aware sidecar.
//
// Driven by comply's Rust process, once per run. Reads a single
// JSON request on stdin, opens the TypeScript programs the files belong to via
// typescript-go (typescript >= 7, its side-by-side alias @typescript/native, or
// @typescript/native-preview), runs the enabled type-aware
// rules against them, and writes a single JSON response on stdout.
//
// Request:  { "groups": Group[], "references": { [config: string]: string[] },
//             "rules": string[], "report"?: string[], "tsrs"?: string,
//             "shapes"?: { [file: string]: Shape[] },
//             "config"?: { [ruleId: string]: { [key: string]: number } } }
//   Group:  { "config": string | null, "files": string[], "unchecked"?: string[] }
//           — the files whose nearest tsconfig.json is `config` (null: none
//           above them). `unchecked` files hold no syntax an enabled rule
//           inspects: they are only routed, to open the programs the import
//           fallback searches.
//   references: the project references of every config reachable from a
//           group's config, as config file paths.
//   report: when present, the only files diagnostics are reported on. The
//           other files are read only for the types `no-duplicate-type-definition`
//           compares the report files' types against.
//   shapes: the object shapes each other file declares.
//   Shape:  { "names": string[], "is_open": boolean }, own names, sorted.
//           The checker resolves a closed shape to exactly `names`.
//           It resolves an open one to a superset.
//           A file without an entry may hold any shape.
// Response: { "diagnostics": Diag[], "error"?: string }
//   Diag:   { "file": string, "line": number, "column": number,
//             "rule": string, "message": string }
//
// `tsrs`, when set, is the tsrs package dir behind oxlint's `tsrs-lint`.
// The checker API comes from that tsrs first.
// Else typescript-go comes from the linted project's node_modules.
// comply spawns this script in the first group config's directory.
// The other configs' directories come next.
// `typescript` is tried first: only typescript >= 7 ships the API.
// `@typescript/native` is next: it runs TypeScript 7 beside `typescript` 6.
// The frozen `@typescript/native-preview` is last.
// tsrs and typescript >= 7.1 export `/sync` and `/ast`.
// 7.0 and the previews export `/unstable/sync` and `/unstable/ast`.
// Without an API, the sidecar fails with "package-not-found".
// comply reports that gap with its install commands and aborts the run.

import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import fs from "node:fs";
import path from "node:path";

function fail(error) {
  process.stdout.write(JSON.stringify({ diagnostics: [], error }));
  process.exit(0);
}

async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks).toString("utf8");
}

const req = JSON.parse(await readStdin());
const { groups = [], references = {}, rules = [], config = {}, report, shapes = {}, tsrs } = req;
const enabled = new Set(rules);

// tsrs resolves through its own `package.json`, so its `exports` apply.
// A monorepo may install typescript-go in one package only.
const resolveDirs = [
  ...new Set([process.cwd(), ...groups.filter((g) => g.config).map((g) => path.dirname(g.config))]),
];
const typescriptGo = ["typescript", "@typescript/native", "@typescript/native-preview"];
const entryPoints = [
  ...(tsrs ? [[path.join(tsrs, "package.json"), "tsrs"]] : []),
  ...resolveDirs.flatMap((dir) =>
    typescriptGo.map((pkg) => [path.join(dir, "comply-typeaware-resolver.js"), pkg]),
  ),
].flatMap(([from, pkg]) => [
  [from, pkg],
  [from, `${pkg}/unstable`],
]);

/** The `base`/sync and `base`/ast modules, resolved from `from`. */
async function loadApi(from, base) {
  const require = createRequire(from);
  try {
    const apiPath = require.resolve(`${base}/sync`);
    const astPath = require.resolve(`${base}/ast`);
    return [await import(pathToFileURL(apiPath).href), await import(pathToFileURL(astPath).href)];
  } catch {
    return undefined; // typescript 5 or 6 has neither entry point: try the next one.
  }
}

/** The modules of the first entry point that loads. */
async function firstApi() {
  for (const [from, base] of entryPoints) {
    const loaded = await loadApi(from, base);
    if (loaded) return loaded;
  }
  return [];
}

const [apiMod, ast] = await firstApi();
const TypeFlags = apiMod?.TypeFlags;
if (!apiMod) await failIfPreviewOutdated();

// An installed preview without `unstable/sync` predates its first build.
async function failIfPreviewOutdated() {
  const pkg = "@typescript/native-preview";
  const require = createRequire(path.join(process.cwd(), "comply-typeaware-resolver.js"));
  for (const nodeModules of require.resolve.paths(pkg) ?? []) {
    const dir = path.join(nodeModules, pkg);
    try {
      const { version } = JSON.parse(await fs.promises.readFile(path.join(dir, "package.json")));
      fail(
        `package-outdated: ${pkg} ${version} at ${dir} is too old ` +
          "(need >= 7.0.0-dev.20260515.1). Install: npm install --save-dev typescript@^7",
      );
    } catch {
      // No readable preview here: try the next ancestor.
    }
  }
}
if (!apiMod) fail("package-not-found");

const { API } = apiMod;
const { SyntaxKind, computeLineStarts, getTokenPosOfNode } = ast;

let session;
try {
  session = new API({ cwd: process.cwd() });
} catch (e) {
  fail(`api-init-failed: ${e?.message ?? e}`);
}

const diagnostics = [];

/** Walk every node depth-first, calling `visit` on each. */
function walk(node, visit) {
  if (!node) return;
  visit(node);
  node.forEachChild((child) => walk(child, visit));
}

/** Map a 0-based char offset to a 1-based { line, column } via line starts. */
function lineColAt(lineStarts, pos) {
  let lo = 0;
  let hi = lineStarts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (lineStarts[mid] <= pos) lo = mid;
    else hi = mid - 1;
  }
  return { line: lo + 1, column: pos - lineStarts[lo] + 1 };
}

/** Constituents of a union type, or the type itself when not a union. */
function constituents(type) {
  return type.flags & TypeFlags.Union && typeof type.getTypes === "function"
    ? type.getTypes()
    : [type];
}

function nullishMembership(type) {
  const cs = constituents(type);
  return {
    hasNull: cs.some((c) => c.flags & TypeFlags.Null),
    hasUndefined: cs.some((c) => c.flags & TypeFlags.Undefined),
  };
}

// ── Shared helpers for the `in` / `typeof` boundary rules ─────────────────────

/** Source text of a node. */
function nodeText(text, sourceFile, node) {
  return text.slice(getTokenPosOfNode(node, sourceFile), node.end);
}

/** Peel parentheses, `as`/`satisfies`/`!` and property accesses down to the
 *  base identifier node (`(err as any).cause` → the `err` identifier). */
function baseIdentifierNode(node) {
  for (;;) {
    if (!node) return null;
    switch (node.kind) {
      case SyntaxKind.ParenthesizedExpression:
      case SyntaxKind.AsExpression:
      case SyntaxKind.SatisfiesExpression:
      case SyntaxKind.NonNullExpression:
      case SyntaxKind.PropertyAccessExpression:
        node = node.expression;
        continue;
      case SyntaxKind.Identifier:
        return node;
      default:
        return null;
    }
  }
}

/** Whether `operand` refers to the value bound by an enclosing `catch` — an
 *  `unknown`-by-nature value that `in`/`typeof` may legitimately inspect.
 *  Matched by symbol identity, not by name, so an inner binding that shadows
 *  the catch variable (`catch (e) { (e: T) => typeof e }`) is not mistaken for
 *  the caught value. A destructured binding (`catch ({ cause })`) has no single
 *  identifier symbol and is treated as not-a-caught-error. */
function operandIsCaughtError(checker, operand) {
  let clause = null;
  for (let p = operand.parent; p; p = p.parent) {
    if (p.kind === SyntaxKind.CatchClause) {
      clause = p;
      break;
    }
  }
  const binding = clause?.variableDeclaration?.name;
  if (!binding || binding.kind !== SyntaxKind.Identifier) return false;
  const id = baseIdentifierNode(operand);
  if (!id) return false;
  const catchSym = checker.getSymbolAtLocation(binding);
  return !!catchSym && catchSym === checker.getSymbolAtLocation(id);
}

/** Whether a type is `unknown` or `any` — a genuinely unvalidated value that a
 *  schema parse should narrow. Narrowing an already-typed value or union with
 *  `typeof`/`in` is idiomatic, not a boundary smell, so the rules skip it. */
function typeIsUnknownOrAny(type) {
  return !!(type && type.flags & TypeFlags.AnyOrUnknown);
}

/** Whether a type is `any` specifically (not `unknown`). `any` means the type
 *  was lost — using `typeof` on it sniffs at runtime instead of typing the
 *  value. A deliberate `unknown` is the honest "I cannot know this statically"
 *  (a caught error, `JSON.parse`, a lib that returns `unknown`); narrowing it
 *  with `typeof` is correct TS discipline, so the typeof rule leaves it alone. */
function typeIsAny(type) {
  return !!(type && type.flags & TypeFlags.Any);
}

/** Whether `node` sits lexically inside a function whose return-type annotation
 *  is a type predicate (`x is T`). A `typeof`/`in` there is the cast-free
 *  narrowing primitive the rules steer toward, so flagging it is contradictory.
 *  Walks enclosing function-like nodes; the nearest one's return type decides. */
function inTypePredicateFunction(node) {
  for (let p = node.parent; p; p = p.parent) {
    switch (p.kind) {
      case SyntaxKind.ArrowFunction:
      case SyntaxKind.FunctionExpression:
      case SyntaxKind.FunctionDeclaration:
      case SyntaxKind.MethodDeclaration:
      case SyntaxKind.GetAccessor:
        return p.type?.kind === SyntaxKind.TypePredicate;
    }
  }
  return false;
}

function pushDiag(sourceFile, lineStarts, file, node, rule, message) {
  const { line, column } = lineColAt(lineStarts, getTokenPosOfNode(node, sourceFile));
  diagnostics.push({ file, line, column, rule, message });
}

// Filename infixes marking an executable test *spec* (a file holding the test
// cases themselves). Mirrors comply's Rust `is_test_spec_file`: shared test
// *infrastructure* (`test-helpers/`, `__mocks__/`, fixtures) is deliberately
// NOT a spec — duplication there is a genuine smell and extraction is right.
const TEST_SPEC_INFIXES = [".test.", ".spec.", ".unit.", ".e2e.", ".cy.", "_test.", "_spec."];

/** Whether `file` is an executable test spec, by filename convention: a
 *  `.test.`/`.spec.`/… infix, or a file directly inside a `__tests__/` dir. */
function isTestSpecFile(file) {
  const name = path.basename(file).toLowerCase();
  if (TEST_SPEC_INFIXES.some((infix) => name.includes(infix))) return true;
  return path.basename(path.dirname(file)).toLowerCase() === "__tests__";
}

// ── Rule: no-redundant-nullish-coalescing-null ───────────────────────────────
// `x ?? null` is a no-op when x's type already includes `null` and not
// `undefined` (the coalesce can never change the value or the type). Symmetric
// for `x ?? undefined`. A `??` whose left side mixes both null and undefined,
// or whose right side isn't the matching literal, is left alone.
function ruleRedundantNullishCoalescing(sourceFile, checker, text, lineStarts, file) {
  walk(sourceFile, (node) => {
    if (node.kind !== SyntaxKind.BinaryExpression) return;
    if (node.operatorToken?.kind !== SyntaxKind.QuestionQuestionToken) return;
    const right = node.right;
    const rightText = text.slice(getTokenPosOfNode(right, sourceFile), right.end).trim();
    const rhsIsNull = right.kind === SyntaxKind.NullKeyword;
    const rhsIsUndefined =
      right.kind === SyntaxKind.Identifier && rightText === "undefined";
    if (!rhsIsNull && !rhsIsUndefined) return;

    const lhsType = checker.getTypeAtLocation(node.left);
    if (!lhsType) return;
    const { hasNull, hasUndefined } = nullishMembership(lhsType);

    const redundant = rhsIsNull
      ? hasNull && !hasUndefined
      : hasUndefined && !hasNull;
    if (!redundant) return;

    const start = getTokenPosOfNode(node, sourceFile);
    const { line, column } = lineColAt(lineStarts, start);
    diagnostics.push({
      file,
      line,
      column,
      rule: "no-redundant-nullish-coalescing-null",
      message: `\`?? ${rhsIsNull ? "null" : "undefined"}\` is redundant — the left operand's type already includes ${rhsIsNull ? "null" : "undefined"}.`,
    });
  });
}

// ── Rule: no-duplicate-type-definition ───────────────────────────────────────
// Two or more named types (across the whole program) whose object shape is
// structurally identical — a copy-paste smell. Conservative to avoid flagging
// intentionally-distinct shapes (branded types, DTO vs domain): only object
// shapes (`interface` or `type = { … }`), only when the shape has at least
// `MIN_DUP_PROPERTIES` properties, reported as a warning. The fingerprint is
// built from the resolved property types, not the alias name, so different
// names with the same shape collide.
//
// The threshold is supplied by comply's Rust driver from the authoritative
// config (`[rules.no-duplicate-type-definition] min_properties` in
// defaults.toml) — there is no default duplicated here. If it is absent (the
// rule wasn't enabled, or a standalone invocation omitted it), the rule simply
// doesn't run, consistent with the sidecar never crashing the linter run.
const MIN_DUP_PROPERTIES = config["no-duplicate-type-definition"]?.min_properties;

/** `{ nameKey, fingerprint }` of an object type with enough properties.
 *  Both encode their sorted parts as JSON, so a property name holding `:` or
 *  `;` cannot make two different shapes collide. An equal fingerprint implies
 *  an equal name key, so when `nameKeys` is given, a type whose names are
 *  not among them cannot join a group and is dropped before any
 *  `typeToString` call. */
function structuralFingerprint(checker, type, nameKeys) {
  if (!Number.isInteger(MIN_DUP_PROPERTIES)) return null;
  const props = checker.getPropertiesOfType(type) || [];
  if (props.length < MIN_DUP_PROPERTIES) return null;
  const nameKey = JSON.stringify(props.map((p) => p.name).sort());
  if (nameKeys && !nameKeys.has(nameKey)) return null;
  const parts = props.map((p) => {
    const t = checker.getTypeOfSymbol(p);
    return JSON.stringify([p.name, t ? checker.typeToString(t) : "?"]);
  });
  parts.sort();
  return { nameKey, fingerprint: parts.join(",") };
}

/** Collect duplicate-type candidates from one file into `acc`, keeping only
 *  name sets among `nameKeys` when given. */
function collectDuplicateTypeCandidates(sourceFile, checker, text, lineStarts, file, acc, nameKeys) {
  const slice = (n) => text.slice(getTokenPosOfNode(n, sourceFile), n.end);
  walk(sourceFile, (node) => {
    // Only object shapes: an interface, or a `type X = { … }` type literal.
    const isObjectShape =
      node.kind === SyntaxKind.InterfaceDeclaration ||
      (node.kind === SyntaxKind.TypeAliasDeclaration &&
        node.type?.kind === SyntaxKind.TypeLiteral);
    if (!isObjectShape) return;
    const sym = checker.getSymbolAtLocation(node.name);
    if (!sym) return;
    const type = checker.getDeclaredTypeOfSymbol(sym);
    const shape = type ? structuralFingerprint(checker, type, nameKeys) : null;
    if (!shape) return;
    const start = getTokenPosOfNode(node.name, sourceFile);
    const { line, column } = lineColAt(lineStarts, start);
    acc.push({ file, name: slice(node.name), line, column, ...shape });
  });
}

/** Group collected candidates by fingerprint and emit a diagnostic per member
 *  of any group with two or more distinct declarations. */
function emitDuplicateTypeDiagnostics(candidates) {
  const groups = new Map();
  for (const c of candidates) {
    if (!groups.has(c.fingerprint)) groups.set(c.fingerprint, []);
    groups.get(c.fingerprint).push(c);
  }
  for (const members of groups.values()) {
    if (members.length < 2) continue;
    // Test specs may declare intentionally-distinct-but-identical fixture types
    // (a `UsersSearch` and a `LevelSearch` exercising the same generic hook with
    // two named scenarios); specs stand alone, so consolidating would couple
    // them and erase the named intent. Suppress only when EVERY member is a test
    // spec — a group involving shared infra (`test-helpers/`, fixtures) stays
    // flagged, since there extraction is the right fix.
    if (members.every((m) => isTestSpecFile(m.file))) continue;
    for (const m of members) {
      if (!isReported(m.file)) continue;
      const others = members
        .filter((o) => o !== m)
        .map((o) => `\`${o.name}\``)
        .join(", ");
      diagnostics.push({
        file: m.file,
        line: m.line,
        column: m.column,
        rule: "no-duplicate-type-definition",
        message: `Type \`${m.name}\` is structurally identical to ${others} — consolidate into one type.`,
      });
    }
  }
}

// ── Rule: ts-no-in-operator ──────────────────────────────────────────────────
// `"key" in obj` probes an object's shape by hand. It fires only when the RHS is
// an unvalidated `unknown`/`any` value that should instead be parsed with a
// schema (Zod). It is skipped on a caught error, inside a user-defined type-
// predicate function (`x is T`, the cast-free narrowing primitive the rule steers
// toward), and on any already-typed RHS (narrowing an owned value/union is
// idiomatic). `for ... in` is a ForInStatement (never a binary expression);
// `#field in obj` is the class-brand idiom and is skipped.
function ruleNoInOperator(sourceFile, checker, text, lineStarts, file) {
  walk(sourceFile, (node) => {
    if (node.kind !== SyntaxKind.BinaryExpression) return;
    if (node.operatorToken?.kind !== SyntaxKind.InKeyword) return;
    if (node.left?.kind === SyntaxKind.PrivateIdentifier) return;

    const rhs = node.right;
    if (operandIsCaughtError(checker, rhs)) return;
    if (inTypePredicateFunction(node)) return;
    const type = checker.getTypeAtLocation(rhs);
    if (!typeIsUnknownOrAny(type)) return;

    pushDiag(
      sourceFile,
      lineStarts,
      file,
      node,
      "ts-no-in-operator",
      "Avoid `in` to probe shape: parse external input with a schema (e.g. Zod), or discriminate an owned union with a tag + exhaustive switch.",
    );
  });
}

// ── Rule: ts-no-typeof-operator ──────────────────────────────────────────────
// `typeof x` on an `any` operand means the type was lost — the author reaches for
// a runtime sniff instead of typing the value. The rule fires ONLY on `any`. A
// `typeof` on `unknown` is left alone on purpose: `unknown` is the honest "I
// cannot know this type statically" (a caught error, `JSON.parse`, a lib that
// returns `unknown`), and runtime-narrowing it with `typeof` — primitive or
// object — is the TS-sanctioned discipline, not a boundary smell. Also skipped:
// environment guards (`typeof window`, `typeof globalThis.window`), caught
// errors, a `z.preprocess` normaliser, type-predicate functions (`x is T`), a
// `typeof` that only formats a diagnostic string, and already-typed operands.
const ENV_GLOBALS = new Set([
  "window",
  "document",
  "globalThis",
  "self",
  "navigator",
  "process",
  "location",
  "localStorage",
  "sessionStorage",
  "WorkerGlobalScope",
  "Deno",
  "Bun",
  "require",
  "importScripts",
  "__DEV__",
]);

/** Whether `typeof`'s operand reaches into an environment global — a bare
 *  `typeof window` or a member access whose base is one (`typeof
 *  globalThis.window`, `typeof window.document`). An SSR/CSR environment probe
 *  is never a boundary parse, so it is exempt regardless of the operand's type.
 *  The base identifier is peeled by `baseIdentifierNode` (parens / member
 *  access / `as` / `!`), matched by name (these are ambient globals). */
function operandIsEnvGlobal(text, sourceFile, operand) {
  const base = baseIdentifierNode(operand);
  return !!base && ENV_GLOBALS.has(nodeText(text, sourceFile, base));
}

/** Whether `typeof`'s result only formats a template-literal string — the
 *  operand of a `${...}` span (`` `got ${typeof x}` ``). A `typeof` there builds
 *  a diagnostic message, it does not branch on the runtime type, so it is not a
 *  boundary smell. */
function typeofOnlyFormatsString(node) {
  return node.parent?.kind === SyntaxKind.TemplateSpan;
}

/** Whether `node` sits inside the callback argument of a `*.preprocess(...)`
 *  call (Zod's `z.preprocess(fn, schema)` normaliser). Scoped to the callback:
 *  a `typeof` in the schema argument, or merely anywhere under an unrelated
 *  `.preprocess(...)`, is not exempted. */
function inPreprocessCallback(text, sourceFile, node) {
  let fn = null;
  for (let p = node.parent; p; p = p.parent) {
    if (
      p.kind === SyntaxKind.ArrowFunction ||
      p.kind === SyntaxKind.FunctionExpression
    ) {
      fn = p;
      break;
    }
    if (
      p.kind === SyntaxKind.FunctionDeclaration ||
      p.kind === SyntaxKind.MethodDeclaration
    ) {
      return false;
    }
  }
  const call = fn?.parent;
  if (!call || call.kind !== SyntaxKind.CallExpression) return false;
  if (!(call.arguments || []).includes(fn)) return false;
  const callee = call.expression ? nodeText(text, sourceFile, call.expression).trim() : "";
  return /(^|\.)preprocess$/.test(callee);
}

function ruleNoTypeofOperator(sourceFile, checker, text, lineStarts, file) {
  walk(sourceFile, (node) => {
    if (node.kind !== SyntaxKind.TypeOfExpression) return;
    const operand = node.expression;

    if (operandIsEnvGlobal(text, sourceFile, operand)) return;
    if (typeofOnlyFormatsString(node)) return;
    if (operandIsCaughtError(checker, operand)) return;
    if (inPreprocessCallback(text, sourceFile, node)) return;
    if (inTypePredicateFunction(node)) return;

    const type = checker.getTypeAtLocation(operand);
    if (!typeIsAny(type)) return;

    pushDiag(
      sourceFile,
      lineStarts,
      file,
      node,
      "ts-no-typeof-operator",
      "Avoid `typeof` on an `any` value: give it a real type, or narrow from `unknown` instead. `any` here means the type was lost — typeof-narrowing an honest `unknown` is fine, reaching for it on `any` sniffs at runtime in place of typing.",
    );
  });
}

const duplicateCandidates = [];

// ── Routing: which program checks each file ──────────────────────────────────
// A file is checked in the program of the config that lists it, so it gets
// that config's compiler options. Programs are opened only when a file is
// routed to them: opening one builds it, and the API cannot close one.

let snapshot;
let projects = [];
const projectByConfig = new Map();

/** A snapshot that also opens `configFile`. */
function snapshotOpening(configFile) {
  // tsrs and typescript >= 7.1 open projects through `createSnapshot`.
  if (typeof session.createSnapshot === "function") {
    if (snapshot) return snapshot.update({ openProjects: [configFile] });
    return session.createSnapshot({ openProjects: [configFile] });
  }
  return session.updateSnapshot({ openProject: configFile });
}

/** The project of `configFile`, opened on first use. */
function openProject(configFile) {
  if (projectByConfig.has(configFile)) return projectByConfig.get(configFile);
  projectByConfig.set(configFile, null);
  try {
    snapshot = snapshotOpening(configFile);
  } catch (e) {
    fail(`snapshot-failed: ${e?.message ?? e}`);
  }
  projects = snapshot.getProjects();
  for (const project of projects) projectByConfig.set(project.configFileName, project);
  return projectByConfig.get(configFile);
}

const listedFiles = new Map();

/** The root files `configFile` lists, parsed without building a program. */
function filesListedBy(configFile) {
  if (!listedFiles.has(configFile)) {
    let fileNames = [];
    try {
      fileNames = session.parseConfigFile(configFile).fileNames;
    } catch {
      // An unreadable config lists nothing: routing falls through to the next.
    }
    listedFiles.set(configFile, new Set(fileNames));
  }
  return listedFiles.get(configFile);
}

/** A group's search order: its nearest config, that config's references,
 *  then transitively the references of any reached config listing no files
 *  (a solution-style config). A config that lists files owns them; its own
 *  references are dependencies, never the home of the group's files. */
function searchOrder(group) {
  if (group.order) return group.order;
  const order = [];
  if (group.config) {
    const seen = new Set([group.config]);
    const queue = [group.config];
    while (queue.length) {
      const configFile = queue.shift();
      order.push(configFile);
      if (configFile !== group.config && filesListedBy(configFile).size > 0) continue;
      for (const ref of references[configFile] ?? []) {
        if (!seen.has(ref)) {
          seen.add(ref);
          queue.push(ref);
        }
      }
    }
  }
  return (group.order = order);
}

let universe;

/** Every group's search order, in request order. */
function universeConfigs() {
  universe ??= [...new Set(groups.flatMap(searchOrder))];
  return universe;
}

/** `[project, sourceFile]` when `configFile` lists `file`. */
function listedHit(configFile, file) {
  if (!filesListedBy(configFile).has(file)) return null;
  const project = openProject(configFile);
  const sourceFile = project?.program.getSourceFile(file);
  return sourceFile ? [project, sourceFile] : null;
}

/** Route `file` of `group`: (1) a config of its search order lists it, else
 *  (2) its nearest config, when that lists files, reaches it through imports,
 *  else (3) any config of the request lists it. Reads parsed lists only, so
 *  the answer does not depend on which programs are already open. */
function route(file, group) {
  for (const configFile of searchOrder(group)) {
    const hit = listedHit(configFile, file);
    if (hit) return hit;
  }
  if (group.config && filesListedBy(group.config).size > 0) {
    const project = openProject(group.config);
    const sourceFile = project?.program.getSourceFile(file);
    if (sourceFile) return [project, sourceFile];
  }
  for (const configFile of universeConfigs()) {
    const hit = listedHit(configFile, file);
    if (hit) return hit;
  }
  return null;
}

/** Step 4: the first open program that reaches `file` through imports. */
function routeToOpenProgram(file) {
  for (const project of projects) {
    const sourceFile = project.program.getSourceFile(file);
    if (sourceFile) return [project, sourceFile];
  }
  return null;
}

/** Run `check(sourceFile, checker, text, lineStarts)` on `file`. */
function withSource(file, project, sourceFile, check) {
  let text;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch {
    return;
  }
  check(sourceFile, project.checker, text, computeLineStarts(text));
}

/** Every enabled rule on a reported file. */
function analyze(file, project, sourceFile) {
  withSource(file, project, sourceFile, (sourceFile, checker, text, lineStarts) => {
    if (enabled.has("no-redundant-nullish-coalescing-null")) {
      ruleRedundantNullishCoalescing(sourceFile, checker, text, lineStarts, file);
    }
    if (enabled.has("no-duplicate-type-definition")) {
      collectDuplicateTypeCandidates(sourceFile, checker, text, lineStarts, file, duplicateCandidates);
    }
    if (enabled.has("ts-no-in-operator")) {
      ruleNoInOperator(sourceFile, checker, text, lineStarts, file);
    }
    if (enabled.has("ts-no-typeof-operator")) {
      ruleNoTypeofOperator(sourceFile, checker, text, lineStarts, file);
    }
  });
}

let isUncheckedRouted = false;

/** Route the unchecked files once, opening the programs they would open as
 *  checked files, so step 4 searches the same programs either way. */
function routeUnchecked() {
  if (isUncheckedRouted) return;
  isUncheckedRouted = true;
  for (const group of groups) {
    for (const file of group.unchecked ?? []) route(file, group);
  }
}

/** Route every file of `files` (`[file, group]` pairs), then the unrouted
 *  ones to an open program (step 4, when the most programs are open), and
 *  run `check` on each. A file no config lists and no open program imports
 *  is skipped. Step 4 first routes `extraRoutes` pairs, unchecked.
 *  It then searches the programs they open. */
function routeAll(files, check, extraRoutes = []) {
  const unrouted = [];
  for (const [file, group] of files) {
    const hit = route(file, group);
    if (hit) check(file, ...hit);
    else unrouted.push(file);
  }
  if (unrouted.length > 0) {
    routeUnchecked();
    // Not inside `routeUnchecked`: the report pass may already have run it.
    for (const [file, group] of extraRoutes) route(file, group);
  }
  for (const file of unrouted) {
    const hit = routeToOpenProgram(file);
    if (hit) check(file, ...hit);
  }
}

const reportSet = report ? new Set(report) : null;
const isReported = (file) => !reportSet || reportSet.has(file);
const allFiles = groups.flatMap((group) => group.files.map((file) => [file, group]));
routeAll(allFiles.filter(([file]) => isReported(file)), analyze);

// The other files only matter as types a reported type may copy, and only
// when a reported file declared a candidate.
const others = allFiles.filter(([file]) => !isReported(file));
if (enabled.has("no-duplicate-type-definition") && duplicateCandidates.length > 0 && others.length > 0) {
  const nameKeys = new Set(duplicateCandidates.map((c) => c.nameKey));
  const keySets = Array.from(nameKeys, (key) => new Set(JSON.parse(key)));
  // Only a declaration resolving to a changed name set joins a group.
  // So a file whose shapes cannot is neither routed nor read.
  // Exception, on invalid code: a redeclared script type takes earlier names.
  const mayMatch = ([file]) => {
    const own = shapes[file];
    if (!own) return true;
    return own.some(({ names, is_open: isOpen }) =>
      keySets.some(
        (keys) =>
          (isOpen ? names.length <= keys.size : names.length === keys.size) && names.every((name) => keys.has(name)),
      ),
    );
  };
  const kept = others.filter(mayMatch);
  const skipped = others.filter((pair) => !mayMatch(pair));
  routeAll(
    kept,
    (file, project, sourceFile) =>
      withSource(file, project, sourceFile, (sourceFile, checker, text, lineStarts) =>
        collectDuplicateTypeCandidates(sourceFile, checker, text, lineStarts, file, duplicateCandidates, nameKeys),
      ),
    skipped,
  );
}

if (enabled.has("no-duplicate-type-definition")) {
  emitDuplicateTypeDiagnostics(duplicateCandidates);
}

session.close?.();
process.stdout.write(JSON.stringify({ diagnostics }));
