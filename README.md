# comply

> Your code will comply.

**AI writes your code now, and it ships slop.**

You can improve the prompt, use skills, but it won't catch everything. A linter
will, on every run. I gathered every linter rule I could find and judged worth
keeping, **~2000 of them**, into one fast binary.

**Supported languages & frameworks:** TypeScript, JavaScript, Rust, Vue, CSS, SQL, JSON, YAML, Docker, TOML, React, Next.js, Nuxt, Node, Express, Hono, Elysia, Drizzle, Prisma, Zod, TanStack Query, TanStack Router, React Router, Vue Router, XState, shadcn/ui, Tailwind, React Email, React Native, Better Auth, better-result, Jest, Vitest, Playwright, Vite, Webpack, i18n, Kubernetes.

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
- **Delegation to best-in-class tools**: [oxlint](https://oxc.rs/) for TypeScript/JS, [clippy](https://doc.rust-lang.org/clippy/) plus [cargo-shear](https://github.com/Boshen/cargo-shear) for Rust. These back part of the rule set and are **not optional** — if comply finds code in a language whose linter it cannot run, it exits with an error rather than silently under-reporting.
- **Framework-aware** — comply detects your stack from `package.json` and project files, then unlocks the matching rules automatically.

## Features

- **Git-aware scanning** — lint the whole tree, the working tree, staged files, a specific commit, or a commit range.
- **CI-friendly diff mode** — `--diff-only` reports only findings on lines you actually changed, so you don't drown in pre-existing tech debt.
- **Auto-fix** — `--fix` applies fixes for any rule whose backend supports them.
- **Interactive TUI** — browse and triage diagnostics in your terminal.
- **Editor integration** — built-in Language Server (LSP) for inline diagnostics as you type.
- **Inline suppressions with mandatory justification** — `// comply-ignore:` requires a reason, so silenced rules stay accountable. Your project's own `eslint-disable-line` directives are honored too.
- **Type-aware analysis** — rules that query a real TypeScript checker for deeper correctness checks; always on. The checker is the `@typescript/native-preview` build comply pins, with the pinned `oxlint-tsgolint`: neither the project nor the machine picks it.

## Getting started

### Prerequisites

- A recent **Rust toolchain** (edition 2024) — install via [rustup](https://rustup.rs/).
- **Node**, to lint TypeScript/JS. comply runs Volta's default node, else the first of `/opt/homebrew/bin/node`, `/usr/local/bin/node` and `/usr/bin/node`. It never takes node from your `PATH`, and refuses one inside the project.
- **clippy** and **cargo-shear**, to lint Rust:
  ```bash
  rustup component add clippy
  cargo install cargo-shear
  ```

comply fetches oxlint, oxlint-tsgolint and the typescript-go checker itself, from the npm registry, at the versions it pins. By default that is oxlint 1.90.0 with oxlint-tsgolint 7.0.2005; oxlint 1.83.0 and 1.81.0 come with oxlint-tsgolint 7.0.2001. Every release runs `@typescript/native-preview` 7.0.0-dev.20260707.2. It checks each archive and every extracted file against the hashes it carries, on every run, and keeps them under `comply/js-tools` in your user cache directory. The first run after an install or upgrade needs the network. A project's lockfile picks the release by the oxlint, oxlint-tsgolint or `@typescript/native-preview` version it names. Any version comply does not pin is refused. Builds are pinned for macOS and glibc Linux, on x64 and arm64.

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

`cargo test` runs debug builds. Only those read `COMPLY_TEST_NODE`, the node the end-to-end tests name. A release build, as `cargo build --release` and `cargo install` make, never reads it.

### Run

```bash
comply            # lint the current directory
comply ./src      # lint a specific path
```

comply exits `0` when clean and `1` when it finds violations.
`2` means it could not judge: a required tool is missing or unusable, a scan left a file unanalyzed (the other files' findings still print), a TypeScript file has no tsconfig.json above it (on any scan, the whole tree included), or comply crashed.
The message names the cause and its remedy.

## Usage

### Scan modes

```bash
comply --working-tree         # only files modified in the working tree
comply --staged               # only staged files
comply --last-commit          # files changed in the last commit
comply --commit <sha>         # files changed in a specific commit
comply --range <from> <to>    # files changed between two commits
comply --working-tree --diff-only   # restrict findings to changed lines only
```

`--staged`, `--last-commit`, `--commit` and `--range` judge a revision: the index, or a commit. With `--staged`, comply's own rules read the index: the staged bytes of the judged files and of the configs they read. The linters comply runs (clippy, cargo-shear, oxlint, the TypeScript checker) read the working tree, and so does comply in the other modes. So comply refuses the run, naming each file, when a file it reads differs from that revision:
- a judged file, so that what you see is what comply judges;
- a config or exclusion file (`comply.toml`, `.complyignore`, `.gitignore`, `Cargo.toml`, `package.json`, `tsconfig.json`…) in a judged file's directory or above it, up to the repository root;
- a config file, or a source file, in a directory the cross-file rules walk (with `--staged`, only the Rust and TypeScript files a linter reads);
- a locale `.json` file beside a judged one;
- a file cargo compiles, or a Rust file cargo-shear reads;
- a file a linter's config reaches: the base a `tsconfig.json` extends or references, a module an ESLint config imports, a file a cargo config includes (even an optional one missing on disk), the target of a link. A config that reaches a file outside the repository is refused: no revision holds that file.

git can hide how a file differs: assume-unchanged, skip-worktree, a clean or smudge filter, or a `working-tree-encoding` or `ident` attribute. comply refuses such a file when it or a linter reads it, and says how to clear the mark. A Rust or TypeScript file a linter reads must be on the disk, so a sparse checkout that leaves it out of the cone gets this refusal.

A file comply never reads, such as one in a hidden directory or in another package, does not count. The message says how to set the rest aside.

A file a linter reads but git does not track (a `clippy.toml`, a `.cargo/config.toml`, a `tsconfig.json`) is refused too: commit it alone, or delete it. Only tracked `.gitignore` files decide what is ignored, not `.git/info/exclude`, `core.excludesFile` or an untracked `.gitignore`: no commit holds those.

A framework may write a tsconfig a linter reads, such as Nuxt's `.nuxt/tsconfig.json`. List its directory under `generated` in comply.toml, and comply accepts that untracked tsconfig as long as it loosens nothing the tracked chain sets (`strict`, a `noImplicit*` option…) and drops no judged file. To pin strictness, set it in the tracked tsconfig: options in a generated directory are rewritten by the framework, so comply cannot treat them as a policy.

```toml
generated = [".nuxt"]
```

`--staged` refuses two more cases:
- `--fix`: fixers edit the working tree, not the index. Run `comply --fix`, stage what it changed, then run `comply --staged`.
- a commit that changes the lint policy (`comply.toml`, `.complyignore`, a linter config…) along with files that policy governs: a policy change must not judge its own files. Commit the config change alone, then the rest.

ESLint's ignores (`ignores`, `ignorePatterns`, `.eslintignore`) skip TypeScript and JavaScript files only: their globs often name files ESLint never lints. A file extension counts whatever its case: `a.TS` is TypeScript.

A git run applies one `comply.toml`: the nearest one above its first file. In any of these git modes, `--working-tree` included, a judged file under another `comply.toml` is refused: the message names that `comply.toml`, its files, and the directory to run comply from.

A path scan (`comply <path>`) judges each file with the nearest `comply.toml` above it, as if comply ran from that file's `comply.toml` directory: its rules, thresholds, `[overrides]` globs (read from that directory) and `[clippy]` table. Rules that compare files (clones, duplicates, unused files) or run a tool over a whole workspace (clippy, cargo-shear, oxlint) run once per `comply.toml`, with its settings, over the files under it only.

### Common flags

| Flag | Description |
| --- | --- |
| `--fix` | Apply auto-fixes where supported |
| `--json` | Emit diagnostics as JSON (for editors and CI). Each unanalyzed file adds a `comply-unanalyzed` entry, and the exit code stays 2 |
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

comply.toml can also hold clippy's configuration. Any `clippy.toml` key goes under `[clippy]`, copied as-is into the file comply hands to clippy:

```toml
[clippy]
disallowed-methods = [{ path = "reqwest::get", reason = "use the shared Http client" }]
```

Without a `[clippy]` table (or without any comply.toml), comply reads the project's own clippy file, the one plain `cargo clippy` finds first going up from the workspace root (`.clippy.toml` or `clippy.toml`), and copies its keys as-is in place of `[clippy]`. With a `[clippy]` table, even an empty one, comply.toml is the single source: such a file is an error, comply names it, lists its keys to move under `[clippy]`, and does not run clippy. comply hands one clippy configuration to the whole workspace, so a file plain clippy would read but comply cannot is an error naming it: `.clippy.toml` and `clippy.toml` side by side, or a clippy file in a member's directory below the workspace root. A key set both as a `[rules."clippy::…"]` threshold and in `[clippy]` or the project file is an error naming the key. A key clippy rejects (unknown, wrong type) is an error naming the line of the file it was written in. Clippy lints every target, tests included. A crate whose tests need a feature names it in its own manifest, `[package.metadata.comply] test-features = ["test-seams"]`. comply then runs cargo twice per pass, `--fix` included: the library, binaries and examples as shipped, without the features, then the tests and benches with them. A feature the crate does not declare, a value that is not a list of names, or another key in that table is an error naming the manifest. A crate that denies a clippy lint does not hide its findings: comply runs clippy once more with every denied lint as a warning, and reports them all. A cargo config that would hide findings is an error naming it: an allow (`-A`, `--allow`) or a cap (`--cap-lints`) in its `rustflags` (in any table, `[host]` and `[profile]` included), an argument file (`@path`) there, a `-Zcrate-attr` (or `-Zcrate_attr`), or a `-Z` option that stops rustc before its lints (`no-analysis`, `parse-crate-root-only`, `unpretty`), a variable naming clippy, such as `CLIPPY_ARGS` or `CLIPPY_CONF_DIR`, or `RUSTC_BOOTSTRAP`, in `[env]` or in a build script override's `rustc-env`. comply reads every config cargo reads, the files they include (a string or a name without `.toml` included) and the global one in `CARGO_HOME` included, and refuses one it cannot read or parse, one that is not a regular file, or one past 1 MiB, naming its position but never quoting it. A build script that rewrites the clippy configuration comply hands clippy makes the run an error too. A known limit: a clippy file that starts with a byte order mark is an error.

Two copies of a workspace can share one cargo target, through a `CARGO_TARGET_DIR` outside both (a build server, a CI cache). Cargo keys a member's units on its path inside the workspace, so both copies write the same units, and a unit cargo finds fresh for one copy replays the other copy's findings. A lone copy meets the same replay when a source changes under its old date (`touch -r`, `touch -d`). So comply tracks which sources built each unit, in any build directory, the default `target/` inside the workspace root included:

- **Key**: each workspace root keeps one record per build directory, in comply's cache (`comply/units/<sha256 of root and build dir>/units.json` under `$XDG_CACHE_HOME`, else `~/.cache`, or `~/Library/Caches` on macOS), never in the build directory the judged code can write. It maps each unit file of a path package to a sha256 of the file's bytes and of every source its dep-info lists. A `.dSYM` directory, which holds only debug symbols, is skipped. No modification time counts. Registry and git packages read the same sources in every copy and are not tracked.
- **Order**: comply locks `<build dir>/comply/lock` before a workspace's first pass. After each pass, a unit cargo replayed (`"fresh": true`) whose digest the record does not hold has its package removed with `cargo clean -p`, and the pass runs once more: another copy or a cargo run outside comply rewrote it, or one of its sources changed, even under its old date (`touch -d`). comply then notes the digests of the pass's units, writes the record after the last pass, and releases the lock.
- **Bounds**: comply reads at most 8 MiB of record, keeps 50,000 units, reads dep-info files up to 16 MiB with at most 100,000 sources per unit, and hashes files up to 1 GiB and at most 4 GiB per pass, replayed units first; units listing the same sources hash them once per pass. A missing, unreadable, malformed or oversized record, a unit without a readable dep-info, or a unit or source comply cannot hash (a deleted source, or one past the pass's 4 GiB, included) vouches for nothing: every replayed unit is rebuilt, never trusted. A record no run wrote for 30 days is removed, under an exclusive lock of `comply/units/.lock` in comply's cache; a run that finds the lock taken skips the purge, and a run writes its record under a shared lock. On a file system without locks, comply warns and rebuilds the replayed units on each run.
- **Cost**, measured on comply itself (one file, 8 CPUs): a cold run takes 54 s and leaves a 1,296-byte record. A run with no other copy rebuilds nothing (9 s). After another copy wrote the target, the run rebuilds comply's own crate (47 s) and adds no disk. In a target inside the workspace root, such as the default `target/`, the first run that finds no record rebuilds the units cargo replays, once.

Keep this file short — if you find yourself reaching for lots of overrides, that's usually a signal a rule needs fixing rather than silencing. Issues welcome.

## Suppressing diagnostics

When a rule fires where it genuinely shouldn't, suppress it inline. A justification is **required**:

```ts
// comply-ignore: no-throw — rethrowing after cleanup, intentional
throw err;
```

Suppress a rule for an entire file with `// comply-ignore-file: <rule-id> — <reason>`.

In a language without `//` comments, write the marker in the language's own comment: `-- comply-ignore:` in SQL, `# comply-ignore:` in YAML, TOML, Dockerfiles and nginx configs, `/* comply-ignore: … */` in CSS, `<!-- comply-ignore: … -->` in a Vue template. A marker in a string, a template literal, a YAML block scalar or a heredoc is text. So is one after a Dockerfile instruction, in an unquoted CSS `url(…)`, in an nginx word or Lua block, in a Vue tag, `{{ … }}`, `<textarea>` or Pug template, in the data of a SQL `COPY … FROM stdin`, and in a function body in another language than SQL or PL/pgSQL. `//` counts where it opens a comment, and anywhere in JSON, Markdown and HTML.

The SQL rules read the statements of a `.sql` file, never its comments: a statement commented out is not reported, and a word in a comment does not change the statement next to it. A rule that asks for a comment (a rationale, a deprecation note) still finds it there. A known limit: comply may read a SQL comment as text, and its marker then suppresses nothing. That happens below a line it cannot read for sure, such as `--l'essai`, `'C:\'` or `$$it's$$`, and in the body of a `DO LANGUAGE plpgsql`.

comply also honors the inline ESLint directives your project already wrote, for the comply rule that re-implements the named ESLint rule: `// eslint-disable-line <rule>` and `// eslint-disable-next-line <rule>`, in either comment syntax. The plugin prefix does not matter — `@typescript-eslint/no-explicit-any`, `typescript/no-explicit-any` and `no-explicit-any` all reach `ts-no-explicit-any`. A directive naming no rule suppresses nothing, and the file-scope `eslint-disable` / `eslint-enable` range form is not honored — comply tracks no enable/disable range.

## Editor integration

comply ships a Language Server. Point your editor at `comply lsp` (stdio transport) to get diagnostics inline as you type. The LSP path skips the oxlint/clippy subprocesses for responsiveness and runs the in-process tree-sitter rules only.

## Status & feedback

This is alpha software under active development. Expect rough edges and false positives, and please report them — every issue helps tighten the rules. Bug reports, rule suggestions, and false-positive examples are all welcome at [github.com/rbaumier/comply/issues](https://github.com/rbaumier/comply/issues).
