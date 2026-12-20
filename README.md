# comply

> Your code will comply.

**AI writes your code now, and it ships slop.**

You can improve the prompt, use skills, but it won't catch everything. A linter
will, on every run. I gathered every linter rule I could find and judged worth
keeping, **~2000 of them**, into one fast binary.

**Supported languages & frameworks:** TypeScript, JavaScript, Rust, Vue, CSS, SQL, JSON, YAML, Docker, TOML, React, Next.js, Nuxt, Node, Express, Hono, Elysia, Drizzle, Prisma, Zod, TanStack Query, TanStack Router, Vue Router, XState, shadcn/ui, Tailwind, React Email, React Native, Better Auth, better-result, Jest, Vitest, Playwright, Vite, Webpack, i18n, Kubernetes.

> [!WARNING]
> **comply is in early alpha and very much a work in progress.** Many rules are aggressively opinionated, and **you should expect a fair number of false positives.** Treat its output as suggestions to review, not gospel — and please [open an issue](https://github.com/rbaumier/comply/issues) when a rule fires where it shouldn't. Rule IDs, defaults, and behavior are all still subject to change.

## See it in action

```ts
// TODO: handle partial refunds
// ▲
// └── todo-needs-issue-link
/** Charges the order and emails the receipt. */
// ▲
// └── jsdoc-missing-example
export async function processOrder(id, items, discount, isGift = false, retry = false) {
//     ▲              ▲                ▲
//     │              │                └── no-generic-names -> 'items'
//     │              └── no-generic-names -> 'process...'
//     ├── max-params (5 params, max 4)
//     └── no-async-without-await
  let done = false;
//▲   ▲
//│   └── boolean-naming -> isDone
//└── no-let
  const cart = JSON.parse(items) as Cart;
//             ▲          ▲
//             │          └── no-unsafe-argument
//             ├── no-type-assertion
//             ├── no-json-parse-cast
//             ├── no-unchecked-json-parse
//             ├── try-catch-json-parse
//             └── ts-no-as-narrowing
  if (cart.lines.indexOf(id) === -1) return 0;
//    ▲
//    └── no-indexof-equality
  let fee = cart.total > 100 ? 5 : cart.vip ? 0 : 2;
//▲                      ▲     ▲   ▲
//│                      │     │   └── no-nested-ternary
//│                      │     └── no-magic-numbers -> 5
//│                      └── no-magic-numbers -> 100
//└── no-let
  if (!isGift) {
//▲   ▲
//│   └── no-negated-condition
//└── prefer-ternary
    fee = fee - discount;
//  ▲
//  └── operator-assignment
  } else {
    fee = 0;
  }
  try {
//▲
//└── no-try-statements
    sendReceipt(id);
    done = true;
  } catch (e) {
//         ▲
//         ├── catch-error-name -> error
//         └── ts-no-implicit-any-catch
    throw new Error(e.message);
//        ▲
//        ├── error-without-cause
//        └── exception-use-error-cause
  }
  return done == true ? fee : 0;
//       ▲    ▲
//       │    └── eqeqeq
//       ├── no-unnecessary-boolean-literal-compare
//       └── no-unnecessary-condition
}
```

Here's the version comply signs off on (`comply: all clear`): the untrusted
order validated by a schema, named constants, early guards, and a `Result`
returned instead of a thrown error, so failures come back to the caller as values.

```ts
import { ok, err } from "better-result";
import type { Result } from "better-result";

const FREE_SHIPPING_THRESHOLD = 100;
const STANDARD_SHIPPING_FEE = 5;

/**
 * Validates a raw order, computes the shipping fee, and emits a receipt.
 *
 * @example
 *   const result = await fulfillOrder(req.body);
 *   // => ok({ receipt, shippingFee })
 */
export async function fulfillOrder(rawOrder: unknown): Promise<Result<Fulfillment, FulfillmentError>> {
  const parsed = orderSchema.safeParse(rawOrder);
  if (!parsed.success) {
    return err(new InvalidOrderError(parsed.error));
  }
  const order = parsed.data;

  const shippingFee = shippingFeeFor(order.cart);
  const receipt = await sendReceipt(order.id, shippingFee);
  if (receipt.isErr()) {
    return err(receipt.error);
  }

  return ok({ receipt: receipt.value, shippingFee });
}

function shippingFeeFor(cart: Cart): number {
  if (cart.total >= FREE_SHIPPING_THRESHOLD) {
    return 0;
  }
  return STANDARD_SHIPPING_FEE;
}
```

Run `comply explain <rule-id>` for the full rationale behind any of these, or browse every rule in [`docs/rules.md`](docs/rules.md).

## How it works

- **In-process AST rules** powered by [tree-sitter](https://tree-sitter.github.io/) — no Node runtime required for most checks.
- **Delegation to best-in-class tools**: [oxlint](https://oxc.rs/) for TypeScript/JS, [clippy](https://doc.rust-lang.org/clippy/) plus [cargo-shear](https://github.com/Boshen/cargo-shear) for Rust. These back part of the rule set and are **not optional** — if comply finds code in a language whose linter isn't on your `PATH`, it exits with an error rather than silently under-reporting.
- **Framework-aware** — comply detects your stack from `package.json` and project files, then unlocks the matching rules automatically.

## Features

- **Git-aware scanning** — lint the whole tree, the working tree, staged files, a specific commit, or a commit range.
- **CI-friendly diff mode** — `--diff-only` reports only findings on lines you actually changed, so you don't drown in pre-existing tech debt.
- **Auto-fix** — `--fix` applies fixes for any rule whose backend supports them.
- **Interactive TUI** — browse and triage diagnostics in your terminal.
- **Editor integration** — built-in Language Server (LSP) for inline diagnostics as you type.
- **Inline suppressions with mandatory justification** — `// comply-ignore:` requires a reason, so silenced rules stay accountable. Your project's own `eslint-disable-line` directives are honored too.
- **Type-aware analysis** — rules that query a real TypeScript checker ([tsrs](https://www.npmjs.com/package/tsrs)) for deeper correctness checks; always on. It needs Node and npm; comply installs tsrs itself.

## Getting started

### Prerequisites

- A recent **Rust toolchain** (edition 2024) — install via [rustup](https://rustup.rs/).
- The delegated linters comply depends on. **oxlint** is required to lint TypeScript/JS; **clippy** and **cargo-shear** are required to lint Rust. comply errors out if it needs one that isn't on your `PATH`. Install them all at once:
  ```bash
  # TypeScript/JS
  npm install -g oxlint

  # Rust
  rustup component add clippy
  cargo install cargo-shear
  ```
- Type-aware rules run on **tsrs** >= 7.1.0, the TypeScript 7 checker. comply uses the project's `node_modules/.bin/tsrs-lint` first, then the first `tsrs-lint` on your `PATH`. When neither is there or both are older than 7.1.0, the first type-aware run installs tsrs 7.1.0 with npm into `~/Library/Caches/comply/tsrs/7.1.0` on macOS (`$XDG_CACHE_HOME/comply/tsrs/7.1.0`, else `~/.cache/comply/tsrs/7.1.0`, elsewhere). That install takes about 1–2 s and 30 MB, once per machine; later runs reuse it. Without npm, or offline (npm gives up after about 2 s), comply exits 2 and prints the manual command, `npm install -g tsrs@7.1.0`.

### Build

```bash
git clone https://github.com/rbaumier/comply.git
cd comply
cargo build --release
# binary at ./target/release/comply
```

Or install it onto your `PATH`:

```bash
cargo install --path .
```

### Run

```bash
comply            # lint the current directory
comply ./src      # lint a specific path
```

comply exits `0` when clean, `1` when it finds violations, and `2` if it crashes.

## Usage

### Scan modes

```bash
comply --working-tree         # only files modified in the working tree
comply --staged               # only staged files
comply --last-commit          # files changed in the last commit
comply --commit <sha>         # files changed in a specific commit
comply --range <from> <to>    # files changed between two commits
comply --working-tree --diff-only   # restrict findings to changed lines only
comply --range <from> <to> <dir>    # scan modes run git in <dir> (default: cwd)
```

### Common flags

| Flag | Description |
| --- | --- |
| `--fix` | Apply auto-fixes where supported |
| `--json` | Emit diagnostics as JSON (for editors and CI) |
| `--tui` | Launch the interactive terminal UI |
| `--timings` | Print a per-phase timing breakdown to stderr |

### Subcommands

```bash
comply list                  # list every registered rule
comply explain <rule-id>     # full description + remediation for one rule
comply catalog               # generate a markdown catalog grouped by category
comply rules "id-a,id-b"     # run only the named rules
comply config init           # write a comply.toml seeded with all defaults
comply config print          # print the default config to stdout
comply lsp                   # run as a Language Server on stdio
```

## Configuration

comply reads an optional `comply.toml` from your project root, merged on top of its built-in defaults. Generate a fully-commented starting point with `comply config init`. Every tunable threshold lives under a `[rules.<id>]` table:

```toml
[rules.id-length]
min = 3

[rules.max-params]
max = 4
```

comply.toml is also the single source of clippy's configuration. Any `clippy.toml` key goes under `[clippy]`, copied as-is into the file comply hands to clippy:

```toml
[clippy]
disallowed-methods = [{ path = "reqwest::get", reason = "use the shared Http client" }]
```

A `clippy.toml` or `.clippy.toml` at the workspace root is an error: comply names it, lists its keys to move under `[clippy]`, and does not run clippy. A key set both as a `[rules."clippy::…"]` threshold and under `[clippy]` is an error too. Clippy lints every target, tests included.

Keep this file short — if you find yourself reaching for lots of overrides, that's usually a signal a rule needs fixing rather than silencing. Issues welcome.

## Suppressing diagnostics

When a rule fires where it genuinely shouldn't, suppress it inline. A justification is **required**:

```ts
// comply-ignore: no-throw — rethrowing after cleanup, intentional
throw err;
```

Suppress a rule for an entire file with `// comply-ignore-file: <rule-id> — <reason>`.

comply also honors the inline ESLint directives your project already wrote, for the comply rule that re-implements the named ESLint rule: `// eslint-disable-line <rule>` and `// eslint-disable-next-line <rule>`, in either comment syntax. The plugin prefix does not matter — `@typescript-eslint/no-explicit-any`, `typescript/no-explicit-any` and `no-explicit-any` all reach `ts-no-explicit-any`. A directive naming no rule suppresses nothing, and the file-scope `eslint-disable` / `eslint-enable` range form is not honored — comply tracks no enable/disable range.

## Editor integration

comply ships a Language Server. Point your editor at `comply lsp` (stdio transport) to get diagnostics inline as you type. It runs every in-process rule (oxc, tree-sitter and text) with your `comply.toml` and `comply-ignore` comments, and lints a buffer once you pause typing for 200 ms. Oxlint, clippy, the type-aware checkers and cross-file rules do not run in the editor.

For the rest, run `comply --working-tree` on save from an editor task: it lints the files with unstaged changes, with whole-project context, for a fraction of a full run. It reads `git diff`, so an untracked file is skipped until `git add`, and a staged file with no further edit is covered by `comply --staged` (the pre-commit hook). Keep the full `comply` run for CI. Avoid `comply <file>` on save: project-level rules then see only that file.

## Status & feedback

This is alpha software under active development. Expect rough edges and false positives, and please report them — every issue helps tighten the rules. Bug reports, rule suggestions, and false-positive examples are all welcome at [github.com/rbaumier/comply/issues](https://github.com/rbaumier/comply/issues).
